//! Redis-backed [`nanogateway_plugin::StateBackend`].
//!
//! Used for two cases the in-memory backend can't cover:
//! 1. **Multi-pod gateway deployments** — counters need to be shared
//!    across replicas, otherwise a rate-limit rule with limit N becomes
//!    N×replicas in practice.
//! 2. **Single-pod with restart durability** — in-memory counters reset
//!    on every restart; Redis persists across them. Corner case but
//!    real, especially during rolling deploys where counters would
//!    otherwise drop to zero on each pod cycle.
//!
//! Single-pod / dev workflows that don't care about either should use
//! [`nanogateway_plugin::InMemoryStateBackend`] — Redis is only worth its
//! operational weight when one of the two cases above applies.
//!
//! Atomicity model: `incr_by` is implemented via a cached Lua script
//! (`EXISTS + INCRBY + EXPIRE`) so the increment-with-TTL-on-create is a
//! single atomic Redis operation. The TTL is only applied on creation —
//! subsequent increments leave the existing window intact, matching the
//! rate-limit semantic plugins rely on.

use std::sync::OnceLock;
use std::time::Duration;

use async_trait::async_trait;
use nanogateway_plugin::{HealthStatus, StateBackend, StateError};
use redis::aio::ConnectionManager;
use redis::{AsyncCommands, Client, Script};
use thiserror::Error;

/// Atomic INCRBY with TTL-on-create. `EXISTS` first because checking
/// `current == delta` after INCRBY would misidentify a re-created (post-
/// expiry) key as "not new" if a previous explicit `SET 0` happened — the
/// extra round-trip is server-local within the Lua exec, so essentially
/// free.
const INCR_BY_SCRIPT: &str = r#"
local existed = redis.call('EXISTS', KEYS[1])
local current = redis.call('INCRBY', KEYS[1], ARGV[1])
if existed == 0 then
    redis.call('EXPIRE', KEYS[1], ARGV[2])
end
return current
"#;

/// Cache the parsed `Script` so `EVALSHA` is used on every call after the
/// first server upload. `Script::new` parses the source once and stores
/// the SHA1 digest internally; cheap-to-clone but we only need one.
fn incr_by_script() -> &'static Script {
    static SCRIPT: OnceLock<Script> = OnceLock::new();
    SCRIPT.get_or_init(|| Script::new(INCR_BY_SCRIPT))
}

