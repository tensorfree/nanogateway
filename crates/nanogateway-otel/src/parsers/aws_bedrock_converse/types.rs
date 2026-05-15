//! Wire-level mirror types for AWS Bedrock `Converse` /
//! `ConverseStream` requests and `Converse`'s non-streaming response.
//!
//! Unlike Anthropic/OpenAI, Bedrock content blocks have no `type`
//! discriminator: the *first present key* names the block (e.g. `text`,
//! `image`, `toolUse`, `toolResult`, `reasoningContent`, ...). To stay
//! resilient against unknown / future variants we deserialize each block
//! as a flat struct where every known key is an optional field, with
//! `extra` capturing anything else verbatim.
//!
//! Field-level resilience follows the same `Fallible` pattern as the
//! other parsers: `Option<T>` becomes `Option<Fallible<T>>`, and `Vec<T>`
//! becomes `Fallible<Vec<T>>`, so a single bad value doesn't sink the
//! surrounding container.
//!
//! Notes specific to Bedrock:
//!
//! - `modelId` lives in the URL path, not the body. We don't surface it
//!   from the request body parser.
//! - Streaming uses `application/vnd.amazon.eventstream` (binary frames),
//!   not SSE. The streaming response parser is intentionally not wired
//!   up here — request parsing is the only part shared with the
//!   non-streaming endpoint.
//!
//! ## Fields parsed away (not surfaced)
//!
//! These Bedrock fields are deliberately *not* deserialized — there's
//! no slot for them on the OTel GenAi parts and they'd just be parsed
//! to be discarded:
//!
//! - `additionalModelRequestFields` (request) — model-specific extras
//!   (e.g. `top_k` for Anthropic-on-Bedrock). No spec-blessed OTel
//!   attribute; a unified "extras" strategy would surface these later
//!   (see review feedback on the Gemini parser).
//! - `metrics.latencyMs` (response) — the OTel SDK records span
//!   duration on its own.
//! - `usage.totalTokens` (response) — derivable from input + output.
//! - `output.message.content[*].toolResult.status` — no `status` slot
//!   on `GenAiPart::ToolCallResponse`.
//! - `output.message.content[*].reasoningContent.reasoningText.signature` —
//!   no provenance slot on `GenAiPart::Reasoning`.
//! - `output.message.content[*].reasoningContent.redactedContent` —
//!   the redacted reasoning blob has no slot either; a block carrying
//!   only `redactedContent` falls through to an empty `Reasoning` part
//!   so the structural signal lands.

use crate::loose::Fallible;
use serde::Deserialize;
use serde_json::{Map, Value};

