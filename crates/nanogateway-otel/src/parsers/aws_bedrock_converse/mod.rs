//! AWS Bedrock `Converse` / `ConverseStream` parser.
//!
//! ## Reference docs
//!
//! - [`Converse` REST reference](https://docs.aws.amazon.com/bedrock/latest/APIReference/API_runtime_Converse.html)
//!   — request body, response body, all enums.
//! - [`ConverseStream`](https://docs.aws.amazon.com/bedrock/latest/APIReference/API_runtime_ConverseStream.html)
//!   — identical request shape; response is an
//!   `application/vnd.amazon.eventstream` binary frame stream (not SSE).
//! - [Content / ContentBlock](https://docs.aws.amazon.com/bedrock/latest/APIReference/API_runtime_ContentBlock.html)
//!   — polymorphic block shape (text / image / document / toolUse / etc.).
//! - [InferenceConfiguration](https://docs.aws.amazon.com/bedrock/latest/APIReference/API_runtime_InferenceConfiguration.html)
//!   — maxTokens, temperature, topP, stopSequences.
//! - [TokenUsage](https://docs.aws.amazon.com/bedrock/latest/APIReference/API_runtime_TokenUsage.html)
//!   — inputTokens, outputTokens, totalTokens, cache-related fields.
//! - [OTel GenAI semantic conventions](https://opentelemetry.io/docs/specs/semconv/gen-ai/)
//!   — target schema.
//! - Local quick reference: [`REFERENCE.md`](./REFERENCE.md) —
//!   field-by-field wire shape, content-block dispatch order,
//!   stopReason mapping, and the deliberately-dropped fields.
//!
//! ## Scope
//!
//! - **Request parsing**: handles both `Converse` and `ConverseStream`
//!   (request bodies are byte-identical).
//! - **Non-streaming response parsing**: `Converse`. Yields token
//!   usage, output messages, and finish reason.
//! - **Streaming response parsing**: `ConverseStream`. Decodes the
//!   `application/vnd.amazon.eventstream` binary frames via the AWS
//!   SDK's [`aws_smithy_eventstream::frame::MessageFrameDecoder`]
//!   (wrapped in [`eventstream`]), runs a state machine over the
//!   per-event JSON payloads (`messageStart` → `contentBlockStart` →
//!   `contentBlockDelta` × N → `contentBlockStop` → `messageStop` →
//!   `metadata`), and materializes a synthetic
//!   [`BedrockConverseResponse`] that the non-streaming
//!   [`IntoGenAi<ResponseParts>`] turns into span attributes — keeps
//!   the OTel mapping logic in one place. Exception frames
//!   (throttling, validation, ...) are surfaced as parse errors on
//!   the span without sinking partial output.
//!
//! ## Wire-format adaptations
//!
//! 1. `modelId` is in the URL path, not the body — `request.model` stays
//!    `None`; the dispatch layer extracts the model from the route.
//! 2. Content blocks have **no `type` discriminator** — the first
//!    present key (`text`, `image`, `toolUse`, ...) names the block.
//!    [`convert_content_block`] dispatches by checking each key in turn.
//! 3. `system` is always an array of content blocks (no string variant
//!    as in Anthropic); each block is typically `{text: "..."}`.
//! 4. `toolConfig.tools[].toolSpec` carries `{name, description,
//!    inputSchema: {json | content}}` — the schema is unwrapped to a
//!    `Value` for [`GenAiToolDefinition::Function::parameters`].
//! 5. `stopReason` maps to [`GenAiKnownFinishReason`]: `end_turn` /
//!    `stop_sequence` → Stop, `max_tokens` /
//!    `model_context_window_exceeded` → Length, `tool_use` → ToolCall,
//!    `content_filtered` / `guardrail_intervened` → ContentFilter,
//!    everything else → Custom string (preserves wire value for debug).
//! 6. Usage: `cacheReadInputTokens` → `cache_read`,
//!    `cacheWriteInputTokens` → `cache_creation`. Mirrors Anthropic's
//!    cache token reporting.

pub mod eventstream;
pub mod types;

use crate::extractor::{IntoGenAi, loose_extract, loose_extract_from_value, with_scope};
use crate::loose::{Fallible, Loose, ParseErr, ParseErrorKind, ParseErrorScope};
use crate::parsers::aws_bedrock_converse::eventstream::{EventStreamFrame, decode_all};
use crate::parsers::shared::{ok_nonempty, opt_into_ok, role_to_genai, wrap_ok};
use crate::parts::{
    ChatCompletionRequestParts, ChatCompletionResponseParts, RequestParts, ResponseParts,
    SamplingParams, TokenUsage,
};
use nanogateway_genai_types::{
    GenAiFinishReason, GenAiInputMessage, GenAiKnownFinishReason, GenAiKnownModality,
    GenAiModality, GenAiOutputMessage, GenAiPart, GenAiToolDefinition,
};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

pub use types::{
    BedrockBlobSource, BedrockContentBlock, BedrockConverseOutput, BedrockConverseRequest,
    BedrockConverseResponse, BedrockDocumentBlock, BedrockImageBlock, BedrockInferenceConfig,
    BedrockInputSchema, BedrockMessage, BedrockReasoningContent, BedrockReasoningText,
    BedrockS3Location, BedrockStreamContentBlockDelta, BedrockStreamContentBlockStart,
    BedrockStreamContentBlockStop, BedrockStreamException, BedrockStreamMessageStart,
    BedrockStreamMessageStop, BedrockStreamMetadata, BedrockSystemContentBlock, BedrockTool,
    BedrockToolConfig, BedrockToolResult, BedrockToolSpec, BedrockToolUse, BedrockUsage,
};

// =============================================================================
// Stage 2: typed mirrors -> OTel parts
// (Stage 1 is the blanket impl in `crate::extractor`.)
// =============================================================================

impl IntoGenAi<RequestParts> for BedrockConverseRequest {
    fn into_gen_ai(self, _scope: &ParseErrorScope) -> RequestParts {
        let BedrockInferenceConfig {
            max_tokens,
            temperature,
            top_p,
            stop_sequences,
        } = opt_into_ok(self.inference_config).unwrap_or_default();

        let sampling = SamplingParams {
            temperature,
            top_p,
            // Bedrock Converse has no `topK` in the base schema —
            // model-specific extension (lands in
            // `additionalModelRequestFields`).
            top_k: None,
            max_tokens,
            // No frequency / presence penalties in the base schema.
            frequency_penalty: None,
            presence_penalty: None,
        };

        // System instructions — array of system content blocks. Each
        // block is mapped through the same content-block converter as
        // message parts; in practice only `text` lands here.
        let system_instructions: Option<Fallible<Vec<GenAiPart>>> = match self.system {
            Some(Fallible::Ok(blocks)) => {
                let parts: Vec<GenAiPart> = blocks.into_iter().map(convert_system_block).collect();
                ok_nonempty(parts)
            }
            Some(Fallible::Err(e)) => Some(Fallible::Err(e)),
            None => None,
        };

        let messages: Option<Fallible<Vec<GenAiInputMessage>>> = match self.messages {
            Some(Fallible::Ok(msgs)) => {
                let mut out: Vec<GenAiInputMessage> = Vec::with_capacity(msgs.len());
                for msg in msgs {
                    let role_str = opt_into_ok(msg.role).unwrap_or_default();
                    let role = role_to_genai(role_str.as_str());
                    let parts = match opt_into_ok(msg.content) {
                        Some(blocks) => blocks.into_iter().map(convert_content_block).collect(),
                        None => Vec::new(),
                    };
                    out.push(GenAiInputMessage {
                        role,
                        parts,
                        name: None,
                    });
                }
                ok_nonempty(out)
            }
            Some(Fallible::Err(e)) => Some(Fallible::Err(e)),
            None => None,
        };

        let (tool_definitions, tool_choice) = match self.tool_config {
            Some(Fallible::Ok(tc)) => {
                let defs: Option<Fallible<Vec<GenAiToolDefinition>>> = match tc.tools {
                    Some(Fallible::Ok(tools)) => {
                        let defs: Vec<GenAiToolDefinition> =
                            tools.into_iter().map(convert_tool).collect();
                        ok_nonempty(defs)
                    }
                    Some(Fallible::Err(e)) => Some(Fallible::Err(e)),
                    None => None,
                };
                (defs, tc.tool_choice)
            }
            Some(Fallible::Err(e)) => (Some(Fallible::Err(e)), None),
            None => (None, None),
        };

        RequestParts::chat_completion(ChatCompletionRequestParts {
            // `modelId` is in the URL path, not the body — dispatch
            // layer fills in the URL-extracted model elsewhere.
            model: None,
            messages,
            system_instructions,
            tool_definitions,
            sampling,
            // Streaming is URL-driven (`:converse` vs `:converse-stream`),
            // not a body field.
            stream: None,
            // Bedrock Converse has no request-level seed.
            seed: None,
            stop_sequences,
            // No `n` / choice-count parameter — Bedrock always returns 1.
            choice_count: None,
            // No `response_format` field in the base schema.
            output_type: None,
            tool_choice,
            request_metadata: self.request_metadata,
            // Reasoning configuration is per-model and lives in
            // `additionalModelRequestFields`; nothing to surface here.
            reasoning: None,
            // Bedrock has no header-based conversation/session identifier.
            conversation_id: None,
        })
    }
}

impl IntoGenAi<ResponseParts> for BedrockConverseResponse {
    fn into_gen_ai(self, _scope: &ParseErrorScope) -> ResponseParts {
        let usage: TokenUsage = match opt_into_ok(self.usage) {
            Some(u) => TokenUsage {
                input: u.input_tokens,
                output: u.output_tokens,
                cache_creation: u.cache_write_input_tokens,
                cache_read: u.cache_read_input_tokens,
                // Bedrock's base usage has no separate reasoning slice;
                // any reasoning tokens are counted into outputTokens.
                reasoning: None,
            },
            None => TokenUsage::default(),
        };

        // `stop_reason_to_genai(None)` captures a MissingRequiredField
        // error and defaults to Stop; the `has_stop_reason` flag lets
        // us avoid surfacing that synthetic default on the span when
        // the upstream truly didn't send anything (vs. sent
        // stopReason but no output, which happens for guardrail /
        // content-filter responses).
        let stop_reason_owned = opt_into_ok(self.stop_reason);
        let has_stop_reason = stop_reason_owned.is_some();
        let finish_reason = stop_reason_to_genai(stop_reason_owned.as_deref());
        let finish_reasons_when_no_msg =
            has_stop_reason.then(|| Fallible::Ok(vec![finish_reason.clone()]));

        // Bedrock returns one message per response (no `n`). When the
        // response has no message body (guardrail block, error case)
        // we still surface `finish_reasons` so the span carries the
        // stop reason.
        #[expect(clippy::type_complexity)]
        let (messages, finish_reasons): (
            Option<Fallible<Vec<GenAiOutputMessage>>>,
            Option<Fallible<Vec<GenAiFinishReason>>>,
        ) = match self.output {
            Some(Fallible::Ok(out)) => match opt_into_ok(out.message) {
                Some(msg) => {
                    let role_str = opt_into_ok(msg.role).unwrap_or_else(|| "assistant".to_owned());
                    let role = role_to_genai(role_str.as_str());
                    let parts = match opt_into_ok(msg.content) {
                        Some(blocks) => blocks.into_iter().map(convert_content_block).collect(),
                        None => Vec::new(),
                    };
                    (
                        Some(Fallible::Ok(vec![GenAiOutputMessage {
                            role,
                            parts,
                            finish_reason: finish_reason.clone(),
                            name: None,
                        }])),
                        Some(Fallible::Ok(vec![finish_reason])),
                    )
                }
                None => (None, finish_reasons_when_no_msg),
            },
            Some(Fallible::Err(e)) => (Some(Fallible::Err(e)), finish_reasons_when_no_msg),
            None => (None, finish_reasons_when_no_msg),
        };

        ResponseParts::chat_completion(ChatCompletionResponseParts {
            messages,
            // Bedrock Converse has no response-level id or model in the
            // body — `modelId` is on the request URL, and AWS returns a
            // `x-amzn-RequestId` header that the gateway doesn't surface
            // through this parser.
            response_id: None,
            response_model: None,
            finish_reasons,
            usage,
        })
    }
}

