//! Wire-level mirror types for OpenAI's POST /v1/embeddings.
//!
//! Unlike chat completions, embeddings has no messages/tools/sampling, and
//! the response `data[].embedding` payload is intentionally NOT mirrored —
//! it's a giant vector of floats with no OTel `ResponseParts` slot, so we
//! let serde drop it as an unknown field.

use crate::loose::Fallible;
use serde::Deserialize;

/// Top-level request body. Mirrors `POST /v1/embeddings`. `input`,
/// `dimensions`, and `user` carry no OTel `RequestParts` slot and are
/// dropped by serde as unknown; `model` and `encoding_format` map through
/// to `gen_ai.request.model` and `gen_ai.request.encoding_formats`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIEmbeddingsRequest {
    pub model: Option<Fallible<String>>,
    /// `"float"` (default) or `"base64"`. Spec-side
    /// [`gen_ai.request.encoding_formats`] is `string[]`; the mapping
    /// layer wraps this single value in a one-element vec.
    pub encoding_format: Option<Fallible<String>>,
}

/// Non-streaming response envelope. The vector payload (`data[].embedding`)
/// is deliberately not mirrored.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIEmbeddingsResponse {
    pub model: Option<Fallible<String>>,
    pub usage: Option<Fallible<OpenAIEmbeddingsUsage>>,
}

/// OpenAI's embeddings usage block: only `prompt_tokens` and `total_tokens`
/// — no `completion_tokens`, since there's no generation phase.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIEmbeddingsUsage {
    pub prompt_tokens: Option<Fallible<i64>>,
    pub total_tokens: Option<Fallible<i64>>,
}
