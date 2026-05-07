//! Wire-level mirror types for the OpenAI Chat Completions request body.
//!
//! These structs are deserialized from the inbound request; they tolerate
//! anything that valid OpenAI traffic might emit (extra fields, missing
//! optional fields, content as either a string or an array). The lossy
//! mapping into OTel-shaped `RequestParts` happens in
//! [`crate::parsers::openai_chat`] via [`IntoGenAi`](crate::IntoGenAi).
//!
//! Every field is wrapped in [`Fallible<T>`](crate::fallible::Fallible)
//! (or `Option<Fallible<T>>` where the wire field was already optional), so
//! a single field whose JSON value doesn't fit the expected type lands as
//! `Fallible::Err(msg)` instead of failing the whole struct. The
//! enclosing struct's `#[serde(default)]` handles missing fields.
//!
//! `Fallible::Err` instances are propagated to `RequestPart`s
//! (and nested types). When we record OpenTelemetry attributes on
//! our span, we use the `record_field` helper to process `Fallible::Err`,
//! attaching error information to the span (and skipping the recording
//! of a value for the normal field name).
//! This lets us report useful errors to OTEL consumers by re-using
//! the GenAI field names (e.g. `gen_ai.request.model`) for the error message,
//! without needing to obtain the original location of the `Fallible::Err` instance
//! within the original JSON payload (which is quite tricky to accomplish with Serde)

use crate::fallible::Fallible;
use serde::Deserialize;
use serde_json::{Map, Value};

/// Top-level request body. Mirrors `POST /v1/chat/completions`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIChatCompletionsRequest {
    pub model: Option<Fallible<String>>,
    pub messages: Fallible<Vec<OpenAIMessage>>,
    pub tools: Option<Fallible<Vec<OpenAITool>>>,

    // Sampling
    pub temperature: Option<Fallible<f64>>,
    pub top_p: Option<Fallible<f64>>,
    pub max_tokens: Option<Fallible<i64>>,
    pub max_completion_tokens: Option<Fallible<i64>>,
    pub frequency_penalty: Option<Fallible<f64>>,
    pub presence_penalty: Option<Fallible<f64>>,
    pub seed: Option<Fallible<i64>>,
    pub n: Option<Fallible<u32>>,

    pub stream: Option<Fallible<bool>>,
    pub stop: Option<Fallible<OpenAIStop>>,
    pub response_format: Option<Fallible<OpenAIResponseFormat>>,
}

/// Single chat message. Role is loose-parsed (any string accepted), content
/// can be string, array of parts, or null.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIMessage {
    pub role: Option<Fallible<String>>,
    pub content: Option<Fallible<OpenAIMessageContent>>,
    pub name: Option<Fallible<String>>,
    pub tool_calls: Option<Fallible<Vec<OpenAIToolCall>>>,
    pub tool_call_id: Option<Fallible<String>>,
}

/// `messages[*].content` — string OR array of typed parts.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum OpenAIMessageContent {
    /// `"content": "hello"`
    Text(String),
    /// `"content": [{"type": "text", "text": "..."}, ...]`
    Parts(Vec<OpenAIContentPart>),
}

/// One element of `content` when it's an array. We keep the type tag and
/// pass everything else through as `extra` so the OTel mapping can pull
/// shape-specific fields (`text`, `image_url.url`, etc.).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIContentPart {
    #[serde(rename = "type")]
    pub r#type: Option<Fallible<String>>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Tool call inside an assistant message.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIToolCall {
    pub id: Option<Fallible<String>>,
    #[serde(rename = "type")]
    pub r#type: Option<Fallible<String>>,
    pub function: Option<Fallible<OpenAIToolCallFunction>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIToolCallFunction {
    pub name: Option<Fallible<String>>,
    /// OpenAI passes function arguments as a JSON-encoded **string**, not a
    /// JSON object. The mapping layer attempts a second parse to recover the
    /// structured value; on failure, the raw string is preserved as a
    /// `Value::String`.
    pub arguments: Option<Fallible<String>>,
}

/// Tool definition exposed in `tools[*]`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAITool {
    #[serde(rename = "type")]
    pub r#type: Option<Fallible<String>>,
    pub function: Option<Fallible<OpenAIFunctionDef>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIFunctionDef {
    pub name: Option<Fallible<String>>,
    pub description: Option<Fallible<String>>,
    /// JSON Schema (draft-07) describing the tool's parameters.
    pub parameters: Option<Fallible<Value>>,
}

/// `stop` accepts either a single string or a list of strings.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum OpenAIStop {
    Single(String),
    Multiple(Vec<String>),
}