// =============================================================================
// Function-pointer entry points
// =============================================================================

/// `_parts` is unused: Bedrock puts no routing-relevant signal in the
/// request head. Signature matches [`crate::parsers::RequestParser`].
pub fn parse_request(_parts: &http::request::Parts, value: &Value) -> Loose<RequestParts> {
    loose_extract_from_value::<BedrockConverseRequest, RequestParts>(value)
}

pub fn parse_response(bytes: &[u8]) -> Loose<ResponseParts> {
    loose_extract::<BedrockConverseResponse, ResponseParts>(bytes)
}

/// `ConverseStream` response parser. Decodes the binary
/// `application/vnd.amazon.eventstream` frames, runs the per-event
/// state machine, and materializes a synthetic
/// [`BedrockConverseResponse`] so the existing non-streaming
/// [`IntoGenAi<ResponseParts>`] handles the OTel mapping in one place.
pub fn parse_streaming_response(bytes: &[u8]) -> Loose<ResponseParts> {
    with_scope(|scope| {
        let (frames, decoder_err) = decode_all(bytes);
        // Fully-empty input (zero bytes, zero frames, no decode error)
        // is treated as "no response to map" — emitting a synthetic
        // missing-stopReason error here would mischaracterize the
        // upstream. Anything else (frames decoded OR decode error)
        // goes through the aggregator + the non-streaming IntoGenAi.
        if frames.is_empty() && decoder_err.is_none() {
            return ResponseParts::default();
        }
        let had_decoder_err = decoder_err.is_some();
        if let Some(e) = decoder_err {
            // Surface frame-decoding failures (CRC, truncation, ...)
            // on the span. The aggregator still runs over whatever
            // frames came through cleanly before the failure point.
            ParseErr::capture_with_context(
                ParseErrorKind::InvalidJson,
                format!("eventstream decode: {e:?}"),
            );
        }
        let mut aggregated = aggregate_stream(frames);
        // If the decoder failed mid-stream AND no `messageStop` frame
        // ever arrived, don't let the non-streaming `IntoGenAi`'s
        // missing-stopReason default mislabel this as a clean Stop —
        // it's an Error. Inject a synthetic `malformed_model_output`
        // so the existing `stop_reason_to_genai` mapping does the
        // right thing.
        if had_decoder_err && aggregated.stop_reason.is_none() {
            aggregated.stop_reason = Some(Fallible::Ok("malformed_model_output".to_owned()));
        }
        aggregated.into_gen_ai(scope)
    })
}

// =============================================================================
// Streaming aggregation
// =============================================================================
//
// State machine over a sequence of `:event-type`-tagged frames.
// Materializes into a synthetic `BedrockConverseResponse` so the
// non-streaming `IntoGenAi<ResponseParts>` impl can do the actual
// OTel mapping — keeps the mapping logic in one place.
//
// Per-content-block state lives in a `BTreeMap<u32, BlockAcc>` keyed
// by `contentBlockIndex`. Text deltas concatenate. ToolUse `input`
// arrives as JSON-string fragments across events and is concatenated
// + parsed once at `contentBlockStop` (or end of stream).
//
// `stopReason` and `usage` use last-non-empty-wins (matches what
// Anthropic / Gemini parsers do for their analogous fields).

#[derive(Debug, Default)]
struct BlockAcc {
    /// Set by `contentBlockStart` — names whether this block is a
    /// `toolUse` (carries the seed id+name) or a plain text/reasoning
    /// block (default).
    tool_use_id: Option<String>,
    tool_use_name: Option<String>,
    /// Accumulated text-delta content. Non-empty for text blocks.
    text: String,
    /// Accumulated reasoning-text-delta content.
    reasoning: String,
    /// Reasoning signature token (last-wins — AWS sends one per
    /// reasoning block; the spec is "include the text and its
    /// signature unmodified" on multi-turn round-trip, so we have to
    /// preserve it). Surfaced via `BedrockContentBlock.extra` because
    /// the typed `BedrockReasoningContent` slot doesn't model
    /// signatures yet.
    reasoning_signature: Option<String>,
    /// Reasoning `redactedContent` chunks in arrival order. Base64
    /// strings the model encrypted for safety; we accumulate the raw
    /// chunks and surface them via
    /// `BedrockContentBlock.extra.reasoning_redacted`.
    reasoning_redacted: Vec<String>,
    /// Accumulated `toolUse.input` JSON fragments — parsed at stop.
    tool_use_args: String,
    /// Raw `citation` delta payloads in arrival order. AWS streams
    /// citation information across multiple frames and there's no
    /// non-streaming `citation` slot on [`BedrockContentBlock`] yet, so
    /// we preserve the wire payloads and emit them in
    /// `extra.citation_deltas` at materialize time — the existing
    /// `NanogatewayUnknown` fallback in `convert_content_block`
    /// surfaces them on the span. Full citation stitching (location +
    /// content + title) is left for a follow-up; the goal here is to
    /// stop dropping the data on the floor.
    citation_deltas: Vec<Value>,
    /// Raw `image` delta payloads. Same rationale as `citation_deltas`
    /// — `ImageBlockDelta` carries base64 byte-chunks that need
    /// concatenation to be useful, but until that's wired up we keep
    /// the wire payloads visible on the span.
    image_deltas: Vec<Value>,
    /// Raw `toolResult` delta payloads. Same rationale.
    tool_result_deltas: Vec<Value>,
    /// Raw `contentBlockStart.start.image` payload — present when a
    /// `start` event opens an image-streaming block. AWS documents
    /// this as a live member of `ContentBlockStart`; previously we
    /// recorded it as `UnexpectedShape` and dropped the metadata.
    /// Passed through to `BedrockContentBlock.extra.image_start` at
    /// materialize time so the block-open metadata reaches the span.
    image_start: Option<Value>,
    /// Raw `contentBlockStart.start.toolResult` payload — present when
    /// a `start` event opens a tool-result block. The required
    /// `toolUseId` field lives in this payload; preserving the raw
    /// value keeps it reachable on the span via
    /// `BedrockContentBlock.extra.tool_result_start`.
    tool_result_start: Option<Value>,
}

/// JSON-decode an event payload as `T`, capturing an `InvalidJson`
/// parse error on failure so malformed / schema-shifted payloads
/// surface on the span instead of being silently dropped (which
/// would leak missing text or usage into a "successful-looking"
/// response).
fn parse_event<T: serde::de::DeserializeOwned>(
    frame: &EventStreamFrame,
    event_type: &str,
) -> Option<T> {
    match serde_json::from_slice::<T>(&frame.payload) {
        Ok(v) => Some(v),
        Err(e) => {
            ParseErr::capture_with_context(
                ParseErrorKind::InvalidJson,
                format!("bedrock {event_type} payload: {e}"),
            );
            None
        }
    }
}

fn aggregate_stream(frames: Vec<EventStreamFrame>) -> BedrockConverseResponse {
    let mut role: Option<String> = None;
    let mut stop_reason: Option<String> = None;
    let mut usage: Option<BedrockUsage> = None;
    let mut blocks: BTreeMap<u32, BlockAcc> = BTreeMap::new();

    for frame in frames {
        // Exception frames carry an error message. Surface as a parse
        // error; the aggregator continues so partial output still
        // lands on the span. Bedrock won't follow an exception with a
        // `messageStop`, so inject a synthetic `malformed_model_output`
        // stop reason — the existing `stop_reason_to_genai` mapping
        // routes that to `GenAiKnownFinishReason::Error` instead of
        // letting the missing-stop-reason default mislabel the response
        // as a clean Stop. A real `messageStop` arriving later still
        // wins (last-non-empty-wins, same as for any other field).
        if frame.message_type() == Some("exception") {
            let context = match serde_json::from_slice::<BedrockStreamException>(&frame.payload) {
                Ok(ex) => opt_into_ok(ex.message)
                    .unwrap_or_else(|| String::from("bedrock stream exception")),
                Err(_) => String::from("bedrock stream exception (unparseable payload)"),
            };
            ParseErr::capture_with_context(ParseErrorKind::Other, context);
            if stop_reason.is_none() {
                stop_reason = Some("malformed_model_output".to_owned());
            }
            continue;
        }

        let Some(event_type) = frame.event_type() else {
            // Frame with no `:event-type` header is malformed by AWS's
            // own spec. Record and skip.
            ParseErr::capture_with_kind(ParseErrorKind::UnexpectedShape);
            continue;
        };

        match event_type {
            "messageStart" => {
                if let Some(ev) = parse_event::<BedrockStreamMessageStart>(&frame, event_type)
                    && role.is_none()
                {
                    role = opt_into_ok(ev.role);
                }
            }
            "contentBlockStart" => {
                let Some(ev) = parse_event::<BedrockStreamContentBlockStart>(&frame, event_type)
                else {
                    continue;
                };
                let Some(idx) = opt_into_ok(ev.content_block_index) else {
                    continue;
                };
                let acc = blocks.entry(idx).or_default();
                if let Some(Fallible::Ok(start)) = ev.start {
                    if let Some(Fallible::Ok(tool)) = start.tool_use {
                        if let Some(Fallible::Ok(id)) = tool.tool_use_id {
                            acc.tool_use_id = Some(id);
                        }
                        if let Some(Fallible::Ok(name)) = tool.name {
                            acc.tool_use_name = Some(name);
                        }
                    }
                    // `image` / `toolResult` are documented members of
                    // `ContentBlockStart`. `toolResult.toolUseId` is
                    // required by the spec, so dropping the payload
                    // (the previous behavior) would silently lose the
                    // tool linkage. Pass the raw values through to the
                    // block accumulator; they materialize into
                    // `BedrockContentBlock.extra` and ride to the span
                    // via the `NanogatewayUnknown` fallback.
                    if let Some(Fallible::Ok(i)) = start.image {
                        acc.image_start = Some(i);
                    }
                    if let Some(Fallible::Ok(tr)) = start.tool_result {
                        acc.tool_result_start = Some(tr);
                    }
                    // Anything beyond today's three documented variants
                    // is genuinely unexpected — surface it so AWS
                    // additions don't silently seed an empty text
                    // block.
                    if !start.extra.is_empty() {
                        ParseErr::capture_with_context(
                            ParseErrorKind::UnexpectedShape,
                            format!(
                                "unknown contentBlockStart variant(s): {:?}",
                                start.extra.keys().collect::<Vec<_>>()
                            ),
                        );
                    }
                }
            }
            "contentBlockDelta" => {
                let Some(ev) = parse_event::<BedrockStreamContentBlockDelta>(&frame, event_type)
                else {
                    continue;
                };
                let Some(idx) = opt_into_ok(ev.content_block_index) else {
                    continue;
                };
                let Some(delta) = opt_into_ok(ev.delta) else {
                    continue;
                };
                let acc = blocks.entry(idx).or_default();
                let mut matched_known = false;
                if let Some(Fallible::Ok(t)) = delta.text {
                    acc.text.push_str(&t);
                    matched_known = true;
                }
                if let Some(Fallible::Ok(tool)) = delta.tool_use
                    && let Some(Fallible::Ok(input_frag)) = tool.input
                {
                    acc.tool_use_args.push_str(&input_frag);
                    matched_known = true;
                }
                if let Some(Fallible::Ok(rc)) = delta.reasoning_content {
                    if let Some(Fallible::Ok(t)) = rc.text {
                        acc.reasoning.push_str(&t);
                        matched_known = true;
                    }
                    if let Some(Fallible::Ok(sig)) = rc.signature {
                        acc.reasoning_signature = Some(sig);
                        matched_known = true;
                    }
                    if let Some(Fallible::Ok(red)) = rc.redacted_content {
                        acc.reasoning_redacted.push(red);
                        matched_known = true;
                    }
                }
                // `citation` / `image` / `toolResult` are documented
                // members of `ContentBlockDelta`. Full per-delta
                // accumulation (concatenating image byte chunks,
                // merging tool-result content arrays, stitching
                // citation chunks) is a follow-up; for now we preserve
                // the raw wire payloads on the block accumulator so
                // they land on the span via `NanogatewayUnknown`
                // instead of collapsing to empty text.
                if let Some(Fallible::Ok(c)) = delta.citation {
                    acc.citation_deltas.push(c);
                    matched_known = true;
                }
                if let Some(Fallible::Ok(i)) = delta.image {
                    acc.image_deltas.push(i);
                    matched_known = true;
                }
                if let Some(Fallible::Ok(tr)) = delta.tool_result {
                    acc.tool_result_deltas.push(tr);
                    matched_known = true;
                }
                // No known delta variant matched AND the union
                // carried an unrecognized key — surface so future AWS
                // additions (a 7th member beyond today's six) don't
                // silently collapse to empty content.
                if !matched_known && !delta.extra.is_empty() {
                    ParseErr::capture_with_context(
                        ParseErrorKind::UnexpectedShape,
                        format!(
                            "unknown contentBlockDelta variant(s): {:?}",
                            delta.extra.keys().collect::<Vec<_>>()
                        ),
                    );
                }
            }
            "contentBlockStop" => {
                // No state change — the existing per-index accumulator
                // already holds everything we need. Stop just signals
                // "no more deltas for this block". We still run the
                // payload through `parse_event` so a malformed JSON body
                // surfaces as `InvalidJson` instead of being silently
                // swallowed — every other event-type arm does the same,
                // and skipping it would create a coverage gap where
                // schema-shifted stop frames pass undetected.
                let _ = parse_event::<BedrockStreamContentBlockStop>(&frame, event_type);
            }
            "messageStop" => {
                if let Some(ev) = parse_event::<BedrockStreamMessageStop>(&frame, event_type)
                    && let Some(s) = opt_into_ok(ev.stop_reason)
                {
                    stop_reason = Some(s);
                }
            }
            "metadata" => {
                if let Some(ev) = parse_event::<BedrockStreamMetadata>(&frame, event_type)
                    && let Some(u) = opt_into_ok(ev.usage)
                {
                    usage = Some(u);
                }
            }
            // Unknown event types — surface so future AWS additions
            // don't pass silently. The aggregator continues.
            other => {
                ParseErr::capture_with_context(
                    ParseErrorKind::UnexpectedShape,
                    format!("unknown event type: {other}"),
                );
            }
        }
    }

    // Materialize the accumulated state into the shape the existing
    // non-streaming `IntoGenAi<ResponseParts>` consumes.
    let content_blocks: Vec<BedrockContentBlock> =
        blocks.into_values().map(materialize_block_acc).collect();

    // Suppress an empty message envelope when nothing came through —
    // the non-streaming IntoGenAi will yield `messages: None` and
    // `finish_reasons` will fall back to the `has_stop_reason` path,
    // which correctly produces an empty span for a fully-failed stream.
    let output = if content_blocks.is_empty() && role.is_none() && stop_reason.is_none() {
        None
    } else {
        Some(Fallible::Ok(BedrockConverseOutput {
            message: Some(Fallible::Ok(BedrockMessage {
                role: wrap_ok(role),
                content: Some(Fallible::Ok(content_blocks)),
            })),
        }))
    };

    BedrockConverseResponse {
        output,
        stop_reason: wrap_ok(stop_reason),
        usage: usage.map(Fallible::Ok),
    }
}