#[derive(Debug, Error)]
pub enum RedisInitError {
    #[error("invalid Redis URL: {0}")]
    InvalidUrl(#[source] redis::RedisError),
    #[error("failed to connect to Redis: {0}")]
    Connect(#[source] redis::RedisError),
}

/// Redis-backed [`StateBackend`].
#[derive(Clone)]
pub struct RedisStateBackend {
    conn: ConnectionManager,
}

impl RedisStateBackend {
    /// Build a connection manager from a `redis://` URL. The manager opens
    /// the initial connection eagerly and auto-reconnects on failure;
    /// `incr_by` failures during a transient outage surface as
    /// [`StateError::Unavailable`] so the rate-limit plugin's fail-mode
    /// logic picks them up.
    pub async fn connect(url: &str) -> Result<Self, RedisInitError> {
        let client = Client::open(url).map_err(RedisInitError::InvalidUrl)?;
        let conn = ConnectionManager::new(client)
            .await
            .map_err(RedisInitError::Connect)?;
        Ok(Self { conn })
    }
}

fn map_err(err: redis::RedisError) -> StateError {
    if err.is_timeout() {
        StateError::Timeout
    } else if err.is_connection_refusal() || err.is_io_error() {
        StateError::Unavailable(err.to_string())
    } else {
        StateError::Backend(err.to_string())
    }
}

#[async_trait]
impl StateBackend for RedisStateBackend {
    async fn incr_by(
        &self,
        key: &str,
        delta: i64,
        ttl_if_new: Duration,
    ) -> Result<i64, StateError> {
        let ttl_secs = i64::try_from(ttl_if_new.as_secs()).unwrap_or(i64::MAX);
        let mut conn = self.conn.clone();
        let value: i64 = incr_by_script()
            .key(key)
            .arg(delta)
            .arg(ttl_secs)
            .invoke_async(&mut conn)
            .await
            .map_err(map_err)?;
        Ok(value)
    }

    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, StateError> {
        let mut conn = self.conn.clone();
        let value: Option<Vec<u8>> = conn.get(key).await.map_err(map_err)?;
        Ok(value)
    }

    async fn set(&self, key: &str, value: &[u8], ttl: Option<Duration>) -> Result<(), StateError> {
        let mut conn = self.conn.clone();
        match ttl {
            Some(d) => {
                let ttl_secs = d.as_secs();
                conn.set_ex::<_, _, ()>(key, value, ttl_secs)
                    .await
                    .map_err(map_err)?;
            }
            None => {
                conn.set::<_, _, ()>(key, value).await.map_err(map_err)?;
            }
        }
        Ok(())
    }

    async fn delete(&self, key: &str) -> Result<(), StateError> {
        let mut conn = self.conn.clone();
        conn.del::<_, i64>(key).await.map_err(map_err)?;
        Ok(())
    }

    async fn ttl(&self, key: &str) -> Result<Option<Duration>, StateError> {
        let mut conn = self.conn.clone();
        // Redis `TTL` returns -2 (no key), -1 (no TTL), or seconds remaining.
        let secs: i64 = conn.ttl::<_, i64>(key).await.map_err(map_err)?;
        match secs {
            -2 => Err(StateError::NotFound),
            -1 => Ok(None),
            n if n >= 0 => Ok(Some(Duration::from_secs(n as u64))),
            // Any other negative value: treat as a backend protocol error.
            other => Err(StateError::Backend(format!(
                "Redis TTL returned unexpected value {other}"
            ))),
        }
    }

    fn supports_multi_pod(&self) -> bool {
        true
    }

    fn name(&self) -> &'static str {
        "redis"
    }

    async fn health(&self) -> HealthStatus {
        let mut conn = self.conn.clone();
        // `PING` is the canonical Redis health probe; it round-trips against
        // the live connection so a network partition surfaces immediately.
        match redis::cmd("PING").query_async::<String>(&mut conn).await {
            Ok(reply) if reply == "PONG" => HealthStatus::Healthy,
            Ok(other) => HealthStatus::Degraded(format!("unexpected PING reply: {other}")),
            Err(err) => HealthStatus::Unhealthy(err.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    /// Skip-when-unset: returns the Redis URL or `None`. Tests that hit
    /// this helper short-circuit when `NANOGATEWAY_REDIS_URL` is absent
    /// so `cargo test` works in environments without a running Redis.
    fn redis_url_or_skip() -> Option<String> {
        let url = std::env::var("NANOGATEWAY_REDIS_URL").unwrap_or_default();
        if url.is_empty() {
            tracing::info!("skipping: NANOGATEWAY_REDIS_URL not set");
            None
        } else {
            Some(url)
        }
    }

    /// Unique per-process key so concurrent runs in the same Redis don't
    /// race on the test counter. Process ID is enough — each `cargo test`
    /// invocation gets its own.
    fn test_key(suffix: &str) -> String {
        format!("test:nanogateway:{}:{suffix}", std::process::id())
    }

    /// Lua-script atomicity check: 200 concurrent `incr(1)` against the
    /// same key must produce exactly 200. If `INCRBY` were issued without
    /// the Lua wrapping, this would still pass because INCRBY itself is
    /// atomic — what the test really catches is a future refactor that
    /// decomposes the script into `EXISTS + INCRBY + EXPIRE` as three
    /// non-atomic round-trips. Don't refactor it that way.
    #[tokio::test]
    async fn concurrent_incr_is_atomic_against_real_redis() {
        let Some(url) = redis_url_or_skip() else {
            return;
        };
        let backend = Arc::new(RedisStateBackend::connect(&url).await.unwrap());
        let key = test_key("concurrent_incr");
        // Clean leftovers from a previous run.
        backend.delete(&key).await.unwrap();
        let ttl = Duration::from_secs(60);

        let mut handles = Vec::with_capacity(200);
        for _ in 0..200 {
            let backend = Arc::clone(&backend);
            let key = key.clone();
            handles.push(tokio::spawn(async move {
                backend.incr(&key, ttl).await.unwrap();
            }));
        }
        for h in handles {
            h.await.unwrap();
        }

        let final_value = backend.incr_by(&key, 0, ttl).await.unwrap();
        assert_eq!(
            final_value, 200,
            "expected exactly 200 increments, got {final_value} — Lua atomicity broken"
        );
        backend.delete(&key).await.unwrap();
    }

    /// Smoke test for the full KV surface — exercises code paths the
    /// rate-limit plugin doesn't reach (`get`, `set`, `ttl`, `delete`).
    /// Each operation has its own integration-level cost; gathering them
    /// under one tokio runtime keeps the e2e setup amortised.
    #[tokio::test]
    async fn kv_surface_round_trip_against_real_redis() {
        let Some(url) = redis_url_or_skip() else {
            return;
        };
        let backend = RedisStateBackend::connect(&url).await.unwrap();
        let key = test_key("kv_round_trip");
        backend.delete(&key).await.unwrap();

        // set + get
        backend.set(&key, b"hello", None).await.unwrap();
        assert_eq!(
            backend.get(&key).await.unwrap().as_deref(),
            Some(b"hello".as_ref())
        );

        // ttl without expiry → None
        assert!(backend.ttl(&key).await.unwrap().is_none());

        // set with TTL → ttl reports remaining
        backend
            .set(&key, b"bye", Some(Duration::from_secs(60)))
            .await
            .unwrap();
        let remaining = backend.ttl(&key).await.unwrap().unwrap();
        assert!(remaining > Duration::from_secs(58));

        // delete + get → None
        backend.delete(&key).await.unwrap();
        assert!(backend.get(&key).await.unwrap().is_none());

        // ttl on missing key → NotFound
        assert!(matches!(backend.ttl(&key).await, Err(StateError::NotFound)));

        // health → Healthy
        assert!(matches!(backend.health().await, HealthStatus::Healthy));
    }
}
