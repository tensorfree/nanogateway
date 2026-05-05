//! Wire-level mirror types for the OpenAI Chat Completions request body.
//!
//! These structs are deserialized from the inbound request; they tolerate
//! anything that valid OpenAI traffic might emit (extra fields, missing
//! optional fields, content as either a string or an array). The lossy
//! mapping into OTel-shaped `RequestParts` happens in
//! [`crate::parsers::openai_chat`] via [`IntoGenAi`](crate::IntoGenAi).
//!
//! Every field is optional / defaultable. `LooseParseFromBytes` never fails
//! on missing fields; only on JSON-level malformation.

use serde::Deserialize;
use serde_json::{Map, Value};

/// Top-level request body. Mirrors `POST /v1/chat/completions`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIChatCompletionsRequest {
    pub model: Option<String>,
    pub messages: Vec<OpenAIMessage>,
    pub tools: Option<Vec<OpenAITool>>,

    // Sampling
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub max_tokens: Option<i64>,
    pub max_completion_tokens: Option<i64>,
    pub frequency_penalty: Option<f64>,
    pub presence_penalty: Option<f64>,
    pub seed: Option<i64>,
    pub n: Option<u32>,

    pub stream: Option<bool>,
    pub stop: Option<OpenAIStop>,
    pub response_format: Option<OpenAIResponseFormat>,
}

/// Single chat message. Role is loose-parsed (any string accepted), content
/// can be string, array of parts, or null.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIMessage {
    pub role: Option<String>,
    pub content: Option<OpenAIMessageContent>,
    pub name: Option<String>,
    pub tool_calls: Option<Vec<OpenAIToolCall>>,
    pub tool_call_id: Option<String>,
}

/// `messages[*].content` — string OR array of typed parts.
#[derive(Debug, Deserialize)]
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
#[derive(Debug, Deserialize)]
pub struct OpenAIContentPart {
    #[serde(rename = "type", default)]
    pub r#type: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Tool call inside an assistant message.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIToolCall {
    pub id: Option<String>,
    #[serde(rename = "type")]
    pub r#type: Option<String>,
    pub function: Option<OpenAIToolCallFunction>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIToolCallFunction {
    pub name: Option<String>,
    /// OpenAI passes function arguments as a JSON-encoded **string**, not a
    /// JSON object. The mapping layer attempts a second parse to recover the
    /// structured value; on failure, the raw string is preserved as a
    /// `Value::String`.
    pub arguments: Option<String>,
}

/// Tool definition exposed in `tools[*]`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAITool {
    #[serde(rename = "type")]
    pub r#type: Option<String>,
    pub function: Option<OpenAIFunctionDef>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIFunctionDef {
    pub name: Option<String>,
    pub description: Option<String>,
    /// JSON Schema (draft-07) describing the tool's parameters.
    pub parameters: Option<Value>,
}

/// `stop` accepts either a single string or a list of strings.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum OpenAIStop {
    Single(String),
    Multiple(Vec<String>),
}

/// `response_format = { "type": "json_object" | "json_schema" | "text", ... }`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIResponseFormat {
    #[serde(rename = "type")]
    pub r#type: Option<String>,
}

// =============================================================================
// Response types — `chat.completion` envelope
// =============================================================================

/// Top-level non-streaming response body. Streaming uses
/// `chat.completion.chunk` with deltas — that mirror lands in PR 9.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIChatCompletionsResponse {
    pub id: Option<String>,
    pub object: Option<String>,
    pub created: Option<i64>,
    pub model: Option<String>,
    pub choices: Vec<OpenAIChoice>,
    pub usage: Option<OpenAIUsage>,
    pub system_fingerprint: Option<String>,
}

/// One generation. `index` is 0-based and gives the slot in `choices`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIChoice {
    pub index: Option<u32>,
    pub message: Option<OpenAIChoiceMessage>,
    pub finish_reason: Option<String>,
}

/// Output message attached to a choice.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIChoiceMessage {
    pub role: Option<String>,
    pub content: Option<OpenAIMessageContent>,
    pub tool_calls: Option<Vec<OpenAIToolCall>>,
    pub refusal: Option<String>,
}

/// Token-usage block. OpenAI added `*_tokens_details` for cache visibility
/// in late 2024; older envelopes lack the field and `serde(default)`
/// handles that.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIUsage {
    pub prompt_tokens: Option<i64>,
    pub completion_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
    pub prompt_tokens_details: Option<OpenAIPromptTokensDetails>,
    pub completion_tokens_details: Option<OpenAICompletionTokensDetails>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAIPromptTokensDetails {
    pub cached_tokens: Option<i64>,
    pub audio_tokens: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenAICompletionTokensDetails {
    pub reasoning_tokens: Option<i64>,
    pub audio_tokens: Option<i64>,
}