/// Turn an accumulated `BlockAcc` back into a `BedrockContentBlock`
/// — text becomes `{text: ...}`, tool-use becomes `{toolUse: {...}}`
/// with the args JSON parsed once, reasoning becomes
/// `{reasoningContent: {reasoningText: {text: ...}}}`.
fn materialize_block_acc(acc: BlockAcc) -> BedrockContentBlock {
    if acc.tool_use_id.is_some() || acc.tool_use_name.is_some() || !acc.tool_use_args.is_empty() {
        // Tool-use block. Parse the accumulated args fragments once.
        // Empty args is `{}` (Bedrock convention — many tool calls
        // have no parameters).
        let input = if acc.tool_use_args.is_empty() {
            Value::Object(Map::new())
        } else {
            serde_json::from_str(&acc.tool_use_args).unwrap_or_else(|_| {
                // Truncated / corrupt stream left args un-parseable.
                // Surface so it doesn't masquerade as a clean response.
                ParseErr::capture_with_context(
                    ParseErrorKind::ToolCallArgumentsNotJson,
                    acc.tool_use_args.clone(),
                );
                Value::String(acc.tool_use_args)
            })
        };
        return BedrockContentBlock {
            tool_use: Some(Fallible::Ok(BedrockToolUse {
                tool_use_id: wrap_ok(acc.tool_use_id),
                name: wrap_ok(acc.tool_use_name),
                input: Some(Fallible::Ok(input)),
            })),
            ..Default::default()
        };
    }
    // Reasoning block. If only `text` is present, use the typed
    // `BedrockReasoningContent` slot — that lets `reasoning_to_genai`
    // render it as a proper `GenAiPart::Reasoning`. If the block also
    // carried `signature` or `redactedContent` deltas, route through
    // `extra` instead: the typed reasoning slot doesn't model those
    // fields, so the typed path would drop them. The spec is "include
    // the text and its signature unmodified" on multi-turn
    // round-trip, so losing the signature would silently break
    // follow-up calls.
    let has_reasoning_extras =
        acc.reasoning_signature.is_some() || !acc.reasoning_redacted.is_empty();
    if !acc.reasoning.is_empty() && !has_reasoning_extras {
        return BedrockContentBlock {
            reasoning_content: Some(Fallible::Ok(BedrockReasoningContent {
                reasoning_text: Some(Fallible::Ok(BedrockReasoningText {
                    text: Some(Fallible::Ok(acc.reasoning)),
                })),
            })),
            ..Default::default()
        };
    }
    if has_reasoning_extras {
        let mut extra = Map::new();
        if !acc.reasoning.is_empty() {
            extra.insert("reasoning_text".to_owned(), Value::String(acc.reasoning));
        }
        if let Some(sig) = acc.reasoning_signature {
            extra.insert("reasoning_signature".to_owned(), Value::String(sig));
        }
        if !acc.reasoning_redacted.is_empty() {
            extra.insert(
                "reasoning_redacted".to_owned(),
                Value::Array(
                    acc.reasoning_redacted
                        .into_iter()
                        .map(Value::String)
                        .collect(),
                ),
            );
        }
        return BedrockContentBlock {
            extra,
            ..Default::default()
        };
    }
    // Citation / image / tool-result deltas, plus the `image` /
    // `toolResult` block-start metadata — preserve the raw wire
    // payloads in the block's `extra` map so `convert_content_block`'s
    // `NanogatewayUnknown` fallback lands them on the span. Without
    // this, those events would silently collapse to empty text. Only
    // emit the keys that actually have data so a plain text block
    // doesn't pick up empty arrays.
    if !acc.citation_deltas.is_empty()
        || !acc.image_deltas.is_empty()
        || !acc.tool_result_deltas.is_empty()
        || acc.image_start.is_some()
        || acc.tool_result_start.is_some()
    {
        let mut extra = Map::new();
        if let Some(i) = acc.image_start {
            extra.insert("image_start".to_owned(), i);
        }
        if let Some(tr) = acc.tool_result_start {
            extra.insert("tool_result_start".to_owned(), tr);
        }
        if !acc.citation_deltas.is_empty() {
            extra.insert(
                "citation_deltas".to_owned(),
                Value::Array(acc.citation_deltas),
            );
        }
        if !acc.image_deltas.is_empty() {
            extra.insert("image_deltas".to_owned(), Value::Array(acc.image_deltas));
        }
        if !acc.tool_result_deltas.is_empty() {
            extra.insert(
                "tool_result_deltas".to_owned(),
                Value::Array(acc.tool_result_deltas),
            );
        }
        // If we also collected text deltas alongside (a content block
        // can in principle carry mixed deltas), preserve them too.
        if !acc.text.is_empty() {
            extra.insert("text".to_owned(), Value::String(acc.text));
        }
        return BedrockContentBlock {
            extra,
            ..Default::default()
        };
    }
    // Default to a text block, even if `text` is empty (a fully empty
    // assistant message is rare but legal — guardrail responses).
    BedrockContentBlock {
        text: Some(Fallible::Ok(acc.text)),
        ..Default::default()
    }
}

// =============================================================================
// Helpers — content / tool / role / finish_reason mapping
// =============================================================================

fn convert_tool(tool: BedrockTool) -> GenAiToolDefinition {
    // Tools other than `toolSpec` (e.g. provider/server tools) round-trip
    // as `Generic` so the wire shape isn't lost.
    let spec = match opt_into_ok(tool.tool_spec) {
        Some(spec) => spec,
        None => {
            return GenAiToolDefinition::Generic {
                r#type: "tool".to_owned(),
                name: String::new(),
                extra: tool.extra,
            };
        }
    };
    let BedrockToolSpec {
        name,
        description,
        input_schema,
    } = spec;
    let name = opt_into_ok(name).unwrap_or_default();
    let description = opt_into_ok(description);
    // `inputSchema` is `{json}` or `{content}` — both carry the JSON
    // Schema payload. Prefer `json`; fall back to `content`.
    let parameters = match opt_into_ok(input_schema) {
        Some(BedrockInputSchema { json, content }) => {
            opt_into_ok(json).or_else(|| opt_into_ok(content))
        }
        None => None,
    };
    GenAiToolDefinition::Function {
        name,
        description,
        parameters,
    }
}

fn convert_system_block(block: BedrockSystemContentBlock) -> GenAiPart {
    if let Some(Fallible::Ok(text)) = block.text {
        return GenAiPart::Text { content: text };
    }
    // `guardContent` / `cachePoint` are recognized Bedrock variants
    // with no GenAi slot — fold them into NanogatewayUnknown so the
    // wire shape round-trips. A block with none of the known keys
    // (truly unknown shape) additionally captures a parse error.
    let mut extra = block.extra;
    let mut matched_known = false;
    if let Some(Fallible::Ok(g)) = block.guard_content {
        extra.insert("guardContent".to_owned(), g);
        matched_known = true;
    }
    if let Some(Fallible::Ok(c)) = block.cache_point {
        extra.insert("cachePoint".to_owned(), c);
        matched_known = true;
    }
    if !matched_known {
        ParseErr::capture_with_kind(ParseErrorKind::UnexpectedShape);
    }
    GenAiPart::NanogatewayUnknown {
        content: Value::Object(extra),
    }
}

/// Dispatch a Bedrock content block to its `GenAiPart` analogue.
/// Order matters: the first non-`None` typed field wins, so a malformed
/// block carrying multiple keys still gets mapped to *some* part rather
/// than dropped.
fn convert_content_block(block: BedrockContentBlock) -> GenAiPart {
    let BedrockContentBlock {
        text,
        image,
        document,
        video,
        tool_use,
        tool_result,
        reasoning_content,
        guard_content,
        cache_point,
        extra,
    } = block;

    if let Some(Fallible::Ok(t)) = text {
        return GenAiPart::Text { content: t };
    }
    if let Some(Fallible::Ok(img)) = image {
        return image_to_genai(img);
    }
    if let Some(Fallible::Ok(doc)) = document {
        return document_to_genai(doc);
    }
    if let Some(Fallible::Ok(call)) = tool_use {
        return tool_use_to_genai(call);
    }
    if let Some(Fallible::Ok(result)) = tool_result {
        return tool_result_to_genai(result);
    }
    if let Some(Fallible::Ok(r)) = reasoning_content {
        return reasoning_to_genai(r);
    }

    // None of the primary variants matched. `video` / `guardContent` /
    // `cachePoint` are recognized Bedrock variants with no GenAi slot
    // — fold them into NanogatewayUnknown so the wire shape round-trips.
    // The streaming aggregator likewise parks `citation` / `image` /
    // `toolResult` deltas in `extra` under the `*_deltas` keys (see
    // [`materialize_block_acc`]) — those are recognized, not unknown.
    // A block with none of these recognized keys (truly unknown shape)
    // additionally captures a parse error.
    let mut payload = extra;
    let mut matched_known = false;
    if let Some(Fallible::Ok(v)) = video {
        payload.insert("video".to_owned(), v);
        matched_known = true;
    }
    if let Some(Fallible::Ok(g)) = guard_content {
        payload.insert("guardContent".to_owned(), g);
        matched_known = true;
    }
    if let Some(Fallible::Ok(c)) = cache_point {
        payload.insert("cachePoint".to_owned(), c);
        matched_known = true;
    }
    if payload.contains_key("citation_deltas")
        || payload.contains_key("image_deltas")
        || payload.contains_key("tool_result_deltas")
        || payload.contains_key("image_start")
        || payload.contains_key("tool_result_start")
        || payload.contains_key("reasoning_signature")
        || payload.contains_key("reasoning_redacted")
    {
        matched_known = true;
    }
    if !matched_known {
        ParseErr::capture_with_kind(ParseErrorKind::UnexpectedShape);
    }
    GenAiPart::NanogatewayUnknown {
        content: Value::Object(payload),
    }
}

