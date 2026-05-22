//! Valkey-backed [`CacheBackend`] implementation. Also serves Redis via the
//! shared wire protocol.
//!
//! Uses `GET` for reads and `SET ... EX <ttl>` for writes — no Lua here, the
//! cache has none of the multi-key atomicity needs the rate-limiter does.
//! Bodies and headers are serialized via `postcard` so binary payloads (SSE
//! chunks, non-UTF8 header values) round-trip without inflation.
//!
//! Mirrors `nanogateway-rate-limiting`'s `ValkeyBackend`: shares the same
//! [`redis::aio::MultiplexedConnection`] type and the same per-command
//! timeout posture. The runtime in `crates/nanogateway/src/cache.rs` is
//! expected to construct one of these from the gateway-wide shared Valkey
//! connection so both subsystems pipeline over a single socket.

use crate::backend::{CacheBackend, CacheBackendError, CacheEntry};
use redis::aio::MultiplexedConnection;
use std::time::Duration;
use tokio::time::timeout;

/// Connection options for the standalone [`ValkeyCacheBackend::connect`]
/// constructor. The gateway binary typically builds a single
/// [`MultiplexedConnection`] up front and hands clones to both the
/// rate-limiter and the cache backend via [`ValkeyCacheBackend::from_shared`];
/// this struct exists so the cache crate stays usable standalone (e.g. in
/// integration tests).
#[derive(Debug, Clone)]
pub struct ValkeyCacheConnectOptions {
    pub url: String,
    pub command_timeout_ms: u64,
}

/// Valkey-backed cache. Cheap to clone if needed —
/// [`MultiplexedConnection`] pipelines through one socket.
pub struct ValkeyCacheBackend {
    conn: MultiplexedConnection,
    command_timeout: Duration,
}

impl ValkeyCacheBackend {
    /// Build a backend over a pre-existing multiplexed connection. This is
    /// the production path: the binary opens one Valkey connection at
    /// startup, then hands clones to every subsystem that needs Valkey
    /// access. Cloning a `MultiplexedConnection` is cheap (it's
    /// `Arc`-internally and pipelines through the same socket).
    pub fn from_shared(conn: MultiplexedConnection, command_timeout_ms: u64) -> Self {
        Self {
            conn,
            command_timeout: Duration::from_millis(command_timeout_ms),
        }
    }

    /// Open a dedicated connection. Used by integration tests that don't go
    /// through the gateway's shared bootstrap.
    pub async fn connect(opts: &ValkeyCacheConnectOptions) -> Result<Self, CacheBackendError> {
        let client = redis::Client::open(opts.url.as_str())
            .map_err(|e| CacheBackendError::Unavailable(format!("invalid valkey url: {e}")))?;
        let conn = client
            .get_multiplexed_async_connection()
            .await
            .map_err(|e| CacheBackendError::Unavailable(format!("valkey connect failed: {e}")))?;
        Ok(Self::from_shared(conn, opts.command_timeout_ms))
    }
}

impl CacheBackend for ValkeyCacheBackend {
    async fn get(&self, key: &str) -> Result<Option<CacheEntry>, CacheBackendError> {
        let mut conn = self.conn.clone();
        // Use the low-level `Cmd` API rather than `AsyncTypedCommands::get`:
        // the typed helper returns `Option<String>`, which would fail on the
        // arbitrary binary bytes our postcard codec produces (postcard happily
        // emits non-UTF8 sequences for binary header values / SSE bodies).
        let bytes: Option<Vec<u8>> = timeout(
            self.command_timeout,
            redis::cmd("GET").arg(key).query_async(&mut conn),
        )
        .await
        .map_err(|_| CacheBackendError::Unavailable("valkey GET timed out".into()))?
        .map_err(|e: redis::RedisError| CacheBackendError::Other(format!("valkey GET: {e}")))?;
        let Some(bytes) = bytes else {
            return Ok(None);
        };
        postcard::from_bytes(&bytes)
            .map(Some)
            .map_err(|e| CacheBackendError::Other(format!("cache entry decode failed: {e}")))
    }

    async fn put(
        &self,
        key: &str,
        entry: &CacheEntry,
        ttl_s: u64,
    ) -> Result<(), CacheBackendError> {
        let bytes = postcard::to_allocvec(entry)
            .map_err(|e| CacheBackendError::Other(format!("cache entry encode failed: {e}")))?;
        let mut conn = self.conn.clone();
        timeout(
            self.command_timeout,
            redis::cmd("SET")
                .arg(key)
                .arg(bytes)
                .arg("EX")
                .arg(ttl_s)
                .query_async::<()>(&mut conn),
        )
        .await
        .map_err(|_| CacheBackendError::Unavailable("valkey SET timed out".into()))?
        .map_err(|e: redis::RedisError| CacheBackendError::Other(format!("valkey SET: {e}")))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_entry_roundtrips_through_postcard() {
        let entry = CacheEntry {
            status: 200,
            headers: vec![
                ("content-type".to_owned(), b"application/json".to_vec()),
                ("x-binary".to_owned(), vec![0u8, 1, 2, 0xFF]),
            ],
            body: b"{\"id\":\"abc\",\"choices\":[]}".to_vec(),
        };
        let bytes = postcard::to_allocvec(&entry).expect("encode");
        let decoded: CacheEntry = postcard::from_bytes(&bytes).expect("decode");
        assert_eq!(decoded, entry);
    }
}
