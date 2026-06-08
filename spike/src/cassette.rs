//! Cassette store — RAW recorded responses (bytes, stream or unary). No parsing,
//! no `UnifiedResponse`: the recorder stores exactly what came back on the wire
//! and serves it back verbatim.
//!
//! Keyed by `(cassette id from the request header, hash of the raw request)` —
//! so the *same* request replays its own recording, and a changed request misses.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use sha2::{Digest, Sha256};

use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

use crate::domain::names::StatusCode;
use crate::domain::request::{Headers, Request};

/// One recorded response: the status, the response **headers** (so replay returns
/// the same content-type/request-id/… as the live call), and the raw body as an
/// ordered list of **chunks** — one chunk for a unary body, one per event for an
/// SSE stream. We keep the chunk boundaries so replay re-streams the response
/// exactly as it came back (not flattened into a single blob). Wire-format-agnostic.
///
/// On disk the body is stored as **text** (one JSON string per chunk), not a byte
/// array — a committed cassette is a fixture you review like source. LLM/SSE bodies
/// are UTF-8, so this round-trips exactly; a non-UTF-8 byte (not a thing for these
/// text protocols) would be lossily replaced on write.
#[derive(Clone, Serialize, Deserialize)]
pub struct Recording {
    pub status: StatusCode,
    #[serde(default)]
    pub headers: Headers,
    #[serde(with = "chunks_as_text")]
    pub body: Vec<Vec<u8>>,
}

/// Serialize the chunk list as `["text", "text", …]` instead of arrays of byte
/// integers, so a committed cassette is human-readable. Round-trips exactly for
/// UTF-8 (LLM JSON / SSE); invalid bytes are lossily replaced on write.
mod chunks_as_text {
    use serde::{ser::SerializeSeq, Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(chunks: &[Vec<u8>], s: S) -> Result<S::Ok, S::Error> {
        let mut seq = s.serialize_seq(Some(chunks.len()))?;
        for c in chunks {
            seq.serialize_element(&String::from_utf8_lossy(c))?;
        }
        seq.end()
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Vec<u8>>, D::Error> {
        Ok(Vec::<String>::deserialize(d)?.into_iter().map(String::into_bytes).collect())
    }
}

/// The cassette key: the caller's cassette id (from the request header) plus a
/// hash of the raw request bytes. A newtype, not a bare String.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(transparent)]
pub struct CassetteKey(String);

impl CassetteKey {
    /// `<cassette-id>/<sha256(method, path, query, body)>`. A **stable, wide**
    /// content hash: this key is persisted to disk by the filesystem backend, so it
    /// must not shift across toolchain versions (ruling out `DefaultHasher`) and
    /// must be collision-resistant. Fields are length-free-delimited with a NUL so
    /// `(path="/a", body="b")` and `(path="/ab", body="")` can't collide.
    pub fn of(cassette_id: &str, req: &Request) -> Self {
        let mut h = Sha256::new();
        h.update(format!("{:?}", req.method).as_bytes());
        h.update([0]);
        h.update(req.path.as_str().as_bytes());
        h.update([0]);
        h.update(req.query.as_deref().unwrap_or("").as_bytes());
        h.update([0]);
        h.update(&req.body.0);
        let digest = h.finalize();
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        Self(format!("{cassette_id}/{hex}"))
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

/// Filesystem backend — one JSON file per recording under `dir`. The same
/// `Cassettes` interface as `MemoryCassettes`; a real S3/DB backend is the same
/// seam. Survives process restarts (the recordings are on disk).
#[derive(Clone)]
pub struct FilesystemCassettes {
    dir: PathBuf,
}

impl FilesystemCassettes {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        let dir = dir.into();
        let _ = std::fs::create_dir_all(&dir);
        Self { dir }
    }

    /// The key is `<id>/<hash>`; flatten the `/` so each recording is one file.
    fn path(&self, key: &CassetteKey) -> PathBuf {
        self.dir.join(format!("{}.json", key.as_str().replace('/', "__")))
    }
}

#[async_trait::async_trait]
impl Cassettes for FilesystemCassettes {
    async fn get(&self, key: &CassetteKey) -> Option<Recording> {
        let bytes = tokio::fs::read(self.path(key)).await.ok()?;
        serde_json::from_slice(&bytes).ok()
    }
    async fn put(&self, key: CassetteKey, recording: Recording) {
        if let Ok(bytes) = serde_json::to_vec(&recording) {
            let _ = tokio::fs::write(self.path(&key), bytes).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::names::RoutePath;
    use crate::domain::request::{Body, Headers, Method, Request};

    fn req(query: Option<&str>, body: &str) -> Request {
        Request {
            method: Method::Post,
            path: RoutePath::new("/v1/messages"),
            query: query.map(String::from),
            headers: Headers::default(),
            body: Body::text(body),
        }
    }

    #[test]
    fn key_is_stable_and_distinguishes_query_and_body() {
        let base = CassetteKey::of("c", &req(Some("stream=true"), "hi"));
        // Stable: same inputs → same key (must survive across toolchain versions).
        assert_eq!(base.as_str(), CassetteKey::of("c", &req(Some("stream=true"), "hi")).as_str());
        // Query is part of the key — `?stream=true` vs `?stream=false` must not collide.
        assert_ne!(base.as_str(), CassetteKey::of("c", &req(Some("stream=false"), "hi")).as_str());
        assert_ne!(base.as_str(), CassetteKey::of("c", &req(None, "hi")).as_str());
        // Body too; and the cassette id namespaces the key.
        assert_ne!(base.as_str(), CassetteKey::of("c", &req(Some("stream=true"), "bye")).as_str());
        assert_ne!(base.as_str(), CassetteKey::of("d", &req(Some("stream=true"), "hi")).as_str());
    }
}