fn image_to_genai(img: BedrockImageBlock) -> GenAiPart {
    // Synthesize an OTel-style `mime_type` from Bedrock's enum-like
    // `format` (e.g. `"png"` → `"image/png"`). When format is missing we
    // leave mime as None and rely on the modality to communicate
    // "image".
    let mime_type = opt_into_ok(img.format).map(|f| format!("image/{f}"));
    blob_or_uri_from_source(img.source, GenAiKnownModality::Image, mime_type)
}

fn document_to_genai(doc: BedrockDocumentBlock) -> GenAiPart {
    // Bedrock document mime is well-defined by the `format` enum
    // (`pdf`, `csv`, `doc`, `docx`, `xls`, `xlsx`, `html`, `txt`, `md`).
    // Map to standard MIME types when we recognize the format; fall
    // back to `application/{format}` for unknown values.
    let format = opt_into_ok(doc.format);
    let mime_type = format.as_deref().map(|f| match f {
        "pdf" => "application/pdf".to_owned(),
        "csv" => "text/csv".to_owned(),
        "doc" => "application/msword".to_owned(),
        "docx" => {
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document".to_owned()
        }
        "xls" => "application/vnd.ms-excel".to_owned(),
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet".to_owned(),
        "html" => "text/html".to_owned(),
        "txt" => "text/plain".to_owned(),
        "md" => "text/markdown".to_owned(),
        other => format!("application/{other}"),
    });
    // OTel GenAI's known modalities are Image / Video / Audio — no
    // "document" or "text" enumerated. Use Custom("text") for textual
    // formats (matches the convention `modality_for_mime` uses for
    // `text/*` mime types) and Custom("document") otherwise.
    let modality = match format.as_deref() {
        Some("csv") | Some("html") | Some("txt") | Some("md") => {
            GenAiModality::Custom("text".to_owned())
        }
        _ => GenAiModality::Custom("document".to_owned()),
    };
    blob_or_uri_from_source_with_modality(doc.source, modality, mime_type)
}

fn blob_or_uri_from_source(
    source: Option<Fallible<BedrockBlobSource>>,
    modality: GenAiKnownModality,
    mime_type: Option<String>,
) -> GenAiPart {
    blob_or_uri_from_source_with_modality(source, GenAiModality::Known(modality), mime_type)
}

fn blob_or_uri_from_source_with_modality(
    source: Option<Fallible<BedrockBlobSource>>,
    modality: GenAiModality,
    mime_type: Option<String>,
) -> GenAiPart {
    let Some(Fallible::Ok(src)) = source else {
        // No usable source — surface an empty Blob so the modality
        // signal still lands.
        return GenAiPart::Blob {
            modality,
            mime_type,
            content: String::new(),
        };
    };
    if let Some(Fallible::Ok(bytes)) = src.bytes {
        return GenAiPart::Blob {
            modality,
            mime_type,
            content: bytes,
        };
    }
    if let Some(Fallible::Ok(loc)) = src.s3_location
        && let Some(Fallible::Ok(uri)) = loc.uri
    {
        return GenAiPart::Uri {
            modality,
            mime_type,
            uri,
        };
    }
    GenAiPart::Blob {
        modality,
        mime_type,
        content: String::new(),
    }
}

fn tool_use_to_genai(call: BedrockToolUse) -> GenAiPart {
    let id = opt_into_ok(call.tool_use_id);
    let name = opt_into_ok(call.name).unwrap_or_default();
    let arguments = opt_into_ok(call.input).unwrap_or(Value::Null);
    GenAiPart::ToolCall {
        id,
        name,
        arguments,
    }
}

fn tool_result_to_genai(result: BedrockToolResult) -> GenAiPart {
    let id = opt_into_ok(result.tool_use_id);
    // `content` on a Bedrock toolResult is itself an array of content
    // blocks (`[{text}, {json}, {image}, ...]`). Preserve it verbatim
    // — the OTel spec accepts arbitrary JSON for tool responses.
    let response = opt_into_ok(result.content).unwrap_or(Value::Null);
    GenAiPart::ToolCallResponse { id, response }
}

fn reasoning_to_genai(r: BedrockReasoningContent) -> GenAiPart {
    if let Some(Fallible::Ok(txt)) = r.reasoning_text
        && let Some(Fallible::Ok(content)) = txt.text
    {
        return GenAiPart::Reasoning { content };
    }
    // Redacted reasoning — no text to surface; emit a Reasoning part
    // with an empty content so the part still appears in `messages`.
    GenAiPart::Reasoning {
        content: String::new(),
    }
}

