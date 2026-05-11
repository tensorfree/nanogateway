//! [`StateBackend`] trait — the storage capability the framework hands to
//! every plugin, plus [`StateError`] / [`HealthStatus`].
//!
//! Two implementations ship in-tree: [`crate::InMemoryStateBackend`] (this
//! crate) and a Redis-backed impl in a follow-up crate. Plugins are
//! oblivious to which one is configured; the framework picks at startup.

use std::time::Duration;

use async_trait::async_trait;

/// Counter/KV primitives plugins use for rate limits, budgets, sessions, etc.
#[async_trait]
pub trait StateBackend: Send + Sync + 'static {
    /// Atomically increment the value at `key` by `delta` and return the
    /// new value. If the key doesn't exist, it's created with value
    /// `delta` and the given TTL. **TTL is not refreshed on existing
    /// keys** — that's the rate-limit window semantic.
    async fn incr_by(&self, key: &str, delta: i64, ttl_if_new: Duration)
    -> Result<i64, StateError>;

    /// Convenience: `incr_by(key, 1, ttl)`.
    async fn incr(&self, key: &str, ttl_if_new: Duration) -> Result<i64, StateError> {
        self.incr_by(key, 1, ttl_if_new).await
    }

    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, StateError>;
    async fn set(&self, key: &str, value: &[u8], ttl: Option<Duration>) -> Result<(), StateError>;
    async fn delete(&self, key: &str) -> Result<(), StateError>;

    /// Remaining TTL on `key`, or `None` when the key exists but has no
    /// TTL. Returns [`StateError::NotFound`] when the key is missing.
    async fn ttl(&self, key: &str) -> Result<Option<Duration>, StateError>;

    /// `true` if multi-pod deployments (replicas > 1) are safe. The
    /// in-memory backend returns `false`; Redis-backed implementations
    /// return `true`. Startup logic should fail loudly when replicas > 1
    /// and the configured backend can't share state.
    fn supports_multi_pod(&self) -> bool;

    /// Human-readable name for logs and `/healthz` output.
    fn name(&self) -> &'static str;

    async fn health(&self) -> HealthStatus;
}

#[derive(Debug, thiserror::Error)]
pub enum StateError {
    #[error("state backend unavailable: {0}")]
    Unavailable(String),
    #[error("key not found")]
    NotFound,
    #[error("operation timed out")]
    Timeout,
    #[error("backend error: {0}")]
    Backend(String),
}

#[derive(Debug, Clone)]
pub enum HealthStatus {
    Healthy,
    Degraded(String),
    Unhealthy(String),
}