// =============================================================================
// Request
// =============================================================================

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BedrockConverseRequest {
    pub messages: Option<Fallible<Vec<BedrockMessage>>>,
    pub system: Option<Fallible<Vec<BedrockSystemContentBlock>>>,
    #[serde(rename = "inferenceConfig")]
    pub inference_config: Option<Fallible<BedrockInferenceConfig>>,
    #[serde(rename = "toolConfig")]
    pub tool_config: Option<Fallible<BedrockToolConfig>>,
    /// Bedrock's literal `requestMetadata` field — string-to-string map
    /// used for invocation logging. Surfaced verbatim onto
    /// [`crate::parts::ChatCompletionRequestParts::request_metadata`].
    #[serde(rename = "requestMetadata")]
    pub request_metadata: Option<Fallible<Value>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BedrockMessage {
    pub role: Option<Fallible<String>>,
    pub content: Option<Fallible<Vec<BedrockContentBlock>>>,
}

/// One content block. Bedrock has no `type` tag — the first present key
/// identifies the block kind. Every known variant is a flat `Option`
/// field; unknown / future variants land in `extra`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BedrockContentBlock {
    pub text: Option<Fallible<String>>,
    pub image: Option<Fallible<BedrockImageBlock>>,
    pub document: Option<Fallible<BedrockDocumentBlock>>,
    pub video: Option<Fallible<Value>>,
    #[serde(rename = "toolUse")]
    pub tool_use: Option<Fallible<BedrockToolUse>>,
    #[serde(rename = "toolResult")]
    pub tool_result: Option<Fallible<BedrockToolResult>>,
    #[serde(rename = "reasoningContent")]
    pub reasoning_content: Option<Fallible<BedrockReasoningContent>>,
    #[serde(rename = "guardContent")]
    pub guard_content: Option<Fallible<Value>>,
    #[serde(rename = "cachePoint")]
    pub cache_point: Option<Fallible<Value>>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// `system[*]` — same shape as a content block but with a smaller
/// allowed variant set in practice (`text`, `guardContent`,
/// `cachePoint`). Deserialized as a content block for simplicity; the
/// mapper only cares about `text`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BedrockSystemContentBlock {
    pub text: Option<Fallible<String>>,
    #[serde(rename = "guardContent")]
    pub guard_content: Option<Fallible<Value>>,
    #[serde(rename = "cachePoint")]
    pub cache_point: Option<Fallible<Value>>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BedrockImageBlock {
    pub format: Option<Fallible<String>>,
    pub source: Option<Fallible<BedrockBlobSource>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BedrockDocumentBlock {
    pub format: Option<Fallible<String>>,
    pub name: Option<Fallible<String>>,
    pub source: Option<Fallible<BedrockBlobSource>>,
}

/// Bedrock's image / document `source` union. Either inline `bytes`
/// (base64) or a `s3Location`. We surface `bytes` as the `Blob.content`
/// when present, and an `s3Location` URI when not.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BedrockBlobSource {
    pub bytes: Option<Fallible<String>>,
    #[serde(rename = "s3Location")]
    pub s3_location: Option<Fallible<BedrockS3Location>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BedrockS3Location {
    pub uri: Option<Fallible<String>>,
    #[serde(rename = "bucketOwner")]
    pub bucket_owner: Option<Fallible<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BedrockToolUse {
    #[serde(rename = "toolUseId")]
    pub tool_use_id: Option<Fallible<String>>,
    pub name: Option<Fallible<String>>,
    pub input: Option<Fallible<Value>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BedrockToolResult {
    #[serde(rename = "toolUseId")]
    pub tool_use_id: Option<Fallible<String>>,
    pub content: Option<Fallible<Value>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BedrockReasoningContent {
    #[serde(rename = "reasoningText")]
    pub reasoning_text: Option<Fallible<BedrockReasoningText>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BedrockReasoningText {
    pub text: Option<Fallible<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BedrockInferenceConfig {
    #[serde(rename = "maxTokens")]
    pub max_tokens: Option<Fallible<i64>>,
    pub temperature: Option<Fallible<f64>>,
    #[serde(rename = "topP")]
    pub top_p: Option<Fallible<f64>>,
    #[serde(rename = "stopSequences")]
    pub stop_sequences: Option<Fallible<Vec<String>>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BedrockToolConfig {
    pub tools: Option<Fallible<Vec<BedrockTool>>>,
    /// Bedrock's `toolChoice` is one of `{auto: {}}` / `{any: {}}` /
    /// `{tool: {name}}` / `{none: {}}`. We preserve the shape verbatim
    /// on [`crate::parts::ChatCompletionRequestParts::tool_choice`].
    #[serde(rename = "toolChoice")]
    pub tool_choice: Option<Fallible<Value>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BedrockTool {
    #[serde(rename = "toolSpec")]
    pub tool_spec: Option<Fallible<BedrockToolSpec>>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BedrockToolSpec {
    pub name: Option<Fallible<String>>,
    pub description: Option<Fallible<String>>,
    #[serde(rename = "inputSchema")]
    pub input_schema: Option<Fallible<BedrockInputSchema>>,
}

/// `inputSchema` is a union: `{json: <schema>}` is the common case;
/// `{content: <schema>}` exists for some models. We capture both as
/// `Value` and let the mapper pull whichever is present.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BedrockInputSchema {
    pub json: Option<Fallible<Value>>,
    pub content: Option<Fallible<Value>>,
}

// =============================================================================
// Response (non-streaming)
// =============================================================================

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BedrockConverseResponse {
    pub output: Option<Fallible<BedrockConverseOutput>>,
    #[serde(rename = "stopReason")]
    pub stop_reason: Option<Fallible<String>>,
    pub usage: Option<Fallible<BedrockUsage>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BedrockConverseOutput {
    pub message: Option<Fallible<BedrockMessage>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BedrockUsage {
    #[serde(rename = "inputTokens")]
    pub input_tokens: Option<Fallible<i64>>,
    #[serde(rename = "outputTokens")]
    pub output_tokens: Option<Fallible<i64>>,
    #[serde(rename = "cacheReadInputTokens")]
    pub cache_read_input_tokens: Option<Fallible<i64>>,
    #[serde(rename = "cacheWriteInputTokens")]
    pub cache_write_input_tokens: Option<Fallible<i64>>,
}