/// Map Bedrock's `stopReason` enum to a `GenAiFinishReason`. Unknown
/// values are surfaced as `Custom` and captured as an error so
/// `nanogateway.otel.response_parse_errors` records them. A missing
/// `stopReason` is also captured — the Converse spec requires it on
/// success responses, so absence indicates a broken upstream signal.
fn stop_reason_to_genai(reason: Option<&str>) -> GenAiFinishReason {
    match reason {
        Some("end_turn") | Some("stop_sequence") => GenAiKnownFinishReason::Stop.into(),
        Some("max_tokens") | Some("model_context_window_exceeded") => {
            GenAiKnownFinishReason::Length.into()
        }
        Some("tool_use") => GenAiKnownFinishReason::ToolCall.into(),
        Some("content_filtered") | Some("guardrail_intervened") => {
            GenAiKnownFinishReason::ContentFilter.into()
        }
        // `malformed_model_output` / `malformed_tool_use` are clear
        // error signals; surface as Error.
        Some("malformed_model_output") | Some("malformed_tool_use") => {
            GenAiKnownFinishReason::Error.into()
        }
        // Missing stopReason — Converse contract is to always set it.
        // Capture a MissingRequiredField error so broken upstreams
        // surface; default the value to Stop so the span still renders.
        None => {
            ParseErr::capture_with_kind(ParseErrorKind::MissingRequiredField);
            GenAiKnownFinishReason::Stop.into()
        }
        Some(other) => {
            ParseErr::capture_with_context(ParseErrorKind::UnknownFinishReason, other.to_owned());
            GenAiFinishReason::Custom(other.to_owned())
        }
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parsers::shared::test_helpers::{loose_chat, loose_chat_response, opt_ok};
    use nanogateway_genai_types::GenAiKnownRole;

    /// Test helper: parse bytes into a `Value` and dispatch to
    /// [`super::parse_request`] with an empty `http::request::Parts`.
    fn parse_request(bytes: &[u8]) -> Loose<RequestParts> {
        let v: Value = serde_json::from_slice(bytes).expect("test json");
        let parts = http::Request::new(()).into_parts().0;
        super::parse_request(&parts, &v)
    }

    // ---------- Request mapping ----------

    #[test]
    fn request_minimal_text_message() {
        let bytes = br#"{
            "messages":[{"role":"user","content":[{"text":"hi"}]}]
        }"#;
        let loose = loose_chat(parse_request(bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let msgs = opt_ok(&loose.value.messages);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].role, GenAiKnownRole::User.into());
        assert_eq!(msgs[0].parts.len(), 1);
        assert!(matches!(&msgs[0].parts[0], GenAiPart::Text { content } if content == "hi"));
    }

    #[test]
    fn request_inference_config_flattens_to_sampling() {
        let bytes = br#"{
            "messages":[{"role":"user","content":[{"text":"hi"}]}],
            "inferenceConfig":{"maxTokens":256,"temperature":0.5,"topP":0.9,"stopSequences":["END"]}
        }"#;
        let loose = loose_chat(parse_request(bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        assert_eq!(*opt_ok(&loose.value.sampling.max_tokens), 256);
        assert!((opt_ok(&loose.value.sampling.temperature) - 0.5).abs() < f64::EPSILON);
        assert!((opt_ok(&loose.value.sampling.top_p) - 0.9).abs() < f64::EPSILON);
        let stops = opt_ok(&loose.value.stop_sequences);
        assert_eq!(stops, &vec!["END".to_owned()]);
    }

    #[test]
    fn request_system_blocks_become_text_parts() {
        let bytes = br#"{
            "messages":[{"role":"user","content":[{"text":"hi"}]}],
            "system":[{"text":"you are concise"},{"text":"in french"}]
        }"#;
        let loose = loose_chat(parse_request(bytes));
        let sys = opt_ok(&loose.value.system_instructions);
        assert_eq!(sys.len(), 2);
        assert!(matches!(&sys[0], GenAiPart::Text { content } if content == "you are concise"));
        assert!(matches!(&sys[1], GenAiPart::Text { content } if content == "in french"));
    }

    #[test]
    fn request_image_content_block_maps_to_blob() {
        let bytes = br#"{
            "messages":[{"role":"user","content":[
                {"text":"what's this?"},
                {"image":{"format":"png","source":{"bytes":"AAAA"}}}
            ]}]
        }"#;
        let loose = loose_chat(parse_request(bytes));
        let msgs = opt_ok(&loose.value.messages);
        match &msgs[0].parts[1] {
            GenAiPart::Blob {
                modality,
                mime_type,
                content,
            } => {
                assert!(matches!(
                    modality,
                    GenAiModality::Known(GenAiKnownModality::Image)
                ));
                assert_eq!(mime_type.as_deref(), Some("image/png"));
                assert_eq!(content, "AAAA");
            }
            other => panic!("expected Blob, got {other:?}"),
        }
    }

    #[test]
    fn request_image_s3_location_maps_to_uri() {
        let bytes = br#"{
            "messages":[{"role":"user","content":[
                {"image":{"format":"png","source":{"s3Location":{"uri":"s3://bucket/img.png"}}}}
            ]}]
        }"#;
        let loose = loose_chat(parse_request(bytes));
        let msgs = opt_ok(&loose.value.messages);
        match &msgs[0].parts[0] {
            GenAiPart::Uri { uri, mime_type, .. } => {
                assert_eq!(uri, "s3://bucket/img.png");
                assert_eq!(mime_type.as_deref(), Some("image/png"));
            }
            other => panic!("expected Uri, got {other:?}"),
        }
    }

    #[test]
    fn request_tool_use_block_maps_to_tool_call() {
        let bytes = br#"{
            "messages":[{"role":"assistant","content":[
                {"toolUse":{"toolUseId":"tu_1","name":"get_weather","input":{"city":"Tokyo"}}}
            ]}]
        }"#;
        let loose = loose_chat(parse_request(bytes));
        let msgs = opt_ok(&loose.value.messages);
        match &msgs[0].parts[0] {
            GenAiPart::ToolCall {
                id,
                name,
                arguments,
            } => {
                assert_eq!(id.as_deref(), Some("tu_1"));
                assert_eq!(name, "get_weather");
                assert_eq!(arguments.get("city").and_then(Value::as_str), Some("Tokyo"));
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }
    }

    #[test]
    fn request_tool_result_block_maps_to_tool_response() {
        let bytes = br#"{
            "messages":[{"role":"user","content":[
                {"toolResult":{"toolUseId":"tu_1","content":[{"text":"sunny, 22C"}],"status":"success"}}
            ]}]
        }"#;
        let loose = loose_chat(parse_request(bytes));
        let msgs = opt_ok(&loose.value.messages);
        match &msgs[0].parts[0] {
            GenAiPart::ToolCallResponse { id, response } => {
                assert_eq!(id.as_deref(), Some("tu_1"));
                // `content` is preserved verbatim — an array of blocks.
                assert!(response.is_array());
            }
            other => panic!("expected ToolCallResponse, got {other:?}"),
        }
    }

    #[test]
    fn request_reasoning_content_maps_to_reasoning_part() {
        let bytes = br#"{
            "messages":[{"role":"assistant","content":[
                {"reasoningContent":{"reasoningText":{"text":"step 1: think","signature":"sig"}}}
            ]}]
        }"#;
        let loose = loose_chat(parse_request(bytes));
        let msgs = opt_ok(&loose.value.messages);
        assert!(matches!(
            &msgs[0].parts[0],
            GenAiPart::Reasoning { content } if content == "step 1: think"
        ));
    }

    #[test]
    fn request_tool_config_flattens_to_tool_definitions() {
        let bytes = br#"{
            "messages":[{"role":"user","content":[{"text":"hi"}]}],
            "toolConfig":{
                "tools":[
                    {"toolSpec":{
                        "name":"get_weather",
                        "description":"get current weather",
                        "inputSchema":{"json":{"type":"object","properties":{"city":{"type":"string"}}}}
                    }}
                ],
                "toolChoice":{"auto":{}}
            }
        }"#;
        let loose = loose_chat(parse_request(bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let tools = opt_ok(&loose.value.tool_definitions);
        assert_eq!(tools.len(), 1);
        match &tools[0] {
            GenAiToolDefinition::Function {
                name,
                description,
                parameters,
            } => {
                assert_eq!(name, "get_weather");
                assert_eq!(description.as_deref(), Some("get current weather"));
                assert!(parameters.as_ref().expect("schema").is_object());
            }
            other @ GenAiToolDefinition::Generic { .. } => {
                panic!("expected Function tool, got {other:?}")
            }
        }
        // tool_choice round-trips as Value (`{auto:{}}`).
        assert!(opt_ok(&loose.value.tool_choice).get("auto").is_some());
    }

    #[test]
    fn request_metadata_round_trips() {
        let bytes = br#"{
            "messages":[{"role":"user","content":[{"text":"hi"}]}],
            "requestMetadata":{"env":"prod","tenant":"acme"}
        }"#;
        let loose = loose_chat(parse_request(bytes));
        let md = opt_ok(&loose.value.request_metadata);
        assert_eq!(md.get("env").and_then(Value::as_str), Some("prod"));
        assert_eq!(md.get("tenant").and_then(Value::as_str), Some("acme"));
    }

    #[test]
    fn request_unknown_content_block_records_error() {
        let bytes = br#"{
            "messages":[{"role":"user","content":[{"weirdFutureBlock":{"x":1}}]}]
        }"#;
        let loose = loose_chat(parse_request(bytes));
        let msgs = opt_ok(&loose.value.messages);
        assert!(matches!(
            &msgs[0].parts[0],
            GenAiPart::NanogatewayUnknown { .. }
        ));
        assert!(
            loose
                .errors
                .iter()
                .any(|e| matches!(e.kind, ParseErrorKind::UnexpectedShape))
        );
    }

    // ---------- Response mapping ----------

    #[test]
    fn response_minimal_text() {
        let bytes = br#"{
            "output":{"message":{"role":"assistant","content":[{"text":"Tokyo"}]}},
            "stopReason":"end_turn",
            "usage":{"inputTokens":10,"outputTokens":1,"totalTokens":11}
        }"#;
        let loose = loose_chat_response(parse_response(bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let msgs = opt_ok(&loose.value.messages);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].role, GenAiKnownRole::Assistant.into());
        assert!(matches!(&msgs[0].parts[0], GenAiPart::Text { content } if content == "Tokyo"));
        let finish_reasons = opt_ok(&loose.value.finish_reasons);
        assert_eq!(finish_reasons, &vec![GenAiKnownFinishReason::Stop.into()]);
        assert_eq!(*opt_ok(&loose.value.usage.input), 10);
        assert_eq!(*opt_ok(&loose.value.usage.output), 1);
    }

    #[test]
    fn response_stop_reason_max_tokens_maps_to_length() {
        let bytes = br#"{
            "output":{"message":{"role":"assistant","content":[{"text":"trunc"}]}},
            "stopReason":"max_tokens",
            "usage":{"inputTokens":5,"outputTokens":3,"totalTokens":8}
        }"#;
        let loose = loose_chat_response(parse_response(bytes));
        let fr = opt_ok(&loose.value.finish_reasons);
        assert_eq!(fr, &vec![GenAiKnownFinishReason::Length.into()]);
    }

    #[test]
    fn response_stop_reason_tool_use_maps_to_tool_call() {
        let bytes = br#"{
            "output":{"message":{"role":"assistant","content":[
                {"toolUse":{"toolUseId":"tu","name":"get_weather","input":{"city":"NYC"}}}
            ]}},
            "stopReason":"tool_use",
            "usage":{"inputTokens":5,"outputTokens":3,"totalTokens":8}
        }"#;
        let loose = loose_chat_response(parse_response(bytes));
        let fr = opt_ok(&loose.value.finish_reasons);
        assert_eq!(fr, &vec![GenAiKnownFinishReason::ToolCall.into()]);
        let msgs = opt_ok(&loose.value.messages);
        assert!(matches!(&msgs[0].parts[0], GenAiPart::ToolCall { .. }));
    }

    #[test]
    fn response_stop_reason_guardrail_maps_to_content_filter() {
        let bytes = br#"{
            "output":{"message":{"role":"assistant","content":[]}},
            "stopReason":"guardrail_intervened",
            "usage":{"inputTokens":5,"outputTokens":0,"totalTokens":5}
        }"#;
        let loose = loose_chat_response(parse_response(bytes));
        let fr = opt_ok(&loose.value.finish_reasons);
        assert_eq!(fr, &vec![GenAiKnownFinishReason::ContentFilter.into()]);
    }

    #[test]
    fn response_unknown_stop_reason_surfaces_as_custom() {
        let bytes = br#"{
            "output":{"message":{"role":"assistant","content":[{"text":"x"}]}},
            "stopReason":"some_future_reason",
            "usage":{"inputTokens":1,"outputTokens":1,"totalTokens":2}
        }"#;
        let loose = loose_chat_response(parse_response(bytes));
        let fr = opt_ok(&loose.value.finish_reasons);
        assert_eq!(
            fr,
            &vec![GenAiFinishReason::Custom("some_future_reason".to_owned())]
        );
        // Unknown values capture a parse error so they surface in
        // `nanogateway.otel.response_parse_errors`.
        assert!(
            loose
                .errors
                .iter()
                .any(|e| matches!(e.kind, ParseErrorKind::UnknownFinishReason))
        );
    }

    #[test]
    fn response_usage_with_cache_tokens() {
        let bytes = br#"{
            "output":{"message":{"role":"assistant","content":[{"text":"ok"}]}},
            "stopReason":"end_turn",
            "usage":{"inputTokens":100,"outputTokens":5,"totalTokens":105,"cacheReadInputTokens":40,"cacheWriteInputTokens":20}
        }"#;
        let loose = loose_chat_response(parse_response(bytes));
        assert_eq!(*opt_ok(&loose.value.usage.cache_read), 40);
        assert_eq!(*opt_ok(&loose.value.usage.cache_creation), 20);
    }

    // ---------- Defensive response paths ----------

    #[test]
    fn response_with_no_output_field_yields_no_messages() {
        // Pure usage / stopReason response (no output) — Bedrock can
        // emit this for guardrail-blocked / errored calls. We should
        // still surface usage and the stop reason without inventing
        // a fake message.
        let bytes = br#"{
            "stopReason":"guardrail_intervened",
            "usage":{"inputTokens":5,"outputTokens":0,"totalTokens":5}
        }"#;
        let loose = loose_chat_response(parse_response(bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        assert!(loose.value.messages.is_none());
        let fr = opt_ok(&loose.value.finish_reasons);
        assert_eq!(fr, &vec![GenAiKnownFinishReason::ContentFilter.into()]);
        assert_eq!(*opt_ok(&loose.value.usage.input), 5);
    }

    #[test]
    fn response_with_output_but_no_message_yields_no_messages() {
        // Malformed-but-parseable response: output object present but
        // empty. We shouldn't synthesize an empty assistant message.
        let bytes = br#"{
            "output":{},
            "stopReason":"end_turn",
            "usage":{"inputTokens":1,"outputTokens":0,"totalTokens":1}
        }"#;
        let loose = loose_chat_response(parse_response(bytes));
        assert!(loose.value.messages.is_none());
    }

    #[test]
    fn response_with_missing_stop_reason_captures_error() {
        // Converse contract is to always set stopReason. Absence is a
        // broken upstream signal that should surface in
        // `response_parse_errors`.
        let bytes = br#"{
            "output":{"message":{"role":"assistant","content":[{"text":"hi"}]}},
            "usage":{"inputTokens":1,"outputTokens":1,"totalTokens":2}
        }"#;
        let loose = loose_chat_response(parse_response(bytes));
        // The value defaults to Stop so the span still renders…
        let fr = opt_ok(&loose.value.finish_reasons);
        assert_eq!(fr, &vec![GenAiKnownFinishReason::Stop.into()]);
        // …but the missing field is logged as a parse error.
        assert!(
            loose
                .errors
                .iter()
                .any(|e| matches!(e.kind, ParseErrorKind::MissingRequiredField)),
            "expected MissingRequiredField error, got: {:?}",
            loose.errors,
        );
    }

    #[test]
    fn response_malformed_model_output_maps_to_error_finish_reason() {
        let bytes = br#"{
            "output":{"message":{"role":"assistant","content":[{"text":""}]}},
            "stopReason":"malformed_model_output",
            "usage":{"inputTokens":5,"outputTokens":0,"totalTokens":5}
        }"#;
        let loose = loose_chat_response(parse_response(bytes));
        let fr = opt_ok(&loose.value.finish_reasons);
        assert_eq!(fr, &vec![GenAiKnownFinishReason::Error.into()]);
    }

    // ---------- Recognized-but-unmapped content variants ----------
    //
    // `video`, `guardContent`, `cachePoint` are valid Bedrock content
    // block keys with no GenAi slot. The mapper folds them into
    // NanogatewayUnknown so the wire shape round-trips, but does NOT
    // capture an UnexpectedShape error — they're known unmapped
    // variants, not malformed input.

    #[test]
    fn request_video_content_block_not_flagged_as_unexpected() {
        let bytes = br#"{
            "messages":[{"role":"user","content":[
                {"video":{"format":"mp4","source":{"bytes":"AAAA"}}}
            ]}]
        }"#;
        let loose = loose_chat(parse_request(bytes));
        let msgs = opt_ok(&loose.value.messages);
        assert!(matches!(
            &msgs[0].parts[0],
            GenAiPart::NanogatewayUnknown { .. }
        ));
        assert!(
            !loose
                .errors
                .iter()
                .any(|e| matches!(e.kind, ParseErrorKind::UnexpectedShape)),
            "video should be recognized-but-unmapped, not UnexpectedShape: {:?}",
            loose.errors,
        );
    }

    #[test]
    fn request_guard_content_block_not_flagged_as_unexpected() {
        let bytes = br#"{
            "messages":[{"role":"user","content":[
                {"guardContent":{"text":{"text":"checked"}}}
            ]}]
        }"#;
        let loose = loose_chat(parse_request(bytes));
        assert!(
            !loose
                .errors
                .iter()
                .any(|e| matches!(e.kind, ParseErrorKind::UnexpectedShape)),
        );
    }

    #[test]
    fn request_cache_point_block_not_flagged_as_unexpected() {
        let bytes = br#"{
            "messages":[{"role":"user","content":[
                {"text":"context"},
                {"cachePoint":{"type":"default"}}
            ]}]
        }"#;
        let loose = loose_chat(parse_request(bytes));
        // text block first, cachePoint folds into Unknown — no error.
        assert!(
            !loose
                .errors
                .iter()
                .any(|e| matches!(e.kind, ParseErrorKind::UnexpectedShape)),
        );
    }

    #[test]
    fn request_truly_unknown_content_block_still_flagged() {
        // A block with NO recognized key (and no extras) should still
        // capture UnexpectedShape. Pins that the loosening above doesn't
        // hide real malformed input.
        let bytes = br#"{
            "messages":[{"role":"user","content":[{"whatIsThis":{"x":1}}]}]
        }"#;
        let loose = loose_chat(parse_request(bytes));
        assert!(
            loose
                .errors
                .iter()
                .any(|e| matches!(e.kind, ParseErrorKind::UnexpectedShape)),
            "expected UnexpectedShape for truly-unknown block, got: {:?}",
            loose.errors,
        );
    }

    #[test]
    fn system_block_with_unknown_shape_captures_error() {
        // System blocks are restricted to text / guardContent /
        // cachePoint. A truly-unknown shape should record an error.
        let bytes = br#"{
            "messages":[{"role":"user","content":[{"text":"hi"}]}],
            "system":[{"weirdSystemBlock":{}}]
        }"#;
        let loose = loose_chat(parse_request(bytes));
        assert!(
            loose
                .errors
                .iter()
                .any(|e| matches!(e.kind, ParseErrorKind::UnexpectedShape)),
            "expected UnexpectedShape for unknown system block, got: {:?}",
            loose.errors,
        );
    }

    // ---------- Coverage gaps ----------

    #[test]
    fn request_document_block_pdf_maps_to_application_pdf_mime() {
        let bytes = br#"{
            "messages":[{"role":"user","content":[
                {"document":{"format":"pdf","name":"report.pdf","source":{"bytes":"JVBERi0="}}}
            ]}]
        }"#;
        let loose = loose_chat(parse_request(bytes));
        let msgs = opt_ok(&loose.value.messages);
        match &msgs[0].parts[0] {
            GenAiPart::Blob {
                mime_type, content, ..
            } => {
                assert_eq!(mime_type.as_deref(), Some("application/pdf"));
                assert_eq!(content, "JVBERi0=");
            }
            other => panic!("expected Blob, got {other:?}"),
        }
    }

    #[test]
    fn request_document_block_unknown_format_falls_back_to_application_mime() {
        // Format the mapping table doesn't know about — fall back to
        // `application/{format}`, not panic / skip.
        let bytes = br#"{
            "messages":[{"role":"user","content":[
                {"document":{"format":"epub","source":{"bytes":"AAAA"}}}
            ]}]
        }"#;
        let loose = loose_chat(parse_request(bytes));
        let msgs = opt_ok(&loose.value.messages);
        match &msgs[0].parts[0] {
            GenAiPart::Blob { mime_type, .. } => {
                assert_eq!(mime_type.as_deref(), Some("application/epub"));
            }
            other => panic!("expected Blob, got {other:?}"),
        }
    }

    #[test]
    fn request_multi_turn_history_preserves_order_and_roles() {
        let bytes = br#"{
            "messages":[
                {"role":"user","content":[{"text":"q1"}]},
                {"role":"assistant","content":[{"text":"a1"}]},
                {"role":"user","content":[{"text":"q2"}]}
            ]
        }"#;
        let loose = loose_chat(parse_request(bytes));
        let msgs = opt_ok(&loose.value.messages);
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0].role, GenAiKnownRole::User.into());
        assert_eq!(msgs[1].role, GenAiKnownRole::Assistant.into());
        assert_eq!(msgs[2].role, GenAiKnownRole::User.into());
        assert!(matches!(&msgs[0].parts[0], GenAiPart::Text { content } if content == "q1"));
        assert!(matches!(&msgs[1].parts[0], GenAiPart::Text { content } if content == "a1"));
        assert!(matches!(&msgs[2].parts[0], GenAiPart::Text { content } if content == "q2"));
    }

    #[test]
    fn request_tool_input_schema_content_variant_falls_back_to_content() {
        // `inputSchema: {content: ...}` (rarer form) should land in
        // `parameters` when `json` is absent.
        let bytes = br#"{
            "messages":[{"role":"user","content":[{"text":"hi"}]}],
            "toolConfig":{
                "tools":[
                    {"toolSpec":{
                        "name":"echo",
                        "inputSchema":{"content":{"shape":"raw"}}
                    }}
                ]
            }
        }"#;
        let loose = loose_chat(parse_request(bytes));
        let tools = opt_ok(&loose.value.tool_definitions);
        match &tools[0] {
            GenAiToolDefinition::Function { parameters, .. } => {
                let schema = parameters.as_ref().expect("schema present");
                assert_eq!(schema.get("shape").and_then(Value::as_str), Some("raw"));
            }
            other @ GenAiToolDefinition::Generic { .. } => {
                panic!("expected Function tool, got {other:?}")
            }
        }
    }

    #[test]
    fn request_tool_with_no_tool_spec_falls_to_generic() {
        // Bedrock Tool union supports `{toolSpec}` and `{cachePoint}`.
        // A tool without `toolSpec` (e.g. carrying a cachePoint at the
        // tool level) should round-trip as Generic, preserving the
        // wire shape rather than being silently dropped.
        let bytes = br#"{
            "messages":[{"role":"user","content":[{"text":"hi"}]}],
            "toolConfig":{
                "tools":[
                    {"cachePoint":{"type":"default"}}
                ]
            }
        }"#;
        let loose = loose_chat(parse_request(bytes));
        let tools = opt_ok(&loose.value.tool_definitions);
        assert_eq!(tools.len(), 1);
        match &tools[0] {
            GenAiToolDefinition::Generic { extra, .. } => {
                assert!(
                    extra.contains_key("cachePoint"),
                    "expected cachePoint in extra: {extra:?}"
                );
            }
            other @ GenAiToolDefinition::Function { .. } => {
                panic!("expected Generic tool, got {other:?}")
            }
        }
    }

    // ---------- High-value edge cases ----------
    //
    // These pin behaviors that are easy to break unwittingly when
    // changing the content-block dispatch or the typed-mirror schema.

    #[test]
    fn request_parallel_tool_calls_in_one_assistant_message() {
        // Bedrock (like Anthropic) supports parallel tool calls — one
        // assistant message with multiple `toolUse` content blocks.
        // Each must surface as a distinct `ToolCall` part with its own
        // id, in order.
        let bytes = br#"{
            "messages":[{"role":"assistant","content":[
                {"toolUse":{"toolUseId":"tu_1","name":"get_weather","input":{"city":"Tokyo"}}},
                {"toolUse":{"toolUseId":"tu_2","name":"get_weather","input":{"city":"NYC"}}}
            ]}]
        }"#;
        let loose = loose_chat(parse_request(bytes));
        let msgs = opt_ok(&loose.value.messages);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].parts.len(), 2);
        let ids: Vec<Option<&str>> = msgs[0]
            .parts
            .iter()
            .map(|p| match p {
                GenAiPart::ToolCall { id, .. } => id.as_deref(),
                _ => None,
            })
            .collect();
        assert_eq!(ids, vec![Some("tu_1"), Some("tu_2")]);
    }

    #[test]
    fn request_multi_modal_mix_in_one_user_message() {
        // A single user message can carry text + image + a follow-up
        // text in any order. The parser must preserve part order so
        // downstream consumers see the same context the model saw.
        let bytes = br#"{
            "messages":[{"role":"user","content":[
                {"text":"context before"},
                {"image":{"format":"png","source":{"bytes":"AAAA"}}},
                {"text":"context after"}
            ]}]
        }"#;
        let loose = loose_chat(parse_request(bytes));
        let msgs = opt_ok(&loose.value.messages);
        let parts = &msgs[0].parts;
        assert_eq!(parts.len(), 3);
        assert!(matches!(&parts[0], GenAiPart::Text { content } if content == "context before"));
        assert!(matches!(&parts[1], GenAiPart::Blob { .. }));
        assert!(matches!(&parts[2], GenAiPart::Text { content } if content == "context after"));
    }

    #[test]
    fn request_image_source_bytes_wins_over_s3_location() {
        // If both `bytes` and `s3Location` are set on an image source
        // (malformed but parseable), inline `bytes` should win — it's
        // strictly more authoritative than a reference. Pins the
        // precedence in `blob_or_uri_from_source_with_modality`.
        let bytes = br#"{
            "messages":[{"role":"user","content":[
                {"image":{"format":"png","source":{
                    "bytes":"INLINE_BYTES",
                    "s3Location":{"uri":"s3://bucket/other.png"}
                }}}
            ]}]
        }"#;
        let loose = loose_chat(parse_request(bytes));
        let msgs = opt_ok(&loose.value.messages);
        match &msgs[0].parts[0] {
            GenAiPart::Blob { content, .. } => assert_eq!(content, "INLINE_BYTES"),
            other => panic!("expected Blob (bytes wins), got {other:?}"),
        }
    }

    #[test]
    fn request_empty_messages_array_yields_no_messages() {
        // An explicit empty `messages: []` should not be confused with
        // a populated-but-malformed shape. The resulting RequestParts
        // should expose no messages (`ok_nonempty` returns None for
        // empty Vecs).
        let bytes = br#"{"messages":[]}"#;
        let loose = loose_chat(parse_request(bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        assert!(loose.value.messages.is_none());
    }

    #[test]
    fn request_message_with_empty_content_array_yields_partless_message() {
        // `content: []` is valid wire shape (rare but legal). The
        // resulting input message should have empty `parts` but the
        // role should still surface — useful for tracking turn counts.
        let bytes = br#"{
            "messages":[{"role":"user","content":[]}]
        }"#;
        let loose = loose_chat(parse_request(bytes));
        let msgs = opt_ok(&loose.value.messages);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].role, GenAiKnownRole::User.into());
        assert_eq!(msgs[0].parts.len(), 0);
    }

    #[test]
    fn response_with_multiple_content_blocks_in_message() {
        // Bedrock can return a message with multiple content blocks
        // (text + toolUse — Anthropic-on-Bedrock does this for tool
        // calling). Both must surface in the output message's parts.
        let bytes = br#"{
            "output":{"message":{"role":"assistant","content":[
                {"text":"Let me look that up."},
                {"toolUse":{"toolUseId":"tu_1","name":"get_weather","input":{"city":"NYC"}}}
            ]}},
            "stopReason":"tool_use",
            "usage":{"inputTokens":15,"outputTokens":8,"totalTokens":23}
        }"#;
        let loose = loose_chat_response(parse_response(bytes));
        let msgs = opt_ok(&loose.value.messages);
        let parts = &msgs[0].parts;
        assert_eq!(parts.len(), 2);
        assert!(
            matches!(&parts[0], GenAiPart::Text { content } if content == "Let me look that up.")
        );
        assert!(matches!(&parts[1], GenAiPart::ToolCall { name, .. } if name == "get_weather"));
        // stop_reason flows through to per-message finish_reason too.
        assert_eq!(
            msgs[0].finish_reason,
            GenAiKnownFinishReason::ToolCall.into()
        );
    }

    // ---------- Streaming aggregator ----------
    //
    // These tests drive `parse_streaming_response` end-to-end with
    // hand-rolled binary frames built by `eventstream::test_helpers`.
    // They cover: simple text aggregation, parallel tool calls,
    // metadata-carried usage, exception-frame error surfacing, and the
    // empty-stream / malformed-frame defensive paths.

    use super::eventstream::test_helpers::{build_event_frame, build_frame};

    /// Build the wire bytes for a sequence of typed event frames.
    fn build_stream(events: &[(&str, &str)]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for (event_type, payload) in events {
            bytes.extend(build_event_frame(event_type, payload));
        }
        bytes
    }

    #[test]
    fn streaming_text_message_aggregates_deltas_in_order() {
        let bytes = build_stream(&[
            ("messageStart", r#"{"role":"assistant"}"#),
            ("contentBlockStart", r#"{"contentBlockIndex":0,"start":{}}"#),
            (
                "contentBlockDelta",
                r#"{"contentBlockIndex":0,"delta":{"text":"Hi "}}"#,
            ),
            (
                "contentBlockDelta",
                r#"{"contentBlockIndex":0,"delta":{"text":"streaming."}}"#,
            ),
            ("contentBlockStop", r#"{"contentBlockIndex":0}"#),
            ("messageStop", r#"{"stopReason":"end_turn"}"#),
            (
                "metadata",
                r#"{"usage":{"inputTokens":9,"outputTokens":4,"totalTokens":13}}"#,
            ),
        ]);
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let msgs = opt_ok(&loose.value.messages);
        assert_eq!(msgs.len(), 1);
        match &msgs[0].parts[0] {
            GenAiPart::Text { content } => assert_eq!(content, "Hi streaming."),
            other => panic!("expected Text, got {other:?}"),
        }
        let fr = opt_ok(&loose.value.finish_reasons);
        assert_eq!(fr, &vec![GenAiKnownFinishReason::Stop.into()]);
        assert_eq!(*opt_ok(&loose.value.usage.input), 9);
        assert_eq!(*opt_ok(&loose.value.usage.output), 4);
    }

    #[test]
    fn streaming_tool_use_aggregates_input_json_across_deltas() {
        // Bedrock streams toolUse.input as JSON-string fragments
        // across multiple deltas. The aggregator concatenates them
        // and parses once at the end.
        let bytes = build_stream(&[
            ("messageStart", r#"{"role":"assistant"}"#),
            (
                "contentBlockStart",
                r#"{"contentBlockIndex":0,"start":{"toolUse":{"toolUseId":"tu_1","name":"get_weather"}}}"#,
            ),
            (
                "contentBlockDelta",
                r#"{"contentBlockIndex":0,"delta":{"toolUse":{"input":"{\"city\":"}}}"#,
            ),
            (
                "contentBlockDelta",
                r#"{"contentBlockIndex":0,"delta":{"toolUse":{"input":"\"Tokyo\"}"}}}"#,
            ),
            ("contentBlockStop", r#"{"contentBlockIndex":0}"#),
            ("messageStop", r#"{"stopReason":"tool_use"}"#),
        ]);
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let msgs = opt_ok(&loose.value.messages);
        match &msgs[0].parts[0] {
            GenAiPart::ToolCall {
                id,
                name,
                arguments,
            } => {
                assert_eq!(id.as_deref(), Some("tu_1"));
                assert_eq!(name, "get_weather");
                assert_eq!(arguments.get("city").and_then(Value::as_str), Some("Tokyo"));
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }
        let fr = opt_ok(&loose.value.finish_reasons);
        assert_eq!(fr, &vec![GenAiKnownFinishReason::ToolCall.into()]);
    }

    #[test]
    fn streaming_parallel_tool_calls_keyed_by_index() {
        // Two tool calls in the same message — distinct
        // contentBlockIndex values. The aggregator must keep them
        // separate and surface both parts in order.
        let bytes = build_stream(&[
            ("messageStart", r#"{"role":"assistant"}"#),
            (
                "contentBlockStart",
                r#"{"contentBlockIndex":0,"start":{"toolUse":{"toolUseId":"tu_a","name":"f"}}}"#,
            ),
            (
                "contentBlockDelta",
                r#"{"contentBlockIndex":0,"delta":{"toolUse":{"input":"{}"}}}"#,
            ),
            ("contentBlockStop", r#"{"contentBlockIndex":0}"#),
            (
                "contentBlockStart",
                r#"{"contentBlockIndex":1,"start":{"toolUse":{"toolUseId":"tu_b","name":"g"}}}"#,
            ),
            (
                "contentBlockDelta",
                r#"{"contentBlockIndex":1,"delta":{"toolUse":{"input":"{}"}}}"#,
            ),
            ("contentBlockStop", r#"{"contentBlockIndex":1}"#),
            ("messageStop", r#"{"stopReason":"tool_use"}"#),
        ]);
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        let msgs = opt_ok(&loose.value.messages);
        let parts = &msgs[0].parts;
        assert_eq!(parts.len(), 2);
        let ids: Vec<Option<&str>> = parts
            .iter()
            .map(|p| match p {
                GenAiPart::ToolCall { id, .. } => id.as_deref(),
                _ => None,
            })
            .collect();
        assert_eq!(ids, vec![Some("tu_a"), Some("tu_b")]);
    }

    #[test]
    fn streaming_reasoning_block_aggregates_text() {
        let bytes = build_stream(&[
            ("messageStart", r#"{"role":"assistant"}"#),
            ("contentBlockStart", r#"{"contentBlockIndex":0,"start":{}}"#),
            (
                "contentBlockDelta",
                r#"{"contentBlockIndex":0,"delta":{"reasoningContent":{"text":"step "}}}"#,
            ),
            (
                "contentBlockDelta",
                r#"{"contentBlockIndex":0,"delta":{"reasoningContent":{"text":"one"}}}"#,
            ),
            ("contentBlockStop", r#"{"contentBlockIndex":0}"#),
            ("messageStop", r#"{"stopReason":"end_turn"}"#),
        ]);
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        let msgs = opt_ok(&loose.value.messages);
        match &msgs[0].parts[0] {
            GenAiPart::Reasoning { content } => assert_eq!(content, "step one"),
            other => panic!("expected Reasoning, got {other:?}"),
        }
    }

    #[test]
    fn streaming_exception_frame_records_error_and_continues() {
        // A `:message-type = "exception"` frame mid-stream should not
        // sink the rest of the response. The aggregator captures the
        // exception message as a parse error and still surfaces any
        // content blocks that did stream cleanly.
        let mut bytes = build_stream(&[
            ("messageStart", r#"{"role":"assistant"}"#),
            ("contentBlockStart", r#"{"contentBlockIndex":0,"start":{}}"#),
            (
                "contentBlockDelta",
                r#"{"contentBlockIndex":0,"delta":{"text":"partial"}}"#,
            ),
        ]);
        bytes.extend(build_frame(
            &[
                (":message-type", "exception"),
                (":exception-type", "throttlingException"),
                (":content-type", "application/json"),
            ],
            br#"{"message":"slow down"}"#,
        ));
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        // Partial content still surfaces.
        let msgs = opt_ok(&loose.value.messages);
        assert_eq!(msgs.len(), 1);
        // And the exception lands as a parse error.
        assert!(
            loose
                .errors
                .iter()
                .any(|e| matches!(e.kind, ParseErrorKind::Other)),
            "expected Other (exception) error, got: {:?}",
            loose.errors,
        );
        // The exception is also reflected in the finish reason: a
        // stream that ends with an exception (no `messageStop`) must
        // not be labeled as a clean Stop. The synthetic
        // `malformed_model_output` injected by the aggregator routes
        // through `stop_reason_to_genai` to `Error`.
        let fr = opt_ok(&loose.value.finish_reasons);
        assert_eq!(
            fr,
            &vec![GenAiKnownFinishReason::Error.into()],
            "exception-terminated stream must NOT default to Stop",
        );
    }

    #[test]
    fn streaming_real_message_stop_after_exception_wins() {
        // If a `messageStop` does manage to arrive after an exception
        // frame, its real stopReason wins over the synthetic
        // `malformed_model_output` — last-non-empty-wins, same as for
        // any other field.
        let mut bytes = build_stream(&[
            ("messageStart", r#"{"role":"assistant"}"#),
            ("contentBlockStart", r#"{"contentBlockIndex":0,"start":{}}"#),
            (
                "contentBlockDelta",
                r#"{"contentBlockIndex":0,"delta":{"text":"hi"}}"#,
            ),
        ]);
        bytes.extend(build_frame(
            &[
                (":message-type", "exception"),
                (":exception-type", "throttlingException"),
                (":content-type", "application/json"),
            ],
            br#"{"message":"slow down"}"#,
        ));
        bytes.extend(build_event_frame(
            "messageStop",
            r#"{"stopReason":"end_turn"}"#,
        ));
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        let fr = opt_ok(&loose.value.finish_reasons);
        assert_eq!(fr, &vec![GenAiKnownFinishReason::Stop.into()]);
    }

    #[test]
    fn streaming_empty_input_yields_no_messages_no_error() {
        // No frames at all. The aggregator should produce an empty
        // response with no spurious errors — useful for not-yet-flushed
        // streams that get cut off cleanly at byte zero.
        let loose = loose_chat_response(parse_streaming_response(&[]));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        assert!(loose.value.messages.is_none());
    }

    #[test]
    fn streaming_corrupt_frame_surfaces_decode_error() {
        // Build a clean frame, then corrupt a byte of its message CRC.
        // The decoder rejects the frame; the aggregator surfaces the
        // failure as an InvalidJson parse error (with the underlying
        // EventStreamError variant in the context).
        let mut bytes = build_event_frame("messageStart", r#"{"role":"assistant"}"#);
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        assert!(
            loose
                .errors
                .iter()
                .any(|e| matches!(e.kind, ParseErrorKind::InvalidJson)),
            "expected InvalidJson error from CRC mismatch, got: {:?}",
            loose.errors,
        );
    }

    #[test]
    fn streaming_unknown_event_type_records_error_but_continues() {
        // Future AWS events shouldn't pass silently. The aggregator
        // captures the unknown event and continues processing.
        let bytes = build_stream(&[
            ("messageStart", r#"{"role":"assistant"}"#),
            ("someFutureEvent", r#"{"new":"shape"}"#),
            ("messageStop", r#"{"stopReason":"end_turn"}"#),
        ]);
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        // Should still have a finish reason from messageStop.
        let fr = opt_ok(&loose.value.finish_reasons);
        assert_eq!(fr, &vec![GenAiKnownFinishReason::Stop.into()]);
        // And the unknown event captured.
        assert!(
            loose
                .errors
                .iter()
                .any(|e| matches!(e.kind, ParseErrorKind::UnexpectedShape)),
        );
    }

    // ---------- Codex review responses ----------

    #[test]
    fn streaming_unknown_delta_variant_records_error_not_silent_drop() {
        // AWS may add new `contentBlockDelta.delta` variants in the
        // future (image deltas, tool-result deltas, ...). Today the
        // parser knows text / toolUse / reasoningContent only. An
        // unknown variant must NOT silently materialize as an empty
        // text block — it must surface as UnexpectedShape so the gap
        // is visible.
        let bytes = build_stream(&[
            ("messageStart", r#"{"role":"assistant"}"#),
            ("contentBlockStart", r#"{"contentBlockIndex":0,"start":{}}"#),
            (
                "contentBlockDelta",
                r#"{"contentBlockIndex":0,"delta":{"futureDeltaVariant":{"some":"payload"}}}"#,
            ),
            ("messageStop", r#"{"stopReason":"end_turn"}"#),
        ]);
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        assert!(
            loose
                .errors
                .iter()
                .any(|e| matches!(e.kind, ParseErrorKind::UnexpectedShape)
                    && e.context.as_deref().is_some_and(
                        |c| c.contains("contentBlockDelta") && c.contains("futureDeltaVariant")
                    )),
            "expected UnexpectedShape error mentioning the unknown variant key: {:?}",
            loose.errors,
        );
    }

    #[test]
    fn streaming_unknown_content_block_start_variant_records_error() {
        // Same concern for `contentBlockStart.start`. Today only
        // `toolUse` is known; unknown variants must surface, not
        // silently seed an empty text block.
        let bytes = build_stream(&[
            ("messageStart", r#"{"role":"assistant"}"#),
            (
                "contentBlockStart",
                r#"{"contentBlockIndex":0,"start":{"imageStart":{"format":"png"}}}"#,
            ),
            (
                "contentBlockDelta",
                r#"{"contentBlockIndex":0,"delta":{"text":"x"}}"#,
            ),
            ("messageStop", r#"{"stopReason":"end_turn"}"#),
        ]);
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        assert!(
            loose
                .errors
                .iter()
                .any(|e| matches!(e.kind, ParseErrorKind::UnexpectedShape)
                    && e.context.as_deref().is_some_and(
                        |c| c.contains("contentBlockStart") && c.contains("imageStart")
                    )),
            "expected UnexpectedShape error mentioning the unknown start variant: {:?}",
            loose.errors,
        );
    }

    #[test]
    fn streaming_truncated_before_message_stop_yields_error_finish_reason() {
        // Stream cut off mid-stream (CRC failure / truncation) before
        // `messageStop` ever arrived. The parser MUST NOT default the
        // finish reason to Stop — that would mislabel a broken
        // upstream as a clean completion. Instead, the synthetic
        // `malformed_model_output` stop reason injected by
        // `parse_streaming_response` maps to `GenAiKnownFinishReason::Error`.
        let mut bytes = build_stream(&[
            ("messageStart", r#"{"role":"assistant"}"#),
            ("contentBlockStart", r#"{"contentBlockIndex":0,"start":{}}"#),
            (
                "contentBlockDelta",
                r#"{"contentBlockIndex":0,"delta":{"text":"partial"}}"#,
            ),
        ]);
        // Corrupt the trailing message CRC of the last frame so the
        // decoder bails before reaching any messageStop.
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;

        let loose = loose_chat_response(parse_streaming_response(&bytes));
        let fr = opt_ok(&loose.value.finish_reasons);
        assert_eq!(
            fr,
            &vec![GenAiKnownFinishReason::Error.into()],
            "truncated stream must NOT default to Stop",
        );
        // The decode failure is still captured on the span.
        assert!(
            loose
                .errors
                .iter()
                .any(|e| matches!(e.kind, ParseErrorKind::InvalidJson)),
        );
    }

    #[test]
    fn streaming_malformed_event_payload_records_error() {
        // A frame's payload claims to be a `messageStop` (event-type
        // header) but the JSON inside doesn't deserialize. The parser
        // captures an InvalidJson error rather than silently
        // dropping the event.
        let bytes = build_stream(&[
            ("messageStart", r#"{"role":"assistant"}"#),
            ("messageStop", r"NOT JSON AT ALL"),
        ]);
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        assert!(
            loose
                .errors
                .iter()
                .any(|e| matches!(e.kind, ParseErrorKind::InvalidJson)
                    && e.context
                        .as_deref()
                        .is_some_and(|c| c.contains("messageStop"))),
            "expected InvalidJson error mentioning the failing event type: {:?}",
            loose.errors,
        );
    }

    #[test]
    fn streaming_malformed_content_block_stop_records_error() {
        // Regression for the codex P2: `contentBlockStop` used to skip
        // JSON deserialization entirely, so schema-shifted stop
        // payloads were silently swallowed. Now the arm runs through
        // `parse_event` like every other event type and surfaces an
        // `InvalidJson` error with the event name in context.
        let bytes = build_stream(&[
            ("messageStart", r#"{"role":"assistant"}"#),
            ("contentBlockStop", r"NOT JSON"),
            ("messageStop", r#"{"stopReason":"end_turn"}"#),
        ]);
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        assert!(
            loose
                .errors
                .iter()
                .any(|e| matches!(e.kind, ParseErrorKind::InvalidJson)
                    && e.context
                        .as_deref()
                        .is_some_and(|c| c.contains("contentBlockStop"))),
            "expected InvalidJson error mentioning contentBlockStop: {:?}",
            loose.errors,
        );
    }

    #[test]
    fn streaming_citation_delta_preserved_not_dropped() {
        // Regression for the codex P1: `citation` is a documented
        // `ContentBlockDelta` member. Previously it landed in the
        // generic `extra` map and the block materialized as empty
        // text, losing the citation data. Now the aggregator
        // accumulates citation payloads on the block and surfaces them
        // via `NanogatewayUnknown` on the span.
        let bytes = build_stream(&[
            ("messageStart", r#"{"role":"assistant"}"#),
            ("contentBlockStart", r#"{"contentBlockIndex":0,"start":{}}"#),
            (
                "contentBlockDelta",
                r#"{"contentBlockIndex":0,"delta":{"citation":{"sourceContent":[{"text":"hello"}],"location":{"documentChar":{"documentIndex":0,"start":0,"end":5}}}}}"#,
            ),
            ("contentBlockStop", r#"{"contentBlockIndex":0}"#),
            ("messageStop", r#"{"stopReason":"end_turn"}"#),
        ]);
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        // Citation is a recognized variant — no UnexpectedShape from
        // the streaming side or the convert_content_block fallback.
        assert!(
            !loose
                .errors
                .iter()
                .any(|e| matches!(e.kind, ParseErrorKind::UnexpectedShape)),
            "citation delta should not surface as UnexpectedShape: {:?}",
            loose.errors,
        );
        // The citation payload lands on the span via
        // NanogatewayUnknown. Verify it actually round-tripped.
        let msgs = opt_ok(&loose.value.messages);
        let part = &msgs[0].parts[0];
        match part {
            GenAiPart::NanogatewayUnknown { content } => {
                assert!(
                    content.get("citation_deltas").is_some(),
                    "expected citation_deltas key in NanogatewayUnknown content, got: {content:?}",
                );
            }
            other => panic!("expected NanogatewayUnknown carrying citation, got {other:?}"),
        }
    }

    #[test]
    fn streaming_image_delta_preserved_not_dropped() {
        let bytes = build_stream(&[
            ("messageStart", r#"{"role":"assistant"}"#),
            ("contentBlockStart", r#"{"contentBlockIndex":0,"start":{}}"#),
            (
                "contentBlockDelta",
                r#"{"contentBlockIndex":0,"delta":{"image":{"bytes":"AAAA"}}}"#,
            ),
            ("contentBlockStop", r#"{"contentBlockIndex":0}"#),
            ("messageStop", r#"{"stopReason":"end_turn"}"#),
        ]);
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        assert!(
            !loose
                .errors
                .iter()
                .any(|e| matches!(e.kind, ParseErrorKind::UnexpectedShape)),
            "image delta should not surface as UnexpectedShape: {:?}",
            loose.errors,
        );
        let msgs = opt_ok(&loose.value.messages);
        match &msgs[0].parts[0] {
            GenAiPart::NanogatewayUnknown { content } => {
                assert!(content.get("image_deltas").is_some());
            }
            other => panic!("expected NanogatewayUnknown carrying image, got {other:?}"),
        }
    }

    #[test]
    fn streaming_reasoning_signature_delta_preserved() {
        // Regression for the codex P1: `signature` is a documented
        // member of `ReasoningContentBlockDelta`. The Bedrock spec
        // requires "include the text and its signature unmodified" on
        // multi-turn round-trip, so dropping it (the old behavior)
        // would silently break follow-up calls. Now a reasoning block
        // carrying signature material routes through
        // `NanogatewayUnknown` with text + signature riding together.
        let bytes = build_stream(&[
            ("messageStart", r#"{"role":"assistant"}"#),
            ("contentBlockStart", r#"{"contentBlockIndex":0,"start":{}}"#),
            (
                "contentBlockDelta",
                r#"{"contentBlockIndex":0,"delta":{"reasoningContent":{"text":"step one"}}}"#,
            ),
            (
                "contentBlockDelta",
                r#"{"contentBlockIndex":0,"delta":{"reasoningContent":{"signature":"sig_abc123"}}}"#,
            ),
            ("contentBlockStop", r#"{"contentBlockIndex":0}"#),
            ("messageStop", r#"{"stopReason":"end_turn"}"#),
        ]);
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        assert!(
            !loose
                .errors
                .iter()
                .any(|e| matches!(e.kind, ParseErrorKind::UnexpectedShape)),
            "reasoning signature must not surface as UnexpectedShape: {:?}",
            loose.errors,
        );
        let msgs = opt_ok(&loose.value.messages);
        match &msgs[0].parts[0] {
            GenAiPart::NanogatewayUnknown { content } => {
                assert_eq!(
                    content.get("reasoning_signature").and_then(Value::as_str),
                    Some("sig_abc123"),
                    "signature must round-trip: {content:?}",
                );
                assert_eq!(
                    content.get("reasoning_text").and_then(Value::as_str),
                    Some("step one"),
                    "text must round-trip alongside signature: {content:?}",
                );
            }
            other => {
                panic!("expected NanogatewayUnknown carrying reasoning+signature, got {other:?}")
            }
        }
    }

    #[test]
    fn streaming_reasoning_redacted_delta_preserved() {
        let bytes = build_stream(&[
            ("messageStart", r#"{"role":"assistant"}"#),
            ("contentBlockStart", r#"{"contentBlockIndex":0,"start":{}}"#),
            (
                "contentBlockDelta",
                r#"{"contentBlockIndex":0,"delta":{"reasoningContent":{"redactedContent":"BASE64=="}}}"#,
            ),
            ("contentBlockStop", r#"{"contentBlockIndex":0}"#),
            ("messageStop", r#"{"stopReason":"end_turn"}"#),
        ]);
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        assert!(
            !loose
                .errors
                .iter()
                .any(|e| matches!(e.kind, ParseErrorKind::UnexpectedShape)),
            "redactedContent must not surface as UnexpectedShape: {:?}",
            loose.errors,
        );
        let msgs = opt_ok(&loose.value.messages);
        match &msgs[0].parts[0] {
            GenAiPart::NanogatewayUnknown { content } => {
                let red = content
                    .get("reasoning_redacted")
                    .and_then(Value::as_array)
                    .unwrap_or_else(|| panic!("missing reasoning_redacted array: {content:?}"));
                assert_eq!(red.len(), 1);
                assert_eq!(red[0].as_str(), Some("BASE64=="));
            }
            other => {
                panic!("expected NanogatewayUnknown carrying redactedContent, got {other:?}")
            }
        }
    }

    #[test]
    fn streaming_tool_result_start_preserves_required_tool_use_id() {
        // Regression for the codex P1 round-3: AWS now lists
        // `ContentBlockStart.toolResult` as a documented member with
        // `toolUseId` required. Previously the parser only read
        // `start.toolUse` and dumped everything else into `extra` →
        // UnexpectedShape → metadata lost. Now `start.toolResult`
        // rides on the block accumulator and lands in
        // `BedrockContentBlock.extra.tool_result_start` so the
        // `toolUseId` reaches the span.
        let bytes = build_stream(&[
            ("messageStart", r#"{"role":"assistant"}"#),
            (
                "contentBlockStart",
                r#"{"contentBlockIndex":0,"start":{"toolResult":{"toolUseId":"tu_42","status":"success"}}}"#,
            ),
            ("contentBlockStop", r#"{"contentBlockIndex":0}"#),
            ("messageStop", r#"{"stopReason":"end_turn"}"#),
        ]);
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        assert!(
            !loose
                .errors
                .iter()
                .any(|e| matches!(e.kind, ParseErrorKind::UnexpectedShape)),
            "toolResult start should not surface as UnexpectedShape: {:?}",
            loose.errors,
        );
        let msgs = opt_ok(&loose.value.messages);
        match &msgs[0].parts[0] {
            GenAiPart::NanogatewayUnknown { content } => {
                let tr = content
                    .get("tool_result_start")
                    .unwrap_or_else(|| panic!("missing tool_result_start: {content:?}"));
                assert_eq!(
                    tr.get("toolUseId").and_then(Value::as_str),
                    Some("tu_42"),
                    "toolUseId must round-trip: {tr:?}",
                );
            }
            other => panic!("expected NanogatewayUnknown carrying toolResult start, got {other:?}"),
        }
    }

    #[test]
    fn streaming_image_start_preserved() {
        let bytes = build_stream(&[
            ("messageStart", r#"{"role":"assistant"}"#),
            (
                "contentBlockStart",
                r#"{"contentBlockIndex":0,"start":{"image":{"format":"png"}}}"#,
            ),
            ("contentBlockStop", r#"{"contentBlockIndex":0}"#),
            ("messageStop", r#"{"stopReason":"end_turn"}"#),
        ]);
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        assert!(
            !loose
                .errors
                .iter()
                .any(|e| matches!(e.kind, ParseErrorKind::UnexpectedShape)),
            "image start should not surface as UnexpectedShape: {:?}",
            loose.errors,
        );
        let msgs = opt_ok(&loose.value.messages);
        match &msgs[0].parts[0] {
            GenAiPart::NanogatewayUnknown { content } => {
                assert!(content.get("image_start").is_some());
            }
            other => panic!("expected NanogatewayUnknown carrying image start, got {other:?}"),
        }
    }

    #[test]
    fn streaming_tool_result_delta_preserved_not_dropped() {
        let bytes = build_stream(&[
            ("messageStart", r#"{"role":"assistant"}"#),
            ("contentBlockStart", r#"{"contentBlockIndex":0,"start":{}}"#),
            (
                "contentBlockDelta",
                r#"{"contentBlockIndex":0,"delta":{"toolResult":[{"text":"42"}]}}"#,
            ),
            ("contentBlockStop", r#"{"contentBlockIndex":0}"#),
            ("messageStop", r#"{"stopReason":"end_turn"}"#),
        ]);
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        assert!(
            !loose
                .errors
                .iter()
                .any(|e| matches!(e.kind, ParseErrorKind::UnexpectedShape)),
            "toolResult delta should not surface as UnexpectedShape: {:?}",
            loose.errors,
        );
        let msgs = opt_ok(&loose.value.messages);
        match &msgs[0].parts[0] {
            GenAiPart::NanogatewayUnknown { content } => {
                assert!(content.get("tool_result_deltas").is_some());
            }
            other => panic!("expected NanogatewayUnknown carrying toolResult, got {other:?}"),
        }
    }
}