/// `response_format = { "type": "json_object" | "json_schema" | "text", ... }`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIResponseFormat {
    #[serde(rename = "type")]
    pub r#type: Option<Fallible<String>>,
}

// =============================================================================
// Response types — `chat.completion` envelope
// =============================================================================

/// Top-level non-streaming response body. Streaming uses
/// `chat.completion.chunk` with deltas — that mirror lands in PR 9.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIChatCompletionsResponse {
    pub id: Option<Fallible<String>>,
    pub object: Option<Fallible<String>>,
    pub created: Option<Fallible<i64>>,
    pub model: Option<Fallible<String>>,
    pub choices: Fallible<Vec<OpenAIChoice>>,
    pub usage: Option<Fallible<OpenAIUsage>>,
    pub system_fingerprint: Option<Fallible<String>>,
}

/// One generation. `index` is 0-based and gives the slot in `choices`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIChoice {
    pub index: Option<Fallible<u32>>,
    pub message: Option<Fallible<OpenAIChoiceMessage>>,
    pub finish_reason: Option<Fallible<String>>,
}

/// Output message attached to a choice.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIChoiceMessage {
    pub role: Option<Fallible<String>>,
    pub content: Option<Fallible<OpenAIMessageContent>>,
    pub tool_calls: Option<Fallible<Vec<OpenAIToolCall>>>,
    pub refusal: Option<Fallible<String>>,
}

/// Token-usage block. OpenAI added `*_tokens_details` for cache visibility
/// in late 2024; older envelopes lack the field and `serde(default)`
/// handles that.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIUsage {
    pub prompt_tokens: Option<Fallible<i64>>,
    pub completion_tokens: Option<Fallible<i64>>,
    pub total_tokens: Option<Fallible<i64>>,
    pub prompt_tokens_details: Option<Fallible<OpenAIPromptTokensDetails>>,
    pub completion_tokens_details: Option<Fallible<OpenAICompletionTokensDetails>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIPromptTokensDetails {
    pub cached_tokens: Option<Fallible<i64>>,
    pub audio_tokens: Option<Fallible<i64>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAICompletionTokensDetails {
    pub reasoning_tokens: Option<Fallible<i64>>,
    pub audio_tokens: Option<Fallible<i64>>,
}

// =============================================================================
// Streaming response — `chat.completion.chunk` events
// =============================================================================
//
// OpenAI's streaming response is an SSE stream of `data: {chunk}\n\n`
// events terminated by `data: [DONE]`. Each chunk has the same envelope as
// the non-streaming response but with a `delta` per choice instead of a
// `message`. Across chunks the parser concatenates text content and tool
// call arguments per index.

/// One `chat.completion.chunk` event payload.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIChatCompletionChunk {
    pub id: Option<Fallible<String>>,
    pub object: Option<Fallible<String>>,
    pub created: Option<Fallible<i64>>,
    pub model: Option<Fallible<String>>,
    pub choices: Fallible<Vec<OpenAIChunkChoice>>,
    /// Populated only on the final chunk and only when the request set
    /// `stream_options.include_usage = true`. When absent, usage is not
    /// recorded for streaming responses.
    pub usage: Option<Fallible<OpenAIUsage>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIChunkChoice {
    pub index: Option<Fallible<u32>>,
    pub delta: Option<Fallible<OpenAIDelta>>,
    pub finish_reason: Option<Fallible<String>>,
}

/// Incremental delta. Each field is set only on the chunks where it
/// actually changes; the aggregator concatenates `content` and per-tool-call
/// `arguments` strings, and remembers the last `role` / `finish_reason`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIDelta {
    pub role: Option<Fallible<String>>,
    /// Streaming content is always a string (no parts array). The
    /// non-streaming response can use either; we use one type for both.
    pub content: Option<Fallible<String>>,
    pub tool_calls: Option<Fallible<Vec<OpenAIDeltaToolCall>>>,
    pub refusal: Option<Fallible<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIDeltaToolCall {
    /// Required to disambiguate concurrent tool calls in a single response;
    /// the same `index` across chunks references the same tool call.
    pub index: Option<Fallible<u32>>,
    pub id: Option<Fallible<String>>,
    #[serde(rename = "type")]
    pub r#type: Option<Fallible<String>>,
    pub function: Option<Fallible<OpenAIDeltaToolCallFunction>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIDeltaToolCallFunction {
    pub name: Option<Fallible<String>>,
    /// Streamed in pieces — concat across chunks, then JSON-parse once at
    /// the end (same logic as the non-streaming `tool_calls.arguments`).
    pub arguments: Option<Fallible<String>>,
}
