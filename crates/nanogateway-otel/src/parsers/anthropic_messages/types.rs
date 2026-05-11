//! Wire-level mirror types for `POST /v1/messages` (Anthropic Messages).
//!
//! Anthropic's wire format differs from OpenAI's in three structural ways
//! that justify a separate parser rather than a thin shim:
//!
//! - `system` is a TOP-LEVEL field, not a `messages[]` entry with role
//!   `system`. It can be a string OR an array of content blocks.
//! - Roles are `user` and `assistant` only. Tool calls/results are
//!   represented as content blocks inside an assistant or user message,
//!   not as separate roles.
//! - Tool definitions use `{name, description, input_schema}` (no
//!   wrapping `type: function` envelope).
//!
//! Streaming uses named SSE events (`event: message_start` /
//! `content_block_start` / `content_block_delta` / `content_block_stop` /
//! `message_delta` / `message_stop`) with explicit content-block lifecycle
//! — quite different from OpenAI's per-chunk `delta` shape. The mirror
//! types here cover both wire formats.
//!
//! Every leaf field is wrapped with [`Fallible`]: `Option<T>` becomes
//! `Option<Fallible<T>>`, and `Vec<T>` becomes `Fallible<Vec<T>>` — the
//! `Fallible` lives outside the `Vec`, so a single bad value at one field
//! never sinks the rest of the request.

use crate::loose::Fallible;
use serde::Deserialize;
use serde_json::{Map, Value};

// =============================================================================
// Request
// =============================================================================

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct AnthropicMessagesRequest {
    pub model: Option<Fallible<String>>,
    pub messages: Fallible<Vec<AnthropicMessage>>,
    /// Top-level system instructions. May be a string or a list of content
    /// blocks (all text-typed in practice; cache-control variants exist).
    pub system: Option<Fallible<AnthropicSystem>>,
    pub max_tokens: Option<Fallible<i64>>,
    pub temperature: Option<Fallible<f64>>,
    pub top_p: Option<Fallible<f64>>,
    pub top_k: Option<Fallible<i64>>,
    pub stop_sequences: Option<Fallible<Vec<String>>>,
    pub stream: Option<Fallible<bool>>,
    pub tools: Option<Fallible<Vec<AnthropicTool>>>,
    /// Anthropic's `tool_choice` shape varies (`{type: "auto"|"any"|"tool"|"none"}`).
    /// Preserved verbatim; surfaced on `RequestParts::tool_choice`.
    pub tool_choice: Option<Fallible<Value>>,
    /// Anthropic request metadata (e.g. `{"user_id": "..."}`). Preserved
    /// verbatim; surfaced on `RequestParts::request_metadata`.
    pub metadata: Option<Fallible<Value>>,
    /// Extended-thinking config — `{"type":"enabled","budget_tokens":N}` or
    /// `{"type":"adaptive"}`. Preserved verbatim; surfaced on
    /// `RequestParts::reasoning`.
    pub thinking: Option<Fallible<Value>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct AnthropicMessage {
    pub role: Option<Fallible<String>>,
    pub content: Option<Fallible<AnthropicContent>>,
}

/// `messages[*].content` — string OR list of content blocks.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum AnthropicContent {
    Text(String),
    Blocks(Vec<AnthropicContentBlock>),
}

