//! [`BlobStore`] trait — the storage capability for plugin-owned blobs
//! (cassettes, cached responses, captured payloads). Distinct from
//! [`crate::StateBackend`] which targets sub-kB counter/KV traffic with
//! strong atomicity needs.
//!
//! Implementations: [`InMemoryBlobStore`] (single-process, tests + dev)
//! lives in this crate; `FileSystemBlobStore` and `S3BlobStore` live in
//! the VCR plugin crate.

use std::collections::HashMap;

use async_trait::async_trait;
use bytes::Bytes;

#[async_trait]
pub trait BlobStore: Send + Sync + 'static {
    /// Write `blob` to `key`, replacing any existing value. Atomic per
    /// key; no cross-key transactions guaranteed.
    async fn put(
        &self,
        key: &str,
        blob: Bytes,
        metadata: HashMap<String, String>,
    ) -> Result<(), BlobError>;

    /// Conditional put: writes only when no value exists at `key`. Used
    /// by VCR to avoid clobbering parallel-worker writes. Returns
    /// `Ok(false)` when the key was already taken.
    async fn put_if_absent(
        &self,
        key: &str,
        blob: Bytes,
        metadata: HashMap<String, String>,
    ) -> Result<bool, BlobError>;

    async fn get(&self, key: &str) -> Result<Option<Blob>, BlobError>;
    async fn delete(&self, key: &str) -> Result<(), BlobError>;

    /// Enumerate keys with the given prefix (lexicographic). Used by
    /// future cassette CLIs (`nanogateway cassettes list <run_id>`).
    async fn list(&self, prefix: &str) -> Result<Vec<String>, BlobError>;

    fn name(&self) -> &'static str;
}

/// A retrieved blob: bytes + metadata. The framework intentionally does
/// NOT impose JSON / msgpack / etc. — the plugin owns serialisation.
#[derive(Debug, Clone)]
pub struct Blob {
    pub bytes: Bytes,
    pub metadata: HashMap<String, String>,
}

#[derive(Debug, thiserror::Error)]
pub enum BlobError {
    #[error("blob store unavailable: {0}")]
    Unavailable(String),
    #[error("operation timed out")]
    Timeout,
    #[error("backend error: {0}")]
    Backend(String),
}
