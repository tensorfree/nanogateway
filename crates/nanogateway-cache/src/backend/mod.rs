//! Storage-backend trait for the inference cache.
//!
//! Two operations: [`CacheBackend::get`] (read on the request path; must be
//! fast) and [`CacheBackend::put`] (write on the post-response path; runs in a
//! background task so latency is non-critical). Both return
//! [`CacheBackendError`] on transport failure; the runtime fails open on errors
//! (miss + log) rather than failing the request.
//!
//! ## Serialized entry format
//!
//! [`CacheEntry`] is the canonical in-memory shape. The Valkey backend
//! serializes it via `postcard` — a compact, schema-less binary codec — to
//! preserve non-UTF8 header values and binary bodies (SSE chunks, multipart
//! responses) without base64 inflation.

pub mod valkey;

use serde::{Deserialize, Serialize};

/// A cached upstream response — everything needed to reconstruct the
/// downstream `axum::Response` byte-for-byte on a hit.
///
/// `headers` is a `Vec<(name, value)>` rather than a `HeaderMap` because:
/// 1. Some upstream responses include the same header name multiple times
///    (e.g. `via`, `set-cookie`) and the vec preserves order + duplicates.
/// 2. Header VALUES can carry non-UTF8 bytes; storing them as `Vec<u8>` keeps
///    the codec independent of UTF-8 validity.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CacheEntry {
    pub status: u16,
    pub headers: Vec<(String, Vec<u8>)>,
    pub body: Vec<u8>,
}

#[derive(Debug, thiserror::Error)]
pub enum CacheBackendError {
    /// Transport-level failure: connection drop, timeout, unreachable host.
    /// Runtime treats this as a miss and continues to upstream.
    #[error("cache backend unavailable: {0}")]
    Unavailable(String),
    /// Backend executed the command but returned something unexpected
    /// (malformed reply, codec mismatch, type error). Same caller treatment
    /// as `Unavailable` — fail open.
    #[error("cache backend error: {0}")]
    Other(String),
}

/// Pluggable storage for cache entries. Two implementations are anticipated:
/// Valkey (today; also handles Redis via the shared wire protocol) and a
/// future Postgres backend.
pub trait CacheBackend: Send + Sync {
    /// Fetch a cache entry by its fully-qualified key (see
    /// [`crate::build_cache_key`]). Returns `Ok(None)` on a miss — only
    /// transport / decode failures bubble up as `Err`.
    fn get(
        &self,
        key: &str,
    ) -> impl std::future::Future<Output = Result<Option<CacheEntry>, CacheBackendError>> + Send;

    /// Store an entry under `key` with a TTL in seconds. Implementations
    /// should use the native TTL primitive (`SET ... EX <ttl>` on Valkey /
    /// Redis) so the key is reclaimed automatically.
    fn put(
        &self,
        key: &str,
        entry: &CacheEntry,
        ttl_s: u64,
    ) -> impl std::future::Future<Output = Result<(), CacheBackendError>> + Send;
}
