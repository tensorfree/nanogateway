//! Cassette format — one cassette = one JSON object on disk.
//!
//! Stable schema_version on every cassette; unknown versions error at
//! read time rather than mis-deserialise. Streaming responses carry a
//! `stream` array of chunks + inter-chunk delays so replay can re-emit
//! SSE with the original timing.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

pub const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Cassette {
    pub schema_version: u32,
    #[serde(rename = "match")]
    pub match_spec: MatchSpec,
    pub request: RecordedRequest,
    pub response: RecordedResponse,
    pub metadata: HashMap<String, String>,
}

/// Verification spec recomputed on replay. If the current request's hash
/// differs from `request_hash`, the cassette has drifted and we error
/// loudly instead of replaying a stale response against a changed query.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatchSpec {
    pub method: String,
    pub path: String,
    pub request_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordedRequest {
    pub headers: HashMap<String, String>,
    /// Body as UTF-8. For binary bodies we'd add `body_b64`; not needed
    /// for v2.0's LLM-API focus.
    pub body: String,
}

/// One recorded response. Exactly one of `body` or `stream` is set —
/// `body` for buffered responses (JSON, plain text); `stream` for SSE
/// where chunk-by-chunk replay with timing matters.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordedResponse {
    pub status: u16,
    pub headers: HashMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<Vec<StreamChunk>>,
}

impl RecordedResponse {
    pub fn is_streaming(&self) -> bool {
        self.stream.is_some()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamChunk {
    pub delay_ms: u64,
    pub data: String,
}

#[derive(Debug, thiserror::Error)]
pub enum CassetteError {
    #[error("cassette schema version {found} not supported (expected {expected})")]
    UnsupportedSchema { found: u32, expected: u32 },
    #[error("failed to (de)serialize cassette: {0}")]
    Serde(#[from] serde_json::Error),
}

impl Cassette {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CassetteError> {
        let cassette: Cassette = serde_json::from_slice(bytes)?;
        if cassette.schema_version != SCHEMA_VERSION {
            return Err(CassetteError::UnsupportedSchema {
                found: cassette.schema_version,
                expected: SCHEMA_VERSION,
            });
        }
        Ok(cassette)
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>, CassetteError> {
        Ok(serde_json::to_vec_pretty(self)?)
    }
}
