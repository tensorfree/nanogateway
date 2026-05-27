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

// =============================================================================
// Streaming events (ConverseStream)
// =============================================================================
//
// `ConverseStream` returns `application/vnd.amazon.eventstream` binary
// frames. Each frame's JSON payload deserializes to one of the
// per-event types below — the parser dispatches on the frame's
// `:event-type` header (carried alongside the JSON, not inside it).

/// `contentBlockStart` payload. Opens a new content block at `index`;
/// the `start` field seeds the block with whatever non-incremental
/// fields are known up-front (e.g. `toolUse.toolUseId + name`). The
/// initial content (`text` for text blocks) is empty and filled in by
/// subsequent `contentBlockDelta` events.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BedrockStreamContentBlockStart {
    #[serde(rename = "contentBlockIndex")]
    pub content_block_index: Option<Fallible<u32>>,
    pub start: Option<Fallible<BedrockStreamContentBlockStartShape>>,
}

/// The `start.*` union. Per the AWS `ContentBlockStart` spec the
/// documented members are `toolUse` / `image` / `toolResult`. Only
/// `toolUse` gets full typed handling (id + name seed the block
/// accumulator so subsequent input fragments aggregate correctly).
/// `image` / `toolResult` are passed through as raw `Value`s — the
/// aggregator stores them per-block and the synthetic
/// `BedrockContentBlock.extra` carries them onto the span via
/// `NanogatewayUnknown`. `toolResult.toolUseId` is required by the
/// spec, so dropping the payload (as we did before) would silently
/// lose that linkage; preserving the raw value keeps the data
/// reachable until full typed handling lands.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BedrockStreamContentBlockStartShape {
    #[serde(rename = "toolUse")]
    pub tool_use: Option<Fallible<BedrockStreamToolUseStart>>,
    pub image: Option<Fallible<Value>>,
    #[serde(rename = "toolResult")]
    pub tool_result: Option<Fallible<Value>>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BedrockStreamToolUseStart {
    #[serde(rename = "toolUseId")]
    pub tool_use_id: Option<Fallible<String>>,
    pub name: Option<Fallible<String>>,
}

/// `contentBlockDelta` payload. Carries an incremental update to the
/// block at `contentBlockIndex`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BedrockStreamContentBlockDelta {
    #[serde(rename = "contentBlockIndex")]
    pub content_block_index: Option<Fallible<u32>>,
    pub delta: Option<Fallible<BedrockStreamDelta>>,
}

/// The `delta.*` union. Per the AWS `ContentBlockDelta` spec the
/// documented members are `text` / `toolUse` / `reasoningContent` /
/// `citation` / `image` / `toolResult`. The first three are accumulated
/// into typed fields (text concatenation, tool-input JSON fragment
/// reassembly, reasoning concatenation). The latter three are still
/// emerging — full per-delta accumulation (byte-chunk concatenation
/// for image, content-array merging for toolResult, citation-chunk
/// stitching for citation) would add a lot of code for variants most
/// models don't emit on the chat path yet. Instead we deserialize them
/// as raw `Value`s and pass them through to the synthetic
/// `BedrockContentBlock.extra` map so the wire data lands on the span
/// (via `NanogatewayUnknown`) rather than collapsing to empty text.
///
/// `extra` still catches anything beyond these six — if AWS adds a
/// seventh, the aggregator surfaces it as `UnexpectedShape`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BedrockStreamDelta {
    pub text: Option<Fallible<String>>,
    #[serde(rename = "toolUse")]
    pub tool_use: Option<Fallible<BedrockStreamToolUseDelta>>,
    #[serde(rename = "reasoningContent")]
    pub reasoning_content: Option<Fallible<BedrockStreamReasoningDelta>>,
    pub citation: Option<Fallible<Value>>,
    pub image: Option<Fallible<Value>>,
    #[serde(rename = "toolResult")]
    pub tool_result: Option<Fallible<Value>>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BedrockStreamToolUseDelta {
    /// JSON fragment — concatenated across multiple delta events and
    /// parsed once at `contentBlockStop`.
    pub input: Option<Fallible<String>>,
}

/// The `delta.reasoningContent.*` union. Per the AWS
/// `ReasoningContentBlockDelta` spec the documented members are
/// `text` / `signature` / `redactedContent`. Only `text` gets full
/// typed handling (concatenated into the block's reasoning string);
/// `signature` (a verification token) and `redactedContent` (base64
/// bytes for content the model encrypted) are accumulated as raw
/// values on the block accumulator and ride to the span via
/// `BedrockContentBlock.extra` under `reasoning_signature` /
/// `reasoning_redacted` so they're available for multi-turn
/// round-tripping. Without this, a reasoning block carrying a
/// `signature` would silently lose it, breaking the contract that
/// "include the text and its signature unmodified" required by the
/// Bedrock spec for follow-up calls.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BedrockStreamReasoningDelta {
    pub text: Option<Fallible<String>>,
    pub signature: Option<Fallible<String>>,
    #[serde(rename = "redactedContent")]
    pub redacted_content: Option<Fallible<String>>,
}

/// `messageStart` payload.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BedrockStreamMessageStart {
    pub role: Option<Fallible<String>>,
}

/// `messageStop` payload.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BedrockStreamMessageStop {
    #[serde(rename = "stopReason")]
    pub stop_reason: Option<Fallible<String>>,
}

/// `contentBlockStop` payload. The aggregator doesn't read any fields
/// — the per-index accumulator already holds the block state — but we
/// still deserialize so a malformed payload surfaces as `InvalidJson`
/// instead of being silently skipped (which would create a coverage
/// gap relative to every other event type going through `parse_event`).
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BedrockStreamContentBlockStop {
    #[serde(rename = "contentBlockIndex")]
    pub content_block_index: Option<Fallible<u32>>,
}

/// `metadata` payload — usage + (unused) metrics / trace.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BedrockStreamMetadata {
    pub usage: Option<Fallible<BedrockUsage>>,
}

/// Exception payload (for `:message-type = "exception"` frames). Same
/// shape as AWS-SDK exceptions: a `message` string.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BedrockStreamException {
    pub message: Option<Fallible<String>>,
}