/// One content block. The `type` tag determines the field set; we keep
/// every other field via `extra` so the OTel mapper can pull what it needs.
///
/// Known types: `text`, `image`, `tool_use`, `tool_result`, `thinking`,
/// `document`, plus Anthropic's evolving extended-thinking variants.
#[derive(Debug, Default, Deserialize)]
pub struct AnthropicContentBlock {
    #[serde(rename = "type", default)]
    pub r#type: Option<Fallible<String>>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// `system` — string OR list of content blocks. Anthropic's blocks here are
/// always `text`-typed in practice (cache-control variants don't change the
/// content shape from our parser's POV).
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum AnthropicSystem {
    Text(String),
    Blocks(Vec<AnthropicContentBlock>),
}

/// Anthropic accepts two tool shapes:
///
/// - Custom (function) tools — no `type` field, or `type: "custom"`. Carry
///   `name`, `description`, `input_schema`.
/// - Server / provider tools — `type: "web_search_..."`, `"bash_..."`,
///   `"computer_..."`, `"code_execution_..."`, etc. The set evolves; we
///   preserve `type` and any non-canonical fields via `extra` so the OTel
///   mapper can route them through `GenAiToolDefinition::Generic`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct AnthropicTool {
    #[serde(rename = "type")]
    pub r#type: Option<Fallible<String>>,
    pub name: Option<Fallible<String>>,
    pub description: Option<Fallible<String>>,
    /// JSON Schema describing the tool's parameters. Anthropic calls this
    /// `input_schema`; OTel `gen_ai.tool.definitions` calls it `parameters`.
    pub input_schema: Option<Fallible<Value>>,
    /// Catches `cache_control`, `strict`, and provider-tool-specific config
    /// (e.g. server-tool versioning, `web_search.max_uses`,
    /// `computer.display_width_px`).
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

// =============================================================================
// Response
// =============================================================================

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct AnthropicMessagesResponse {
    pub id: Option<Fallible<String>>,
    #[serde(rename = "type")]
    pub r#type: Option<Fallible<String>>,
    pub role: Option<Fallible<String>>,
    pub model: Option<Fallible<String>>,
    pub content: Fallible<Vec<AnthropicContentBlock>>,
    pub stop_reason: Option<Fallible<String>>,
    pub stop_sequence: Option<Fallible<String>>,
    pub usage: Option<Fallible<AnthropicUsage>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct AnthropicUsage {
    pub input_tokens: Option<Fallible<i64>>,
    pub output_tokens: Option<Fallible<i64>>,
    /// Tokens written to Anthropic's prompt-cache during this request.
    pub cache_creation_input_tokens: Option<Fallible<i64>>,
    /// Tokens served from cache for this request.
    pub cache_read_input_tokens: Option<Fallible<i64>>,
}

// =============================================================================
// Streaming events
// =============================================================================
//
// Anthropic streams as named SSE events. The `data:` payload of every event
// is JSON with a `type` field that mirrors the event name (e.g.
// `event: message_start` carries `data: {"type":"message_start", ...}`). We
// dispatch on the data's `type` field for robustness — some upstreams omit
// the `event:` line.

/// Tagged enum of Anthropic streaming events. Untagged variants on a
/// permissive `extra: Value` make the parse forgiving of unrecognized event
/// types and field additions.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AnthropicStreamEvent {
    MessageStart(MessageStart),
    ContentBlockStart(ContentBlockStart),
    ContentBlockDelta(ContentBlockDelta),
    ContentBlockStop(ContentBlockStop),
    MessageDelta(MessageDelta),
    MessageStop,
    Ping,
    Error(StreamError),
    /// Catch-all for events Anthropic adds in the future. Captured so the
    /// per-event count stays right but otherwise unused.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct MessageStart {
    pub message: Option<Fallible<MessageStartPayload>>,
}

/// Payload of `message_start`. `content` is always `[]` on `message_start`,
/// so it's not modeled here — we only pull what later events update.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct MessageStartPayload {
    pub id: Option<Fallible<String>>,
    pub role: Option<Fallible<String>>,
    pub model: Option<Fallible<String>>,
    pub usage: Option<Fallible<AnthropicUsage>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ContentBlockStart {
    pub index: Option<Fallible<u32>>,
    pub content_block: Option<Fallible<AnthropicContentBlock>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ContentBlockDelta {
    pub index: Option<Fallible<u32>>,
    pub delta: Option<Fallible<ContentBlockDeltaInner>>,
}

/// Shape of `content_block_delta.delta`. We dispatch on `type`:
/// - `text_delta`: append `text` to the running text block
/// - `input_json_delta`: append `partial_json` to the running tool_use's
///   accumulated arguments string
/// - `thinking_delta`: append `thinking` to the running reasoning block
/// - anything else: ignored (with a recorded error)
#[derive(Debug, Default, Deserialize)]
pub struct ContentBlockDeltaInner {
    #[serde(rename = "type", default)]
    pub r#type: Option<Fallible<String>>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ContentBlockStop {
    pub index: Option<Fallible<u32>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct MessageDelta {
    pub delta: Option<Fallible<MessageDeltaInner>>,
    pub usage: Option<Fallible<AnthropicUsage>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct MessageDeltaInner {
    pub stop_reason: Option<Fallible<String>>,
    pub stop_sequence: Option<Fallible<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct StreamError {
    pub error: Option<Fallible<Value>>,
}
