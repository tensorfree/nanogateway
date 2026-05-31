//! Cassette store — RAW recorded responses (bytes, stream or unary). No parsing,
//! no `UnifiedResponse`: the recorder stores exactly what came back on the wire
//! and serves it back verbatim.
//!
//! Keyed by `(cassette id from the request header, hash of the raw request)` —
//! so the *same* request replays its own recording, and a changed request misses.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use tokio::sync::RwLock;

use crate::domain::names::StatusCode;
use crate::domain::request::Request;

/// One recorded response: the status + the raw body as an ordered list of
/// **chunks** — one chunk for a unary body, one per event for an SSE stream. We
/// keep the chunk boundaries so replay re-streams the response exactly as it came
/// back (not flattened into a single blob). Wire-format-agnostic — raw bytes only.
#[derive(Clone)]
pub struct Recording {
    pub status: StatusCode,
    pub body: Vec<Vec<u8>>,
}

/// The cassette key: the caller's cassette id (from the request header) plus a
/// hash of the raw request bytes. A newtype, not a bare String.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(transparent)]
pub struct CassetteKey(String);

impl CassetteKey {
    /// `<cassette-id>/<hash(method, path, body)>`.
    pub fn of(cassette_id: &str, req: &Request) -> Self {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        format!("{:?}", req.method).hash(&mut h);
        req.path.as_str().hash(&mut h);
        req.body.0.hash(&mut h);
        Self(format!("{cassette_id}/{:016x}", h.finish()))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
    /// Reconstruct a key from its string form (the recorder hands it to `serve`).
    pub fn from_raw(s: impl Into<String>) -> Self {
        Self(s.into())
    }
}

/// The cassette backend. One impl in the spike (`MemoryCassettes`); a file/S3
/// backend is the same seam.
#[async_trait::async_trait]
pub trait Cassettes: Send + Sync {
    async fn get(&self, key: &CassetteKey) -> Option<Recording>;
    async fn put(&self, key: CassetteKey, recording: Recording);
}

#[derive(Default, Clone)]
pub struct MemoryCassettes {
    inner: Arc<RwLock<HashMap<CassetteKey, Recording>>>,
}

#[async_trait::async_trait]
impl Cassettes for MemoryCassettes {
    async fn get(&self, key: &CassetteKey) -> Option<Recording> {
        self.inner.read().await.get(key).cloned()
    }
    async fn put(&self, key: CassetteKey, recording: Recording) {
        self.inner.write().await.insert(key, recording);
    }
}

/// `Any`-able handle so the store lives in the typed `Services` registry (F19):
/// the recorder plugin fetches it by type; the gateway holds it to record/serve.
#[derive(Clone)]
pub struct CassettesHandle(pub Arc<dyn Cassettes>);
