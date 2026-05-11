//! Single-process [`StateBackend`] backed by [`dashmap::DashMap`].
//!
//! Intended for single-pod deployments and integration tests. Returns
//! `false` from [`StateBackend::supports_multi_pod`] so startup logic can
//! refuse multi-replica deployments configured with this backend.
//!
//! TTL handling is lazy: entries carry an expiry timestamp and are treated
//! as absent once expired. A background `tokio::task` periodically sweeps
//! expired entries so memory doesn't grow without bound for short-TTL
//! traffic.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use dashmap::DashMap;

use crate::state::{HealthStatus, StateBackend, StateError};

/// Internal entry stored in the [`DashMap`]. Counters use `value` as the
/// numeric cell; raw KV puts the bytes alongside.
#[derive(Debug, Clone)]
struct Entry {
    /// Integer cell — used by `incr_by`. `None` when this key was created
    /// via `set` with bytes only.
    counter: Option<i64>,
    /// Raw value — used by `get`/`set`. `None` when this key is a counter.
    bytes: Option<Vec<u8>>,
    /// Absolute deadline; `None` means no TTL.
    expires_at: Option<Instant>,
}

impl Entry {
    fn is_expired(&self, now: Instant) -> bool {
        self.expires_at.is_some_and(|t| t <= now)
    }
}

/// In-process implementation of [`StateBackend`]. Cloning the struct just
/// clones the [`Arc`] handle; the underlying map is shared.
#[derive(Clone)]
pub struct InMemoryStateBackend {
    inner: Arc<DashMap<String, Entry>>,
}

impl InMemoryStateBackend {
    pub fn new() -> Self {
        let inner = Arc::new(DashMap::new());
        let backend = Self { inner };
        backend.spawn_sweeper();
        backend
    }

    /// Test-only helper: build a backend without launching the background
    /// sweeper. Useful in unit tests so a stray task isn't left running.
    #[cfg(test)]
    fn new_without_sweeper() -> Self {
        Self {
            inner: Arc::new(DashMap::new()),
        }
    }

    /// Periodic background TTL sweep. Cheap enough to run on a 30-second
    /// cadence; worst case is one window of TTL of overshoot in memory
    /// before an expired key is reclaimed. Lazy expiry on read means
    /// stale data is never observed.
    fn spawn_sweeper(&self) {
        let weak = Arc::downgrade(&self.inner);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(30));
            // Skip the immediate first tick — nothing has expired yet at startup.
            tick.tick().await;
            loop {
                tick.tick().await;
                match weak.upgrade() {
                    Some(map) => {
                        let now = Instant::now();
                        map.retain(|_, entry| !entry.is_expired(now));
                    }
                    None => break,
                }
            }
        });
    }
}

impl Default for InMemoryStateBackend {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl StateBackend for InMemoryStateBackend {
    async fn incr_by(
        &self,
        key: &str,
        delta: i64,
        ttl_if_new: Duration,
    ) -> Result<i64, StateError> {
        let now = Instant::now();
        let mut entry_ref = self.inner.entry(key.to_owned()).or_insert_with(|| Entry {
            counter: Some(0),
            bytes: None,
            expires_at: Some(now + ttl_if_new),
        });

        // If the entry is expired, reset it. Lazy expiry means we can't
        // assume the sweeper has already cleared it.
        if entry_ref.is_expired(now) {
            entry_ref.counter = Some(0);
            entry_ref.bytes = None;
            entry_ref.expires_at = Some(now + ttl_if_new);
        }

        let current = entry_ref.counter.unwrap_or(0);
        let next = current.saturating_add(delta);
        entry_ref.counter = Some(next);
        Ok(next)
    }

    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, StateError> {
        let now = Instant::now();
        let result = match self.inner.get(key) {
            Some(entry) if !entry.is_expired(now) => entry.bytes.clone(),
            _ => None,
        };
        Ok(result)
    }

    async fn set(&self, key: &str, value: &[u8], ttl: Option<Duration>) -> Result<(), StateError> {
        let expires_at = ttl.map(|d| Instant::now() + d);
        self.inner.insert(
            key.to_owned(),
            Entry {
                counter: None,
                bytes: Some(value.to_vec()),
                expires_at,
            },
        );
        Ok(())
    }

    async fn delete(&self, key: &str) -> Result<(), StateError> {
        self.inner.remove(key);
        Ok(())
    }

    async fn ttl(&self, key: &str) -> Result<Option<Duration>, StateError> {
        let now = Instant::now();
        match self.inner.get(key) {
            Some(entry) if !entry.is_expired(now) => match entry.expires_at {
                Some(t) => Ok(Some(t.saturating_duration_since(now))),
                None => Ok(None),
            },
            _ => Err(StateError::NotFound),
        }
    }

    fn supports_multi_pod(&self) -> bool {
        false
    }

    fn name(&self) -> &'static str {
        "in_memory"
    }

    async fn health(&self) -> HealthStatus {
        HealthStatus::Healthy
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn incr_creates_then_increments() {
        let backend = InMemoryStateBackend::new_without_sweeper();
        let ttl = Duration::from_secs(60);
        assert_eq!(backend.incr("k", ttl).await.unwrap(), 1);
        assert_eq!(backend.incr("k", ttl).await.unwrap(), 2);
        assert_eq!(backend.incr_by("k", 3, ttl).await.unwrap(), 5);
    }

    #[tokio::test]
    async fn incr_resets_after_ttl() {
        let backend = InMemoryStateBackend::new_without_sweeper();
        let ttl = Duration::from_millis(50);
        assert_eq!(backend.incr("k", ttl).await.unwrap(), 1);
        tokio::time::sleep(Duration::from_millis(70)).await;
        // Expired — next incr starts at 1 again.
        assert_eq!(backend.incr("k", ttl).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn set_get_round_trip() {
        let backend = InMemoryStateBackend::new_without_sweeper();
        backend.set("k", b"hello", None).await.unwrap();
        assert_eq!(
            backend.get("k").await.unwrap().as_deref(),
            Some(b"hello".as_ref())
        );
        backend.delete("k").await.unwrap();
        assert!(backend.get("k").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn ttl_reports_remaining() {
        let backend = InMemoryStateBackend::new_without_sweeper();
        backend.incr("k", Duration::from_secs(60)).await.unwrap();
        let remaining = backend.ttl("k").await.unwrap().unwrap();
        assert!(remaining > Duration::from_secs(58) && remaining <= Duration::from_secs(60));
    }

    /// 200 concurrent `incr(1)` calls against the same key must produce a
    /// final counter value of exactly 200. Catches the class of bug where
    /// an "atomic" implementation drops updates under contention (e.g.,
    /// non-atomic get-modify-set).
    #[tokio::test]
    async fn concurrent_incr_is_atomic() {
        use std::sync::Arc;
        let backend = Arc::new(InMemoryStateBackend::new_without_sweeper());
        let ttl = Duration::from_secs(60);

        let mut handles = Vec::with_capacity(200);
        for _ in 0..200 {
            let backend = Arc::clone(&backend);
            handles.push(tokio::spawn(async move {
                backend.incr("k", ttl).await.unwrap();
            }));
        }
        for h in handles {
            h.await.unwrap();
        }

        // The counter is read via `incr_by(_, 0)` so we don't need a
        // separate "get_counter" API. Delta=0 leaves the value unchanged.
        let final_value = backend.incr_by("k", 0, ttl).await.unwrap();
        assert_eq!(
            final_value, 200,
            "expected exactly 200 increments, got {final_value} — race detected"
        );
    }
}
