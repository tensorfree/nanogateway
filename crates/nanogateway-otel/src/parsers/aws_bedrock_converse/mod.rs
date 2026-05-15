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
//! - **Non-streaming response parsing**: only `Converse`. Yields token
//!   usage, output messages, and finish reason.
//! - **Streaming response parsing**: **not implemented**. Bedrock
//!   `ConverseStream` returns `application/vnd.amazon.eventstream`, a
//!   binary event-stream format unrelated to SSE. Parsing it requires a
//!   new binary frame decoder and is left for a follow-up. Today,
//!   `ConverseStream` users still get request-side `gen_ai.*` attributes
//!   (input messages, sampling, system_instructions); response-side
//!   aggregation is missing.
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

pub mod types;

use crate::extractor::{IntoGenAi, loose_extract, loose_extract_from_value};
use crate::loose::{Fallible, Loose, ParseErr, ParseErrorKind, ParseErrorScope};
use crate::parsers::shared::{ok_nonempty, opt_into_ok, role_to_genai};
use crate::parts::{
    ChatCompletionRequestParts, ChatCompletionResponseParts, RequestParts, ResponseParts,
    SamplingParams, TokenUsage,
};
use nanogateway_genai_types::{
    GenAiFinishReason, GenAiInputMessage, GenAiKnownFinishReason, GenAiKnownModality,
    GenAiModality, GenAiOutputMessage, GenAiPart, GenAiToolDefinition,
};
use serde_json::Value;

pub use types::{
    BedrockBlobSource, BedrockContentBlock, BedrockConverseOutput, BedrockConverseRequest,
    BedrockConverseResponse, BedrockDocumentBlock, BedrockImageBlock, BedrockInferenceConfig,
    BedrockInputSchema, BedrockMessage, BedrockReasoningContent, BedrockReasoningText,
    BedrockS3Location, BedrockSystemContentBlock, BedrockTool, BedrockToolConfig,
    BedrockToolResult, BedrockToolSpec, BedrockToolUse, BedrockUsage,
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
    // A block with none of the known keys (truly unknown shape)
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
            other => panic!("expected Function tool, got {other:?}"),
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
            other => panic!("expected Function tool, got {other:?}"),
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
            other => panic!("expected Generic tool, got {other:?}"),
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
}
