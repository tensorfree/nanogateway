//! Wire-level mirror types for OpenAI's `POST /v1/responses`.
//!
//! The Responses API is shape-rich (28+ item types between input and output)
//! but most of those are opaque-to-the-gateway hosted-tool-call items that
//! we surface verbatim. To avoid a giant tagged-enum mirror, items are kept
//! as raw `serde_json::Value` and dispatched in stage 2 by inspecting the
//! `type` discriminant. Top-level scalars and the usage block are still
//! typed with [`Fallible`] for per-field error reporting.

use crate::loose::Fallible;
use serde::Deserialize;
use serde_json::Value;

/// Top-level request body. Mirrors `POST /v1/responses`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIResponsesRequest {
    pub model: Option<Fallible<String>>,
    pub input: Option<Fallible<OpenAIResponsesInput>>,
    /// Top-level system/developer prompt — maps to `gen_ai.system_instructions`.
    pub instructions: Option<Fallible<String>>,
    /// Tool list. Stays as a `Vec<Value>` because the parser only deeply
    /// inspects `function` and `custom` tools; everything else is dropped
    /// with a parse-error signal.
    pub tools: Option<Fallible<Vec<Value>>>,
    /// Polymorphic tool-choice shape — preserved verbatim into
    /// `ChatCompletionRequestParts::tool_choice`.
    pub tool_choice: Option<Fallible<Value>>,
    pub temperature: Option<Fallible<f64>>,
    pub top_p: Option<Fallible<f64>>,
    /// Responses-API name for the canonical OTel `gen_ai.request.max_tokens`.
    pub max_output_tokens: Option<Fallible<i64>>,
    /// Provider-specific reasoning config (effort/summary). Preserved
    /// verbatim into `ChatCompletionRequestParts::reasoning`.
    pub reasoning: Option<Fallible<Value>>,
    pub conversation: Option<Fallible<OpenAIResponsesConversation>>,
    pub stream: Option<Fallible<bool>>,
    pub text: Option<Fallible<OpenAIResponsesTextConfig>>,
}

/// `input` accepts a single string OR an array of mixed item types. The array
/// branch keeps items as raw `Value` so stage-2 can dispatch on `type`.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum OpenAIResponsesInput {
    Text(String),
    Items(Vec<Value>),
}

/// `conversation` accepts either a bare id string or `{ id: "..." }`.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum OpenAIResponsesConversation {
    Id(String),
    Obj(OpenAIResponsesConversationObj),
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIResponsesConversationObj {
    pub id: Option<Fallible<String>>,
}

/// `text` block holds the structured-output configuration.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIResponsesTextConfig {
    pub format: Option<Fallible<OpenAIResponsesTextFormat>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIResponsesTextFormat {
    #[serde(rename = "type")]
    pub r#type: Option<Fallible<String>>,
}

// =============================================================================
// Response shape (also used as the inner payload of streaming snapshots)
// =============================================================================

/// Non-streaming response envelope. Output items are kept as raw `Value` for
/// the same reason inputs are — most variants are opaque to the gateway.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIResponsesResponse {
    pub id: Option<Fallible<String>>,
    pub model: Option<Fallible<String>>,
    pub output: Fallible<Vec<Value>>,
    pub usage: Option<Fallible<OpenAIResponsesUsage>>,
    pub status: Option<Fallible<String>>,
    pub incomplete_details: Option<Fallible<OpenAIResponsesIncompleteDetails>>,
    pub error: Option<Fallible<OpenAIResponsesErrorBody>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIResponsesUsage {
    pub input_tokens: Option<Fallible<i64>>,
    pub output_tokens: Option<Fallible<i64>>,
    pub input_tokens_details: Option<Fallible<OpenAIResponsesInputTokensDetails>>,
    pub output_tokens_details: Option<Fallible<OpenAIResponsesOutputTokensDetails>>,
    /// Reported by OpenAI but derivable — ignored.
    pub total_tokens: Option<Fallible<i64>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIResponsesInputTokensDetails {
    pub cached_tokens: Option<Fallible<i64>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIResponsesOutputTokensDetails {
    pub reasoning_tokens: Option<Fallible<i64>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIResponsesIncompleteDetails {
    pub reason: Option<Fallible<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIResponsesErrorBody {
    pub code: Option<Fallible<String>>,
    pub message: Option<Fallible<String>>,
}

// =============================================================================
// Streaming snapshot wrapper
// =============================================================================

/// Stage-1 output of the streaming parser. Holds the deserialized response
/// payload that arrived inside the terminal `response.completed` SSE event
/// (or `None` if no such event was found in the buffered stream).
#[derive(Debug, Default)]
pub struct OpenAIResponsesStream {
    pub response: Option<OpenAIResponsesResponse>,
}
