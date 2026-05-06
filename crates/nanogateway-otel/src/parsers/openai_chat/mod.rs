//! OpenAI Chat Completions parser.
//!
//! Two stages per §6 of the design:
//!
//! 1. [`LooseParseFromBytes`] on [`OpenAIChatCompletionsRequest`]: bytes →
//!    typed Rust mirror. Provided by the blanket impl in
//!    [`crate::extractor`] (two-pass `serde_json`: `InvalidJson` on
//!    syntax-level failures, `UnexpectedShape` on shape mismatch).
//!
//! 2. [`IntoGenAi<RequestParts>`] on the same mirror: typed Rust → OTel
//!    [`RequestParts`]. System messages split into `system_instructions`;
//!    tool messages become [`GenAiPart::ToolCallResponse`]; assistant tool
//!    calls become [`GenAiPart::ToolCall`] (arguments JSON-parsed once with
//!    a `ToolCallArgumentsNotJson` error on failure); content arrays map to
//!    `Text` / `Uri` (image_url) / `NanogatewayUnknown` (anything else).
//!
//! Response and streaming parsers ship in PRs 8 and 9. This PR is request
//! parsing only.

pub mod types;

use crate::extractor::{IntoGenAi, LooseParseFromBytes};
use crate::loose::{Loose, ParseError, ParseErrorKind};
use crate::parts::{RequestParts, ResponseParts, SamplingParams, TokenUsage};
use nanogateway_genai_types::{
    GenAiFinishReason, GenAiInputMessage, GenAiKnownFinishReason, GenAiKnownRole,
    GenAiOutputMessage, GenAiPart, GenAiRole, GenAiToolDefinition,
};
use serde_json::{Value, json};
pub use types::{
    OpenAIChatCompletionChunk, OpenAIChatCompletionsRequest, OpenAIChatCompletionsResponse,
    OpenAIChoice, OpenAIChoiceMessage, OpenAIChunkChoice, OpenAICompletionTokensDetails,
    OpenAIContentPart, OpenAIDelta, OpenAIDeltaToolCall, OpenAIDeltaToolCallFunction,
    OpenAIFunctionDef, OpenAIMessage, OpenAIMessageContent, OpenAIPromptTokensDetails,
    OpenAIResponseFormat, OpenAIStop, OpenAITool, OpenAIToolCall, OpenAIToolCallFunction,
    OpenAIUsage,
};

use crate::parsers::shared::sse;
use std::collections::BTreeMap;

// =============================================================================
// Stage 2: typed mirror -> OTel RequestParts
// (Stage 1 is the blanket impl in `crate::extractor`.)
// =============================================================================

impl IntoGenAi<RequestParts> for OpenAIChatCompletionsRequest {
    fn into_gen_ai(self) -> Loose<RequestParts> {
        let mut errors = Vec::new();

        let sampling = SamplingParams {
            temperature: self.temperature,
            top_p: self.top_p,
            // OpenAI Chat Completions has no top_k.
            top_k: None,
            // OpenAI deprecated `max_tokens` in favor of
            // `max_completion_tokens` — accept either, prefer the new name.
            max_tokens: self.max_completion_tokens.or(self.max_tokens),
            frequency_penalty: self.frequency_penalty,
            presence_penalty: self.presence_penalty,
        };

        let stop_sequences = self.stop.map(|s| match s {
            OpenAIStop::Single(s) => vec![s],
            OpenAIStop::Multiple(vs) => vs,
        });

        let output_type = self
            .response_format
            .and_then(|f| f.r#type)
            .map(|t| match t.as_str() {
                "json_object" | "json_schema" => "json".to_owned(),
                other => other.to_owned(),
            });

        let mut messages: Vec<GenAiInputMessage> = Vec::new();
        let mut system_parts: Vec<GenAiPart> = Vec::new();
        for msg in self.messages {
            classify_message(msg, &mut messages, &mut system_parts, &mut errors);
        }

        let tool_definitions = self
            .tools
            .map(|tools| convert_tools(tools, &mut errors))
            .filter(|t| !t.is_empty());

        let parts = RequestParts {
            model: self.model,
            messages: Some(messages).filter(|m| !m.is_empty()),
            system_instructions: Some(system_parts).filter(|p| !p.is_empty()),
            tool_definitions,
            sampling,
            stream: self.stream,
            seed: self.seed,
            stop_sequences,
            // Per spec: only set when value is in the request and != 1.
            choice_count: self.n.filter(|&n| n != 1),
            output_type,
            // The OpenAI request mirror doesn't yet model `tool_choice`,
            // `metadata.user`, or `reasoning`; left as None until those
            // fields are added.
            tool_choice: None,
            request_metadata: None,
            reasoning: None,
        };

        Loose {
            value: parts,
            errors,
        }
    }
}

// =============================================================================
// Helpers
// =============================================================================

/// Route a single message into either `system_instructions` (for
/// `system`/`developer` roles) or `messages` (everything else).
fn classify_message(
    msg: OpenAIMessage,
    messages: &mut Vec<GenAiInputMessage>,
    system_parts: &mut Vec<GenAiPart>,
    errors: &mut Vec<ParseError>,
) {
    let role_opt = msg.role.as_deref();
    match role_opt.unwrap_or("") {
        "system" | "developer" => {
            if let Some(content) = msg.content {
                content_to_parts(content, system_parts, errors);
            }
        }
        "tool" => {
            // Tool result: synthesize a single ToolCallResponse part.
            // OpenAI's tool messages have `content` as the response value
            // and `tool_call_id` as the matching call id.
            let response = msg.content.map(content_to_value).unwrap_or(Value::Null);
            messages.push(GenAiInputMessage {
                role: GenAiKnownRole::Tool.into(),
                parts: vec![GenAiPart::ToolCallResponse {
                    id: msg.tool_call_id,
                    response,
                }],
                name: msg.name,
            });
        }
        _ => {
            let role = role_to_genai(role_opt, GenAiKnownRole::User, errors);
            let mut parts: Vec<GenAiPart> = Vec::new();
            if let Some(content) = msg.content {
                content_to_parts(content, &mut parts, errors);
            }
            if let Some(tool_calls) = msg.tool_calls {
                for tc in tool_calls {
                    parts.push(convert_tool_call(tc, errors));
                }
            }
            messages.push(GenAiInputMessage {
                role,
                parts,
                name: msg.name,
            });
        }
    }
}

/// Append converted parts to `out`. Single-string content becomes one
/// `Text` part; array content becomes one part per entry.
fn content_to_parts(
    content: OpenAIMessageContent,
    out: &mut Vec<GenAiPart>,
    errors: &mut Vec<ParseError>,
) {
    match content {
        OpenAIMessageContent::Text(s) => out.push(GenAiPart::Text { content: s }),
        OpenAIMessageContent::Parts(parts) => {
            for part in parts {
                out.push(convert_content_part(part, errors));
            }
        }
    }
}

/// Reduce `content` to a single JSON `Value` for use as a tool-call
/// response. Strings stay strings; arrays serialize as JSON arrays.
fn content_to_value(content: OpenAIMessageContent) -> Value {
    match content {
        OpenAIMessageContent::Text(s) => Value::String(s),
        OpenAIMessageContent::Parts(parts) => {
            let arr = parts
                .into_iter()
                .map(|p| {
                    let mut obj = p.extra;
                    if let Some(t) = p.r#type {
                        obj.insert("type".to_owned(), Value::String(t));
                    }
                    Value::Object(obj)
                })
                .collect();
            Value::Array(arr)
        }
    }
}

fn convert_content_part(part: OpenAIContentPart, errors: &mut Vec<ParseError>) -> GenAiPart {
    let type_str = part.r#type.as_deref().unwrap_or("");
    match type_str {
        "text" => GenAiPart::Text {
            content: part
                .extra
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        },
        "image_url" => {
            let uri = part
                .extra
                .get("image_url")
                .and_then(|v| v.get("url"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            GenAiPart::Uri {
                modality: nanogateway_genai_types::GenAiKnownModality::Image.into(),
                mime_type: None,
                uri,
            }
        }
        other => {
            errors.push(ParseError::with_context(
                ParseErrorKind::UnknownContentBlock,
                other.to_owned(),
            ));
            // Preserve the original shape (including the `type` tag) so
            // downstream consumers can inspect it.
            let mut obj = part.extra;
            if !type_str.is_empty() {
                obj.insert("type".to_owned(), Value::String(type_str.to_owned()));
            }
            GenAiPart::NanogatewayUnknown {
                content: Value::Object(obj),
            }
        }
    }
}

fn convert_tool_call(tc: OpenAIToolCall, errors: &mut Vec<ParseError>) -> GenAiPart {
    let (name, arguments_str) = tc
        .function
        .map(|f| (f.name.unwrap_or_default(), f.arguments))
        .unwrap_or_default();
    let arguments = match arguments_str.as_deref() {
        None | Some("") => Value::Null,
        Some(s) => match serde_json::from_str::<Value>(s) {
            Ok(v) => v,
            Err(_) => {
                errors.push(ParseError::with_context(
                    ParseErrorKind::ToolCallArgumentsNotJson,
                    s.to_owned(),
                ));
                Value::String(s.to_owned())
            }
        },
    };
    GenAiPart::ToolCall {
        id: tc.id,
        name,
        arguments,
    }
}

fn convert_tools(tools: Vec<OpenAITool>, errors: &mut Vec<ParseError>) -> Vec<GenAiToolDefinition> {
    tools
        .into_iter()
        .filter_map(|t| match t.r#type.as_deref() {
            Some("function") | None => t.function.map(|f| GenAiToolDefinition::Function {
                name: f.name.unwrap_or_default(),
                description: f.description,
                parameters: f.parameters,
            }),
            Some(other) => {
                errors.push(ParseError::with_context(
                    ParseErrorKind::UnknownContentBlock,
                    format!("unrecognized tool type `{other}`"),
                ));
                None
            }
        })
        .collect()
}

fn role_to_genai(
    role: Option<&str>,
    default: GenAiKnownRole,
    errors: &mut Vec<ParseError>,
) -> GenAiRole {
    match role {
        Some("user") => GenAiKnownRole::User.into(),
        Some("assistant") => GenAiKnownRole::Assistant.into(),
        Some("tool") => GenAiKnownRole::Tool.into(),
        Some("system") => GenAiKnownRole::System.into(),
        None | Some("") => {
            errors.push(ParseError::kind(ParseErrorKind::MissingRequiredField));
            default.into()
        }
        Some(other) => {
            errors.push(ParseError::with_context(
                ParseErrorKind::UnknownRole,
                other.to_owned(),
            ));
            GenAiRole::Custom(other.to_owned())
        }
    }
}

/// Convenience for proxy.rs: parse bytes → mirror → RequestParts in one call.
/// Composes the two stages via `Loose::and_then`.
pub fn parse_request(bytes: &[u8]) -> Loose<RequestParts> {
    OpenAIChatCompletionsRequest::loose_parse(bytes).and_then(IntoGenAi::into_gen_ai)
}

// =============================================================================
// Response parser
// =============================================================================

impl IntoGenAi<ResponseParts> for OpenAIChatCompletionsResponse {
    fn into_gen_ai(self) -> Loose<ResponseParts> {
        let mut errors = Vec::new();

        let usage = self
            .usage
            .map(|u| TokenUsage {
                input: u.prompt_tokens,
                output: u.completion_tokens,
                cache_creation: None, // not separately reported by OpenAI
                cache_read: u.prompt_tokens_details.and_then(|d| d.cached_tokens),
            })
            .unwrap_or_default();

        let mut messages = Vec::new();
        let mut finish_reasons = Vec::new();

        for choice in self.choices {
            let finish_reason = match choice.finish_reason.as_deref() {
                Some(s) => finish_reason_to_genai(s, &mut errors),
                None => {
                    // Mirror the missing-role handling: surface a parse signal
                    // rather than fabricating a benign `Stop`. The default
                    // remains `Stop` so the field stays populated.
                    errors.push(ParseError::kind(ParseErrorKind::MissingRequiredField));
                    GenAiKnownFinishReason::Stop.into()
                }
            };
            finish_reasons.push(finish_reason.clone());

            if let Some(msg) = choice.message {
                let role =
                    role_to_genai(msg.role.as_deref(), GenAiKnownRole::Assistant, &mut errors);
                let mut parts: Vec<GenAiPart> = Vec::new();
                if let Some(content) = msg.content {
                    content_to_parts(content, &mut parts, &mut errors);
                }
                if let Some(tool_calls) = msg.tool_calls {
                    for tc in tool_calls {
                        parts.push(convert_tool_call(tc, &mut errors));
                    }
                }
                messages.push(GenAiOutputMessage {
                    role,
                    parts,
                    finish_reason,
                    name: None,
                });
            }
        }

        let parts = ResponseParts {
            messages: Some(messages).filter(|m| !m.is_empty()),
            response_id: self.id,
            response_model: self.model,
            finish_reasons: Some(finish_reasons).filter(|f| !f.is_empty()),
            usage,
        };

        Loose {
            value: parts,
            errors,
        }
    }
}

/// Two-stage response parse, for the dispatcher in `parsers/mod.rs`.
pub fn parse_response(bytes: &[u8]) -> Loose<ResponseParts> {
    OpenAIChatCompletionsResponse::loose_parse(bytes).and_then(IntoGenAi::into_gen_ai)
}

// =============================================================================
// Streaming response — SSE → chunks → aggregated response → ResponseParts
// =============================================================================

/// Wrapper holding a parsed sequence of `chat.completion.chunk` events.
/// Stage 1 (`LooseParseFromBytes`) tokenizes the SSE buffer and JSON-parses
/// each `data:` payload. Stage 2 (`IntoGenAi<ResponseParts>`) aggregates
/// the chunks (per-choice content concat + per-tool-call argument concat)
/// then maps via the existing non-streaming `IntoGenAi` impl.
#[derive(Debug, Default)]
pub struct OpenAIChatCompletionsStream {
    pub chunks: Vec<OpenAIChatCompletionChunk>,
    /// Errors collected from individual `data:` payloads that failed to
    /// JSON-parse. We don't fail the whole parse — partial streams are
    /// recoverable (e.g. a client disconnect mid-event).
    pub stage1_errors: Vec<ParseError>,
}

impl LooseParseFromBytes for OpenAIChatCompletionsStream {
    fn loose_parse(bytes: &[u8]) -> Loose<Self> {
        let events = sse::parse_events(bytes);
        let mut chunks = Vec::new();
        let mut errors = Vec::new();

        for event in events {
            // OpenAI signals end-of-stream with `data: [DONE]`. Skip it
            // silently — it's not JSON.
            if event.data == "[DONE]" {
                continue;
            }
            // Some SSE bodies include keep-alive comments only; the
            // tokenizer skips comment lines, so empty `data` here means a
            // genuinely empty payload — skip it too.
            if event.data.is_empty() {
                continue;
            }
            match serde_json::from_str::<OpenAIChatCompletionChunk>(&event.data) {
                Ok(chunk) => chunks.push(chunk),
                Err(e) => errors.push(ParseError::with_context(
                    ParseErrorKind::InvalidJson,
                    format!("openai chat completions chunk: {e}"),
                )),
            }
        }

        Loose {
            value: Self {
                chunks,
                stage1_errors: errors,
            },
            errors: Vec::new(),
        }
    }
}

impl IntoGenAi<ResponseParts> for OpenAIChatCompletionsStream {
    fn into_gen_ai(self) -> Loose<ResponseParts> {
        let stage1_errors = self.stage1_errors;
        let aggregated = aggregate_chunks(self.chunks);
        let mut downstream = aggregated.into_gen_ai();
        // Prepend stage-1 errors so failure-attribution preserves order.
        let mut errors = stage1_errors;
        errors.append(&mut downstream.errors);
        Loose {
            value: downstream.value,
            errors,
        }
    }
}

/// Two-stage streaming-response parse, for the dispatcher.
pub fn parse_streaming_response(bytes: &[u8]) -> Loose<ResponseParts> {
    OpenAIChatCompletionsStream::loose_parse(bytes).and_then(IntoGenAi::into_gen_ai)
}

/// Per-choice accumulator built up across delta chunks.
#[derive(Debug, Default)]
struct ChoiceAcc {
    role: Option<String>,
    content: String,
    /// Whether any chunk carried `delta.content` (even `""`). Distinguishes
    /// "no content streamed" from "empty content streamed" so an empty
    /// completion still surfaces a `Text("")` part, matching the
    /// non-streaming parser.
    content_seen: bool,
    /// Tool calls keyed by `index` per OpenAI's streaming convention
    /// (each chunk references a tool call by index; the index is stable).
    tool_calls: BTreeMap<u32, ToolCallAcc>,
    /// Refusal text streams in pieces just like `content` — concat across
    /// chunks.
    refusal: String,
    /// Same role as `content_seen` for refusals.
    refusal_seen: bool,
    finish_reason: Option<String>,
}

#[derive(Debug, Default)]
struct ToolCallAcc {
    id: Option<String>,
    type_: Option<String>,
    name: Option<String>,
    arguments: String,
}

/// Aggregate a sequence of `chat.completion.chunk` events into a
/// fully-formed `OpenAIChatCompletionsResponse`. Reusing the response type
/// means the existing `IntoGenAi<ResponseParts>` impl handles the actual
/// OTel mapping — keeps the wire-shape↔OTel logic in one place.
fn aggregate_chunks(chunks: Vec<OpenAIChatCompletionChunk>) -> OpenAIChatCompletionsResponse {
    let mut id = None;
    let mut model = None;
    let mut created = None;
    let mut usage: Option<OpenAIUsage> = None;
    let mut choices: BTreeMap<u32, ChoiceAcc> = BTreeMap::new();

    for chunk in chunks {
        if id.is_none() {
            id = chunk.id;
        }
        if model.is_none() {
            model = chunk.model;
        }
        if created.is_none() {
            created = chunk.created;
        }
        // Usage typically arrives only on the final chunk (and only if the
        // caller passed `stream_options.include_usage = true`). Last-write
        // wins in case the wire shape changes.
        if chunk.usage.is_some() {
            usage = chunk.usage;
        }

        for chunk_choice in chunk.choices {
            let idx = chunk_choice.index.unwrap_or(0);
            let acc = choices.entry(idx).or_default();
            if let Some(delta) = chunk_choice.delta {
                if let Some(role) = delta.role {
                    acc.role = Some(role);
                }
                if let Some(content) = delta.content {
                    acc.content.push_str(&content);
                    acc.content_seen = true;
                }
                if let Some(refusal) = delta.refusal {
                    acc.refusal.push_str(&refusal);
                    acc.refusal_seen = true;
                }
                if let Some(tool_calls) = delta.tool_calls {
                    for tc in tool_calls {
                        let tc_idx = tc.index.unwrap_or(0);
                        let tc_acc = acc.tool_calls.entry(tc_idx).or_default();
                        if let Some(id) = tc.id {
                            tc_acc.id = Some(id);
                        }
                        if let Some(t) = tc.r#type {
                            tc_acc.type_ = Some(t);
                        }
                        if let Some(f) = tc.function {
                            if let Some(name) = f.name {
                                tc_acc.name = Some(name);
                            }
                            if let Some(args) = f.arguments {
                                tc_acc.arguments.push_str(&args);
                            }
                        }
                    }
                }
            }
            if let Some(fr) = chunk_choice.finish_reason {
                acc.finish_reason = Some(fr);
            }
        }
    }

    let response_choices = choices
        .into_iter()
        .map(|(idx, acc)| {
            let content = if acc.content_seen {
                Some(OpenAIMessageContent::Text(acc.content))
            } else {
                None
            };
            let tool_calls = if acc.tool_calls.is_empty() {
                None
            } else {
                Some(
                    acc.tool_calls
                        .into_values()
                        .map(|tc_acc| OpenAIToolCall {
                            id: tc_acc.id,
                            r#type: tc_acc.type_,
                            function: Some(OpenAIToolCallFunction {
                                name: tc_acc.name,
                                arguments: if tc_acc.arguments.is_empty() {
                                    None
                                } else {
                                    Some(tc_acc.arguments)
                                },
                            }),
                        })
                        .collect(),
                )
            };
            let refusal = if acc.refusal_seen {
                Some(acc.refusal)
            } else {
                None
            };
            OpenAIChoice {
                index: Some(idx),
                finish_reason: acc.finish_reason,
                message: Some(OpenAIChoiceMessage {
                    role: acc.role,
                    content,
                    tool_calls,
                    refusal,
                }),
            }
        })
        .collect();

    OpenAIChatCompletionsResponse {
        id,
        object: Some("chat.completion".to_owned()),
        created,
        model,
        choices: response_choices,
        usage,
        system_fingerprint: None,
    }
}

/// Map OpenAI's `finish_reason` strings to the OTel-blessed enum.
fn finish_reason_to_genai(s: &str, errors: &mut Vec<ParseError>) -> GenAiFinishReason {
    match s {
        "stop" => GenAiKnownFinishReason::Stop.into(),
        "length" => GenAiKnownFinishReason::Length.into(),
        "content_filter" => GenAiKnownFinishReason::ContentFilter.into(),
        // OpenAI also emits "function_call" for legacy function-calling
        // responses; treat as `tool_call` per intent.
        "tool_calls" | "function_call" => GenAiKnownFinishReason::ToolCall.into(),
        other => {
            errors.push(ParseError::with_context(
                ParseErrorKind::UnknownFinishReason,
                other.to_owned(),
            ));
            GenAiFinishReason::Custom(other.to_owned())
        }
    }
}

// Suppress an "unused import" when only the re-export is used.
#[allow(dead_code)]
fn _import_anchor_for_json_macro() -> Value {
    json!(null)
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use nanogateway_genai_types::{GenAiKnownRole, GenAiPart, GenAiRole};

    // ---- Stage 1: byte-level (LooseParseFromBytes) -----------------------

    #[test]
    fn stage1_minimal_request_parses() {
        let bytes = br#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}]}"#;
        let loose = OpenAIChatCompletionsRequest::loose_parse(bytes);
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        assert_eq!(loose.value.model.as_deref(), Some("gpt-4o"));
        assert_eq!(loose.value.messages.len(), 1);
    }

    #[test]
    fn stage1_unknown_fields_are_ignored() {
        let bytes = br#"{
            "model":"gpt-4o",
            "messages":[],
            "logprobs": true,
            "user": "u-1",
            "service_tier": "default"
        }"#;
        let loose = OpenAIChatCompletionsRequest::loose_parse(bytes);
        assert!(loose.is_ok());
        assert_eq!(loose.value.model.as_deref(), Some("gpt-4o"));
    }

    #[test]
    fn stage1_invalid_json_yields_default_with_error() {
        let loose = OpenAIChatCompletionsRequest::loose_parse(b"not json at all");
        assert!(!loose.is_ok());
        assert_eq!(loose.errors.len(), 1);
        assert_eq!(loose.errors[0].kind, ParseErrorKind::InvalidJson);
        // Default value: empty messages, no model.
        assert!(loose.value.model.is_none());
        assert!(loose.value.messages.is_empty());
    }

    #[test]
    fn stage1_empty_body_invalid_json() {
        let loose = OpenAIChatCompletionsRequest::loose_parse(b"");
        assert_eq!(loose.errors[0].kind, ParseErrorKind::InvalidJson);
    }

    #[test]
    fn stage1_valid_json_wrong_shape_is_unexpected_shape() {
        // `messages` must be an array, `stop` is a string|string[] untagged
        // enum, `temperature` is f64. Each of these is valid JSON but the
        // wrong shape — they should be reported as UnexpectedShape, not
        // InvalidJson, so parse telemetry can tell schema drift apart from
        // genuinely malformed payloads.
        for body in [
            br#"{"messages":42}"#.as_slice(),
            br#"{"stop":42}"#.as_slice(),
            br#"{"temperature":"hot"}"#.as_slice(),
        ] {
            let loose = OpenAIChatCompletionsRequest::loose_parse(body);
            assert_eq!(loose.errors.len(), 1, "body: {body:?}");
            assert_eq!(
                loose.errors[0].kind,
                ParseErrorKind::UnexpectedShape,
                "body: {body:?}"
            );
        }
    }

    #[test]
    fn stage1_content_can_be_string_or_array() {
        let bytes = br#"{
            "messages":[
                {"role":"user","content":"plain text"},
                {"role":"user","content":[{"type":"text","text":"part 1"}]}
            ]
        }"#;
        let loose = OpenAIChatCompletionsRequest::loose_parse(bytes);
        assert!(loose.is_ok());
        assert_eq!(loose.value.messages.len(), 2);
    }

    // ---- Stage 2: typed mapping (IntoGenAi) ------------------------------

    fn req(text: &str) -> OpenAIChatCompletionsRequest {
        OpenAIChatCompletionsRequest {
            messages: vec![OpenAIMessage {
                role: Some("user".into()),
                content: Some(OpenAIMessageContent::Text(text.into())),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn stage2_minimal_user_message() {
        let loose = req("hi").into_gen_ai();
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let msgs = loose.value.messages.expect("messages");
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].role, GenAiKnownRole::User.into());
        assert_eq!(msgs[0].parts.len(), 1);
        assert_eq!(
            msgs[0].parts[0],
            GenAiPart::Text {
                content: "hi".into()
            }
        );
    }

    #[test]
    fn stage2_system_message_goes_to_system_instructions() {
        let mut request = req("user msg");
        request.messages.insert(
            0,
            OpenAIMessage {
                role: Some("system".into()),
                content: Some(OpenAIMessageContent::Text("be helpful".into())),
                ..Default::default()
            },
        );
        let loose = request.into_gen_ai();
        let sys = loose
            .value
            .system_instructions
            .expect("system_instructions");
        assert_eq!(sys.len(), 1);
        assert_eq!(
            sys[0],
            GenAiPart::Text {
                content: "be helpful".into()
            }
        );
        // user message stays in messages
        let msgs = loose.value.messages.expect("messages");
        assert_eq!(msgs.len(), 1);
    }

    #[test]
    fn stage2_developer_role_routes_to_system_instructions() {
        let request = OpenAIChatCompletionsRequest {
            messages: vec![OpenAIMessage {
                role: Some("developer".into()),
                content: Some(OpenAIMessageContent::Text("dev guidance".into())),
                ..Default::default()
            }],
            ..Default::default()
        };
        let loose = request.into_gen_ai();
        assert_eq!(loose.value.system_instructions.unwrap().len(), 1);
        assert!(loose.value.messages.is_none());
    }

    #[test]
    fn stage2_assistant_tool_call_is_parsed() {
        let request = OpenAIChatCompletionsRequest {
            messages: vec![OpenAIMessage {
                role: Some("assistant".into()),
                tool_calls: Some(vec![OpenAIToolCall {
                    id: Some("call_1".into()),
                    r#type: Some("function".into()),
                    function: Some(OpenAIToolCallFunction {
                        name: Some("get_weather".into()),
                        arguments: Some(r#"{"city":"Paris"}"#.into()),
                    }),
                }]),
                ..Default::default()
            }],
            ..Default::default()
        };
        let loose = request.into_gen_ai();
        let msgs = loose.value.messages.unwrap();
        assert_eq!(msgs[0].role, GenAiKnownRole::Assistant.into());
        match &msgs[0].parts[0] {
            GenAiPart::ToolCall {
                id,
                name,
                arguments,
            } => {
                assert_eq!(id.as_deref(), Some("call_1"));
                assert_eq!(name, "get_weather");
                assert_eq!(arguments, &json!({"city":"Paris"}));
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }
    }

    #[test]
    fn stage2_tool_call_arguments_not_json_falls_through_as_string() {
        let request = OpenAIChatCompletionsRequest {
            messages: vec![OpenAIMessage {
                role: Some("assistant".into()),
                tool_calls: Some(vec![OpenAIToolCall {
                    id: None,
                    r#type: Some("function".into()),
                    function: Some(OpenAIToolCallFunction {
                        name: Some("f".into()),
                        arguments: Some("not-json {".into()),
                    }),
                }]),
                ..Default::default()
            }],
            ..Default::default()
        };
        let loose = request.into_gen_ai();
        assert_eq!(loose.errors.len(), 1);
        assert_eq!(
            loose.errors[0].kind,
            ParseErrorKind::ToolCallArgumentsNotJson
        );
        match &loose.value.messages.unwrap()[0].parts[0] {
            GenAiPart::ToolCall { arguments, .. } => {
                assert_eq!(arguments, &Value::String("not-json {".into()));
            }
            _ => panic!("expected ToolCall"),
        }
    }

    #[test]
    fn stage2_tool_message_becomes_tool_call_response() {
        let request = OpenAIChatCompletionsRequest {
            messages: vec![OpenAIMessage {
                role: Some("tool".into()),
                tool_call_id: Some("call_1".into()),
                content: Some(OpenAIMessageContent::Text("57°F".into())),
                ..Default::default()
            }],
            ..Default::default()
        };
        let loose = request.into_gen_ai();
        let msgs = loose.value.messages.unwrap();
        assert_eq!(msgs[0].role, GenAiKnownRole::Tool.into());
        match &msgs[0].parts[0] {
            GenAiPart::ToolCallResponse { id, response } => {
                assert_eq!(id.as_deref(), Some("call_1"));
                assert_eq!(response, &Value::String("57°F".into()));
            }
            other => panic!("expected ToolCallResponse, got {other:?}"),
        }
    }

    #[test]
    fn stage2_image_url_part_maps_to_uri() {
        let mut extra = serde_json::Map::new();
        extra.insert(
            "image_url".to_owned(),
            json!({"url":"https://example.com/cat.png", "detail":"auto"}),
        );
        let request = OpenAIChatCompletionsRequest {
            messages: vec![OpenAIMessage {
                role: Some("user".into()),
                content: Some(OpenAIMessageContent::Parts(vec![OpenAIContentPart {
                    r#type: Some("image_url".into()),
                    extra,
                }])),
                ..Default::default()
            }],
            ..Default::default()
        };
        let loose = request.into_gen_ai();
        match &loose.value.messages.unwrap()[0].parts[0] {
            GenAiPart::Uri { modality, uri, .. } => {
                assert_eq!(uri, "https://example.com/cat.png");
                assert!(matches!(
                    modality,
                    nanogateway_genai_types::GenAiModality::Known(
                        nanogateway_genai_types::GenAiKnownModality::Image
                    )
                ));
            }
            other => panic!("expected Uri, got {other:?}"),
        }
    }

    #[test]
    fn stage2_unknown_content_part_falls_through_with_error() {
        let mut extra = serde_json::Map::new();
        extra.insert(
            "input_audio".to_owned(),
            json!({"data":"...", "format":"mp3"}),
        );
        let request = OpenAIChatCompletionsRequest {
            messages: vec![OpenAIMessage {
                role: Some("user".into()),
                content: Some(OpenAIMessageContent::Parts(vec![OpenAIContentPart {
                    r#type: Some("input_audio".into()),
                    extra,
                }])),
                ..Default::default()
            }],
            ..Default::default()
        };
        let loose = request.into_gen_ai();
        assert_eq!(loose.errors.len(), 1);
        assert_eq!(loose.errors[0].kind, ParseErrorKind::UnknownContentBlock);
        match &loose.value.messages.unwrap()[0].parts[0] {
            GenAiPart::NanogatewayUnknown { content } => {
                assert_eq!(content.get("type").unwrap(), &json!("input_audio"));
            }
            other => panic!("expected NanogatewayUnknown, got {other:?}"),
        }
    }

    #[test]
    fn stage2_unknown_role_uses_custom_with_error() {
        let request = OpenAIChatCompletionsRequest {
            messages: vec![OpenAIMessage {
                role: Some("dispatcher".into()),
                content: Some(OpenAIMessageContent::Text("x".into())),
                ..Default::default()
            }],
            ..Default::default()
        };
        let loose = request.into_gen_ai();
        assert_eq!(loose.errors[0].kind, ParseErrorKind::UnknownRole);
        assert_eq!(
            loose.value.messages.unwrap()[0].role,
            GenAiRole::Custom("dispatcher".into())
        );
    }

    #[test]
    fn stage2_sampling_and_stop_and_response_format() {
        let request = OpenAIChatCompletionsRequest {
            messages: vec![],
            temperature: Some(0.7),
            top_p: Some(0.9),
            max_completion_tokens: Some(256),
            max_tokens: Some(128),
            frequency_penalty: Some(0.1),
            presence_penalty: Some(0.2),
            seed: Some(42),
            n: Some(3),
            stream: Some(true),
            stop: Some(OpenAIStop::Multiple(vec!["A".into(), "B".into()])),
            response_format: Some(OpenAIResponseFormat {
                r#type: Some("json_object".into()),
            }),
            ..Default::default()
        };
        let loose = request.into_gen_ai();
        let r = loose.value;
        assert_eq!(r.sampling.temperature, Some(0.7));
        assert_eq!(r.sampling.top_p, Some(0.9));
        // max_completion_tokens wins over max_tokens
        assert_eq!(r.sampling.max_tokens, Some(256));
        assert_eq!(r.sampling.frequency_penalty, Some(0.1));
        assert_eq!(r.sampling.presence_penalty, Some(0.2));
        assert_eq!(r.seed, Some(42));
        assert_eq!(r.choice_count, Some(3));
        assert_eq!(r.stream, Some(true));
        assert_eq!(
            r.stop_sequences.as_deref(),
            Some(&["A".to_owned(), "B".to_owned()][..])
        );
        assert_eq!(r.output_type.as_deref(), Some("json"));
    }

    #[test]
    fn stage2_n_eq_1_is_omitted_per_spec() {
        let mut request = req("hi");
        request.n = Some(1);
        let loose = request.into_gen_ai();
        assert!(loose.value.choice_count.is_none());
    }

    #[test]
    fn stage2_stop_single_string() {
        let mut request = req("hi");
        request.stop = Some(OpenAIStop::Single("\n\n".into()));
        let loose = request.into_gen_ai();
        assert_eq!(loose.value.stop_sequences.unwrap(), vec!["\n\n".to_owned()]);
    }

    #[test]
    fn stage2_tools_become_function_definitions() {
        let request = OpenAIChatCompletionsRequest {
            messages: vec![],
            tools: Some(vec![OpenAITool {
                r#type: Some("function".into()),
                function: Some(OpenAIFunctionDef {
                    name: Some("get_weather".into()),
                    description: Some("Get the current weather".into()),
                    parameters: Some(json!({"type":"object","properties":{}})),
                }),
            }]),
            ..Default::default()
        };
        let loose = request.into_gen_ai();
        let tools = loose.value.tool_definitions.unwrap();
        assert_eq!(tools.len(), 1);
        match &tools[0] {
            GenAiToolDefinition::Function {
                name,
                description,
                parameters,
            } => {
                assert_eq!(name, "get_weather");
                assert_eq!(description.as_deref(), Some("Get the current weather"));
                assert_eq!(
                    parameters.as_ref().unwrap(),
                    &json!({"type":"object","properties":{}})
                );
            }
            other => panic!("expected Function, got {other:?}"),
        }
    }

    // ---- end-to-end via parse_request ------------------------------------

    #[test]
    fn end_to_end_simple_chat() {
        let bytes = br#"{
            "model": "gpt-4o-2024-08-06",
            "messages": [
                {"role":"system","content":"be terse"},
                {"role":"user","content":"hi"}
            ],
            "temperature": 0.5
        }"#;
        let loose = parse_request(bytes);
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let r = loose.value;
        assert_eq!(r.model.as_deref(), Some("gpt-4o-2024-08-06"));
        assert_eq!(r.system_instructions.unwrap().len(), 1);
        assert_eq!(r.messages.unwrap().len(), 1);
        assert_eq!(r.sampling.temperature, Some(0.5));
    }

    // ---- Response parser -------------------------------------------------

    #[test]
    fn response_minimal() {
        let bytes = br#"{
            "id": "chatcmpl-abc",
            "model": "gpt-4o-2024-08-06",
            "choices": [{
                "index": 0,
                "finish_reason": "stop",
                "message": {"role":"assistant","content":"Hello!"}
            }],
            "usage": {
                "prompt_tokens": 12,
                "completion_tokens": 5,
                "total_tokens": 17
            }
        }"#;
        let loose = parse_response(bytes);
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let r = loose.value;
        assert_eq!(r.response_id.as_deref(), Some("chatcmpl-abc"));
        assert_eq!(r.response_model.as_deref(), Some("gpt-4o-2024-08-06"));
        assert_eq!(r.usage.input, Some(12));
        assert_eq!(r.usage.output, Some(5));
        assert!(r.usage.cache_read.is_none());
        let msgs = r.messages.unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].role, GenAiKnownRole::Assistant.into());
        assert_eq!(msgs[0].finish_reason, GenAiKnownFinishReason::Stop.into());
        assert_eq!(
            msgs[0].parts[0],
            GenAiPart::Text {
                content: "Hello!".into()
            }
        );
        let frs = r.finish_reasons.unwrap();
        assert_eq!(frs, vec![GenAiKnownFinishReason::Stop.into()]);
    }

    #[test]
    fn response_invalid_json_yields_error() {
        let loose = parse_response(b"<not json>");
        assert!(!loose.is_ok());
        assert_eq!(loose.errors[0].kind, ParseErrorKind::InvalidJson);
        assert!(loose.value.response_id.is_none());
    }

    #[test]
    fn response_with_tool_call_finishes_with_tool_call() {
        let bytes = br#"{
            "id": "x",
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "role":"assistant",
                    "content": null,
                    "tool_calls": [{
                        "id":"call_1",
                        "type":"function",
                        "function":{"name":"f","arguments":"{\"a\":1}"}
                    }]
                }
            }]
        }"#;
        let loose = parse_response(bytes);
        let r = loose.value;
        let msg = &r.messages.unwrap()[0];
        assert_eq!(msg.finish_reason, GenAiKnownFinishReason::ToolCall.into());
        match &msg.parts[0] {
            GenAiPart::ToolCall {
                id,
                name,
                arguments,
            } => {
                assert_eq!(id.as_deref(), Some("call_1"));
                assert_eq!(name, "f");
                assert_eq!(arguments, &json!({"a": 1}));
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }
    }

    #[test]
    fn response_missing_finish_reason_records_error() {
        // No `finish_reason` on the choice — must surface a parse error
        // rather than silently substituting `stop`.
        let bytes = br#"{
            "choices":[{"message":{"role":"assistant","content":"hi"}}]
        }"#;
        let loose = parse_response(bytes);
        assert_eq!(loose.errors.len(), 1);
        assert_eq!(loose.errors[0].kind, ParseErrorKind::MissingRequiredField);
        // Default still populated so consumers can render the field.
        assert_eq!(
            loose.value.messages.unwrap()[0].finish_reason,
            GenAiKnownFinishReason::Stop.into()
        );
    }

    #[test]
    fn response_unknown_finish_reason_falls_through() {
        let bytes = br#"{
            "choices":[{"finish_reason":"max_steps","message":{"role":"assistant","content":""}}]
        }"#;
        let loose = parse_response(bytes);
        assert_eq!(loose.errors.len(), 1);
        assert_eq!(loose.errors[0].kind, ParseErrorKind::UnknownFinishReason);
        assert_eq!(
            loose.value.messages.unwrap()[0].finish_reason,
            GenAiFinishReason::Custom("max_steps".into())
        );
    }

    #[test]
    fn response_cache_read_from_prompt_tokens_details() {
        let bytes = br#"{
            "id":"x",
            "choices":[],
            "usage":{
                "prompt_tokens": 100,
                "completion_tokens": 30,
                "total_tokens": 130,
                "prompt_tokens_details": {"cached_tokens": 64}
            }
        }"#;
        let loose = parse_response(bytes);
        let u = &loose.value.usage;
        assert_eq!(u.input, Some(100));
        assert_eq!(u.output, Some(30));
        assert_eq!(u.cache_read, Some(64));
        assert!(u.cache_creation.is_none());
    }

    #[test]
    fn response_multiple_choices_collects_finish_reasons() {
        let bytes = br#"{
            "choices":[
                {"finish_reason":"stop","message":{"role":"assistant","content":"a"}},
                {"finish_reason":"length","message":{"role":"assistant","content":"b"}}
            ]
        }"#;
        let loose = parse_response(bytes);
        let frs = loose.value.finish_reasons.unwrap();
        assert_eq!(
            frs,
            vec![
                GenAiKnownFinishReason::Stop.into(),
                GenAiKnownFinishReason::Length.into()
            ]
        );
        assert_eq!(loose.value.messages.unwrap().len(), 2);
    }

    #[test]
    fn response_assistant_with_array_content_maps_text_parts() {
        let bytes = br#"{
            "choices":[{
                "finish_reason":"stop",
                "message":{
                    "role":"assistant",
                    "content":[{"type":"text","text":"hello"},{"type":"text","text":" world"}]
                }
            }]
        }"#;
        let loose = parse_response(bytes);
        let parts = &loose.value.messages.unwrap()[0].parts;
        assert_eq!(parts.len(), 2);
        assert_eq!(
            parts[0],
            GenAiPart::Text {
                content: "hello".into()
            }
        );
        assert_eq!(
            parts[1],
            GenAiPart::Text {
                content: " world".into()
            }
        );
    }

    #[test]
    fn response_missing_role_defaults_to_assistant() {
        // OpenAI responses always come from the assistant — when the role
        // is absent we surface a MissingRequiredField error but default to
        // Assistant rather than User.
        let bytes = br#"{
            "choices":[{"finish_reason":"stop","message":{"content":"hi"}}]
        }"#;
        let loose = parse_response(bytes);
        assert!(
            loose
                .errors
                .iter()
                .any(|e| e.kind == ParseErrorKind::MissingRequiredField)
        );
        assert_eq!(
            loose.value.messages.unwrap()[0].role,
            GenAiKnownRole::Assistant.into()
        );
    }

    #[test]
    fn response_unknown_role_uses_custom() {
        let bytes = br#"{
            "choices":[{"finish_reason":"stop","message":{"role":"system","content":"x"}}]
        }"#;
        // assistant is the typical role for output, but spec allows any
        // string; "system" is handled as Known::System on the genai side
        // (no error).
        let loose = parse_response(bytes);
        assert!(
            loose.is_ok(),
            "system role should not error: {:?}",
            loose.errors
        );
        assert_eq!(
            loose.value.messages.unwrap()[0].role,
            GenAiKnownRole::System.into()
        );
    }

    // ---- Streaming response parser ---------------------------------------

    fn make_stream(events: &[&str]) -> Vec<u8> {
        let mut s = String::new();
        for ev in events {
            s.push_str("data: ");
            s.push_str(ev);
            s.push_str("\n\n");
        }
        s.into_bytes()
    }

    #[test]
    fn streaming_minimal_text_aggregation() {
        let bytes = make_stream(&[
            r#"{"id":"chatcmpl-x","model":"gpt-4o","choices":[{"index":0,"delta":{"role":"assistant","content":""}}]}"#,
            r#"{"id":"chatcmpl-x","choices":[{"index":0,"delta":{"content":"Hello"}}]}"#,
            r#"{"id":"chatcmpl-x","choices":[{"index":0,"delta":{"content":", world"}}]}"#,
            r#"{"id":"chatcmpl-x","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
            "[DONE]",
        ]);
        let loose = parse_streaming_response(&bytes);
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let r = loose.value;
        assert_eq!(r.response_id.as_deref(), Some("chatcmpl-x"));
        assert_eq!(r.response_model.as_deref(), Some("gpt-4o"));
        let msgs = r.messages.unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].role, GenAiKnownRole::Assistant.into());
        assert_eq!(msgs[0].finish_reason, GenAiKnownFinishReason::Stop.into());
        assert_eq!(
            msgs[0].parts[0],
            GenAiPart::Text {
                content: "Hello, world".into()
            }
        );
    }

    #[test]
    fn streaming_all_empty_content_fragments_yield_empty_text_part() {
        // Every streamed `delta.content` is an empty string. The aggregator
        // must still surface a `Text("")` part so streaming telemetry matches
        // the non-streaming parser, which emits `Text("")` for `content: ""`.
        let stream_bytes = make_stream(&[
            r#"{"id":"x","model":"gpt-4o","choices":[{"index":0,"delta":{"role":"assistant","content":""}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"content":""}}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
            "[DONE]",
        ]);
        let stream_loose = parse_streaming_response(&stream_bytes);
        assert!(stream_loose.is_ok(), "errors: {:?}", stream_loose.errors);
        let stream_msg = &stream_loose.value.messages.as_ref().unwrap()[0];
        assert_eq!(stream_msg.parts.len(), 1);
        assert_eq!(
            stream_msg.parts[0],
            GenAiPart::Text {
                content: String::new()
            }
        );

        // Cross-check parity with the non-streaming parser given an empty
        // `content` string — both telemetry paths should produce the same
        // single `Text("")` part.
        let non_streaming_bytes = br#"{
            "id":"x",
            "model":"gpt-4o",
            "choices":[{
                "index":0,
                "finish_reason":"stop",
                "message":{"role":"assistant","content":""}
            }]
        }"#;
        let non_streaming_loose = parse_response(non_streaming_bytes);
        assert!(
            non_streaming_loose.is_ok(),
            "errors: {:?}",
            non_streaming_loose.errors
        );
        let non_streaming_msg = &non_streaming_loose.value.messages.as_ref().unwrap()[0];
        assert_eq!(non_streaming_msg.parts, stream_msg.parts);
    }

    #[test]
    fn streaming_no_content_delta_yields_no_text_part() {
        // No chunk carries `delta.content` at all (only role + tool/finish
        // chunks). The aggregator must NOT fabricate an empty Text part —
        // distinguishing "no content streamed" from "empty content streamed".
        let bytes = make_stream(&[
            r#"{"id":"x","choices":[{"index":0,"delta":{"role":"assistant"}}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
            "[DONE]",
        ]);
        let loose = parse_streaming_response(&bytes);
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let msg = &loose.value.messages.unwrap()[0];
        assert!(msg.parts.is_empty(), "unexpected parts: {:?}", msg.parts);
    }

    #[test]
    fn streaming_done_sentinel_skipped() {
        let bytes = b"data: [DONE]\n\n";
        let loose = parse_streaming_response(bytes);
        assert!(loose.is_ok());
        assert!(loose.value.messages.is_none());
    }

    #[test]
    fn streaming_tool_call_arguments_concatenate_across_chunks() {
        let bytes = make_stream(&[
            r#"{"id":"x","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"get_weather","arguments":""}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"city\":"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"Paris\"}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            "[DONE]",
        ]);
        let loose = parse_streaming_response(&bytes);
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let msg = &loose.value.messages.unwrap()[0];
        assert_eq!(msg.finish_reason, GenAiKnownFinishReason::ToolCall.into());
        match &msg.parts[0] {
            GenAiPart::ToolCall {
                id,
                name,
                arguments,
            } => {
                assert_eq!(id.as_deref(), Some("call_1"));
                assert_eq!(name, "get_weather");
                assert_eq!(arguments, &json!({"city": "Paris"}));
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }
    }

    #[test]
    fn streaming_usage_in_final_chunk() {
        let bytes = make_stream(&[
            r#"{"id":"x","model":"gpt-4o","choices":[{"index":0,"delta":{"role":"assistant","content":"hi"}}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12}}"#,
            "[DONE]",
        ]);
        let loose = parse_streaming_response(&bytes);
        assert_eq!(loose.value.usage.input, Some(10));
        assert_eq!(loose.value.usage.output, Some(2));
    }

    #[test]
    fn streaming_invalid_chunk_json_doesnt_break_remainder() {
        let bytes = make_stream(&[
            r#"{"choices":[{"index":0,"delta":{"role":"assistant","content":"a"}}]}"#,
            r#"{ malformed garbage "#,
            r#"{"choices":[{"index":0,"delta":{"content":"b"},"finish_reason":"stop"}]}"#,
            "[DONE]",
        ]);
        let loose = parse_streaming_response(&bytes);
        assert_eq!(loose.errors.len(), 1);
        assert_eq!(loose.errors[0].kind, ParseErrorKind::InvalidJson);
        let parts = &loose.value.messages.unwrap()[0].parts;
        assert_eq!(
            parts[0],
            GenAiPart::Text {
                content: "ab".into()
            }
        );
    }

    #[test]
    fn streaming_empty_buffer_yields_empty_loose() {
        let loose = parse_streaming_response(b"");
        assert!(loose.is_ok());
        assert!(loose.value.messages.is_none());
    }

    #[test]
    fn streaming_two_choices_aggregate_independently() {
        let bytes = make_stream(&[
            r#"{"id":"x","choices":[{"index":0,"delta":{"role":"assistant","content":"A"}}]}"#,
            r#"{"choices":[{"index":1,"delta":{"role":"assistant","content":"B"}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"content":"-end"},"finish_reason":"stop"}]}"#,
            r#"{"choices":[{"index":1,"delta":{},"finish_reason":"length"}]}"#,
            "[DONE]",
        ]);
        let loose = parse_streaming_response(&bytes);
        let msgs = loose.value.messages.unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(
            msgs[0].parts[0],
            GenAiPart::Text {
                content: "A-end".into()
            }
        );
        assert_eq!(
            msgs[1].parts[0],
            GenAiPart::Text {
                content: "B".into()
            }
        );
        assert_eq!(msgs[0].finish_reason, GenAiKnownFinishReason::Stop.into());
        assert_eq!(msgs[1].finish_reason, GenAiKnownFinishReason::Length.into());
        let frs = loose.value.finish_reasons.unwrap();
        assert_eq!(frs.len(), 2);
    }

    #[test]
    fn streaming_refusal_concatenates_across_chunks() {
        // OpenAI streams refusals in pieces just like content. The aggregator
        // must concat the refusal string and surface it on the aggregated
        // response so the existing response-mapping logic can act on it.
        let bytes = make_stream(&[
            r#"{"id":"x","choices":[{"index":0,"delta":{"role":"assistant","refusal":"I can't"}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"refusal":" help with that."}}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"content_filter"}]}"#,
            "[DONE]",
        ]);
        let stream = OpenAIChatCompletionsStream::loose_parse(&bytes);
        let aggregated = aggregate_chunks(stream.value.chunks);
        let msg = aggregated.choices[0]
            .message
            .as_ref()
            .expect("message present");
        assert_eq!(msg.refusal.as_deref(), Some("I can't help with that."));
    }

    #[test]
    fn streaming_partial_buffer_no_done_still_aggregates() {
        // Simulates a client disconnect mid-stream — the aggregator still
        // emits whatever it has. Final finish_reason missing → defaults to
        // Stop on the GenAi side.
        let bytes = make_stream(&[
            r#"{"id":"x","model":"gpt-4o","choices":[{"index":0,"delta":{"role":"assistant","content":"hello"}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"content":" world"}}]}"#,
        ]);
        let loose = parse_streaming_response(&bytes);
        let msg = &loose.value.messages.unwrap()[0];
        assert_eq!(
            msg.parts[0],
            GenAiPart::Text {
                content: "hello world".into()
            }
        );
        assert_eq!(msg.finish_reason, GenAiKnownFinishReason::Stop.into());
    }

    // ---- Streaming aggregation edge cases (tool calls, write-precedence) -

    #[test]
    fn streaming_two_tool_calls_in_same_choice_interleaved() {
        // Two distinct tool calls on choice 0, distinguished by tool-call
        // `index`. Chunks for each tool call are interleaved; the
        // accumulator keys by index so the merged tool calls come out in
        // index order regardless of arrival order.
        let bytes = make_stream(&[
            r#"{"id":"x","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"f1","arguments":""}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"id":"call_b","type":"function","function":{"name":"f2","arguments":""}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"a\":1}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"function":{"arguments":"{\"b\":2}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            "[DONE]",
        ]);
        let loose = parse_streaming_response(&bytes);
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let parts = &loose.value.messages.unwrap()[0].parts;
        assert_eq!(parts.len(), 2);
        match &parts[0] {
            GenAiPart::ToolCall {
                id,
                name,
                arguments,
            } => {
                assert_eq!(id.as_deref(), Some("call_a"));
                assert_eq!(name, "f1");
                assert_eq!(arguments, &json!({"a": 1}));
            }
            other => panic!("expected ToolCall at parts[0], got {other:?}"),
        }
        match &parts[1] {
            GenAiPart::ToolCall {
                id,
                name,
                arguments,
            } => {
                assert_eq!(id.as_deref(), Some("call_b"));
                assert_eq!(name, "f2");
                assert_eq!(arguments, &json!({"b": 2}));
            }
            other => panic!("expected ToolCall at parts[1], got {other:?}"),
        }
    }

    #[test]
    fn streaming_tool_call_id_then_args_split_across_chunks() {
        // Real-world OpenAI stream: id+type+name arrive in the opening
        // chunk, then arguments stream piecemeal in chunks that omit
        // id/name. The accumulator must merge fields from any chunk that
        // shares the tool-call index.
        let bytes = make_stream(&[
            r#"{"id":"x","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"call_z","type":"function","function":{"name":"do_thing"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"k\":"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"v\"}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            "[DONE]",
        ]);
        let loose = parse_streaming_response(&bytes);
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        match &loose.value.messages.unwrap()[0].parts[0] {
            GenAiPart::ToolCall {
                id,
                name,
                arguments,
            } => {
                assert_eq!(id.as_deref(), Some("call_z"));
                assert_eq!(name, "do_thing");
                assert_eq!(arguments, &json!({"k": "v"}));
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }
    }

    #[test]
    fn streaming_tool_call_missing_index_defaults_to_zero() {
        // Some providers omit the per-tool-call `index` field when only one
        // tool call is in flight. The aggregator falls back to 0, so
        // chunks without an index merge with chunks at index 0.
        let bytes = make_stream(&[
            r#"{"id":"x","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"id":"call_q","type":"function","function":{"name":"f","arguments":""}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"function":{"arguments":"{\"x\":1}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            "[DONE]",
        ]);
        let loose = parse_streaming_response(&bytes);
        let parts = &loose.value.messages.unwrap()[0].parts;
        assert_eq!(parts.len(), 1);
        match &parts[0] {
            GenAiPart::ToolCall { id, arguments, .. } => {
                assert_eq!(id.as_deref(), Some("call_q"));
                assert_eq!(arguments, &json!({"x": 1}));
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }
    }

    #[test]
    fn streaming_tool_call_concatenated_args_invalid_json() {
        // Each chunk's argument fragment is fine on its own but the
        // concatenated result is invalid JSON (e.g. truncated mid-stream).
        // Should surface ToolCallArgumentsNotJson and pass the raw string
        // through as-is.
        let bytes = make_stream(&[
            r#"{"id":"x","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"c","type":"function","function":{"name":"f","arguments":"{\"a\":"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"1"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            "[DONE]",
        ]);
        let loose = parse_streaming_response(&bytes);
        assert_eq!(loose.errors.len(), 1);
        assert_eq!(
            loose.errors[0].kind,
            ParseErrorKind::ToolCallArgumentsNotJson
        );
        match &loose.value.messages.unwrap()[0].parts[0] {
            GenAiPart::ToolCall { arguments, .. } => {
                assert_eq!(arguments, &Value::String("{\"a\":1".into()));
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }
    }

    #[test]
    fn streaming_content_and_tool_calls_in_same_choice() {
        // OpenAI can interleave a textual prologue with tool calls in a
        // single choice (e.g. "Let me check..." before the actual call).
        // Both must end up on the aggregated message, with text parts
        // emitted before tool calls.
        let bytes = make_stream(&[
            r#"{"id":"x","choices":[{"index":0,"delta":{"role":"assistant","content":"Let me check"}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"content":" the weather."}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c","type":"function","function":{"name":"get_weather","arguments":"{}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            "[DONE]",
        ]);
        let loose = parse_streaming_response(&bytes);
        let parts = &loose.value.messages.unwrap()[0].parts;
        assert_eq!(parts.len(), 2);
        assert_eq!(
            parts[0],
            GenAiPart::Text {
                content: "Let me check the weather.".into()
            }
        );
        match &parts[1] {
            GenAiPart::ToolCall {
                name, arguments, ..
            } => {
                assert_eq!(name, "get_weather");
                assert_eq!(arguments, &json!({}));
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }
    }

    #[test]
    fn streaming_envelope_id_and_model_first_write_wins() {
        // `id`, `model`, and `created` are set from the first chunk that
        // carries them — later chunks must not overwrite. Guards against
        // an upstream proxy that re-emits envelope metadata mid-stream
        // with different values.
        let bytes = make_stream(&[
            r#"{"id":"first","model":"gpt-4o","created":1700000000,"choices":[{"index":0,"delta":{"role":"assistant","content":"hi"}}]}"#,
            r#"{"id":"second","model":"different","created":1800000000,"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
            "[DONE]",
        ]);
        let loose = parse_streaming_response(&bytes);
        assert_eq!(loose.value.response_id.as_deref(), Some("first"));
        assert_eq!(loose.value.response_model.as_deref(), Some("gpt-4o"));
    }

    #[test]
    fn streaming_finish_reason_last_write_wins_per_choice() {
        // Within a single choice, if more than one chunk carries
        // `finish_reason`, the most recent one wins. Documents the chosen
        // last-write-wins behavior so we don't regress to e.g. first-win.
        let bytes = make_stream(&[
            r#"{"id":"x","choices":[{"index":0,"delta":{"role":"assistant","content":"a"},"finish_reason":"length"}]}"#,
            r#"{"choices":[{"index":0,"delta":{"content":"b"},"finish_reason":"stop"}]}"#,
            "[DONE]",
        ]);
        let loose = parse_streaming_response(&bytes);
        let msg = &loose.value.messages.unwrap()[0];
        assert_eq!(msg.finish_reason, GenAiKnownFinishReason::Stop.into());
    }

    #[test]
    fn streaming_usage_last_write_wins() {
        // Per OpenAI's docs usage arrives only on the final chunk, but if
        // earlier chunks happen to include it (provider quirk), the
        // last-seen value wins.
        let bytes = make_stream(&[
            r#"{"id":"x","choices":[{"index":0,"delta":{"role":"assistant","content":"hi"}}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}"#,
            "[DONE]",
        ]);
        let loose = parse_streaming_response(&bytes);
        assert_eq!(loose.value.usage.input, Some(10));
        assert_eq!(loose.value.usage.output, Some(5));
    }

    #[test]
    fn streaming_tool_call_no_args_streamed_yields_null() {
        // A tool call whose `arguments` are never streamed (neither as
        // empty string nor at all) yields `Value::Null` after aggregation,
        // not an empty string and not a JSON parse error.
        let bytes = make_stream(&[
            r#"{"id":"x","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"c","type":"function","function":{"name":"noop"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            "[DONE]",
        ]);
        let loose = parse_streaming_response(&bytes);
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        match &loose.value.messages.unwrap()[0].parts[0] {
            GenAiPart::ToolCall {
                name, arguments, ..
            } => {
                assert_eq!(name, "noop");
                assert_eq!(arguments, &Value::Null);
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }
    }

    #[test]
    fn streaming_tool_call_indices_arrive_out_of_order() {
        // Chunks for higher tool-call indices arrive before lower ones.
        // The BTreeMap on tool-call index emits them in numeric order
        // regardless of arrival order.
        let bytes = make_stream(&[
            r#"{"id":"x","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":2,"id":"c2","type":"function","function":{"name":"third","arguments":"{}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c0","type":"function","function":{"name":"first","arguments":"{}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"id":"c1","type":"function","function":{"name":"second","arguments":"{}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            "[DONE]",
        ]);
        let loose = parse_streaming_response(&bytes);
        let parts = &loose.value.messages.unwrap()[0].parts;
        assert_eq!(parts.len(), 3);
        let names: Vec<&str> = parts
            .iter()
            .filter_map(|p| match p {
                GenAiPart::ToolCall { name, .. } => Some(name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(names, vec!["first", "second", "third"]);
    }

    // ---- Non-streaming tool-call edge cases ------------------------------

    #[test]
    fn stage2_assistant_multiple_tool_calls_preserves_order() {
        let request = OpenAIChatCompletionsRequest {
            messages: vec![OpenAIMessage {
                role: Some("assistant".into()),
                content: None,
                tool_calls: Some(vec![
                    OpenAIToolCall {
                        id: Some("call_1".into()),
                        r#type: Some("function".into()),
                        function: Some(OpenAIToolCallFunction {
                            name: Some("a".into()),
                            arguments: Some("{}".into()),
                        }),
                    },
                    OpenAIToolCall {
                        id: Some("call_2".into()),
                        r#type: Some("function".into()),
                        function: Some(OpenAIToolCallFunction {
                            name: Some("b".into()),
                            arguments: Some("{}".into()),
                        }),
                    },
                ]),
                ..Default::default()
            }],
            ..Default::default()
        };
        let loose = request.into_gen_ai();
        let parts = &loose.value.messages.unwrap()[0].parts;
        assert_eq!(parts.len(), 2);
        match &parts[0] {
            GenAiPart::ToolCall { id, name, .. } => {
                assert_eq!(id.as_deref(), Some("call_1"));
                assert_eq!(name, "a");
            }
            other => panic!("expected ToolCall at parts[0], got {other:?}"),
        }
        match &parts[1] {
            GenAiPart::ToolCall { id, name, .. } => {
                assert_eq!(id.as_deref(), Some("call_2"));
                assert_eq!(name, "b");
            }
            other => panic!("expected ToolCall at parts[1], got {other:?}"),
        }
    }

    #[test]
    fn stage2_assistant_with_text_and_tool_calls_emits_both() {
        // An assistant input message with both `content` and `tool_calls`
        // — all parts must be present, with text emitted before tool
        // calls.
        let request = OpenAIChatCompletionsRequest {
            messages: vec![OpenAIMessage {
                role: Some("assistant".into()),
                content: Some(OpenAIMessageContent::Text("Calling now".into())),
                tool_calls: Some(vec![OpenAIToolCall {
                    id: Some("c".into()),
                    r#type: Some("function".into()),
                    function: Some(OpenAIToolCallFunction {
                        name: Some("f".into()),
                        arguments: Some("{}".into()),
                    }),
                }]),
                ..Default::default()
            }],
            ..Default::default()
        };
        let loose = request.into_gen_ai();
        let parts = &loose.value.messages.unwrap()[0].parts;
        assert_eq!(parts.len(), 2);
        assert_eq!(
            parts[0],
            GenAiPart::Text {
                content: "Calling now".into()
            }
        );
        assert!(matches!(&parts[1], GenAiPart::ToolCall { .. }));
    }

    #[test]
    fn stage2_tool_call_missing_function_yields_empty_name() {
        // A loose-parsed tool call with no `function` field still becomes
        // a ToolCall part; name defaults to empty, arguments to Null. No
        // parse error is raised because the loose schema accepts it.
        let request = OpenAIChatCompletionsRequest {
            messages: vec![OpenAIMessage {
                role: Some("assistant".into()),
                tool_calls: Some(vec![OpenAIToolCall {
                    id: Some("c".into()),
                    r#type: Some("function".into()),
                    function: None,
                }]),
                ..Default::default()
            }],
            ..Default::default()
        };
        let loose = request.into_gen_ai();
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        match &loose.value.messages.unwrap()[0].parts[0] {
            GenAiPart::ToolCall {
                id,
                name,
                arguments,
            } => {
                assert_eq!(id.as_deref(), Some("c"));
                assert_eq!(name, "");
                assert_eq!(arguments, &Value::Null);
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }
    }

    #[test]
    fn stage2_tool_call_empty_arguments_string_yields_null() {
        // Some clients send `arguments: ""` for zero-arg tools instead of
        // omitting the field. This must map to `Value::Null` and must not
        // raise ToolCallArgumentsNotJson — empty is a valid no-arg signal.
        let request = OpenAIChatCompletionsRequest {
            messages: vec![OpenAIMessage {
                role: Some("assistant".into()),
                tool_calls: Some(vec![OpenAIToolCall {
                    id: Some("c".into()),
                    r#type: Some("function".into()),
                    function: Some(OpenAIToolCallFunction {
                        name: Some("ping".into()),
                        arguments: Some("".into()),
                    }),
                }]),
                ..Default::default()
            }],
            ..Default::default()
        };
        let loose = request.into_gen_ai();
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        match &loose.value.messages.unwrap()[0].parts[0] {
            GenAiPart::ToolCall { arguments, .. } => {
                assert_eq!(arguments, &Value::Null)
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }
    }

    #[test]
    fn stage2_tool_message_with_array_content_serializes_as_json_array() {
        // A `role: tool` message whose `content` is a structured parts
        // array should serialize each part (including the `type` tag) as
        // a JSON object inside a JSON array, in original order.
        let mut extra1 = serde_json::Map::new();
        extra1.insert("text".to_owned(), json!("first"));
        let mut extra2 = serde_json::Map::new();
        extra2.insert("text".to_owned(), json!("second"));
        let request = OpenAIChatCompletionsRequest {
            messages: vec![OpenAIMessage {
                role: Some("tool".into()),
                tool_call_id: Some("c1".into()),
                content: Some(OpenAIMessageContent::Parts(vec![
                    OpenAIContentPart {
                        r#type: Some("text".into()),
                        extra: extra1,
                    },
                    OpenAIContentPart {
                        r#type: Some("text".into()),
                        extra: extra2,
                    },
                ])),
                ..Default::default()
            }],
            ..Default::default()
        };
        let loose = request.into_gen_ai();
        match &loose.value.messages.unwrap()[0].parts[0] {
            GenAiPart::ToolCallResponse { id, response } => {
                assert_eq!(id.as_deref(), Some("c1"));
                assert_eq!(
                    response,
                    &json!([
                        {"type":"text","text":"first"},
                        {"type":"text","text":"second"}
                    ])
                );
            }
            other => panic!("expected ToolCallResponse, got {other:?}"),
        }
    }

    #[test]
    fn stage2_unknown_tool_type_recorded_and_skipped() {
        // `tools[*].type` other than `function` (e.g. `code_interpreter`)
        // is not yet supported. The unknown tool drops out and an error is
        // recorded, but other tools in the same request still survive.
        let request = OpenAIChatCompletionsRequest {
            messages: vec![],
            tools: Some(vec![
                OpenAITool {
                    r#type: Some("code_interpreter".into()),
                    function: None,
                },
                OpenAITool {
                    r#type: Some("function".into()),
                    function: Some(OpenAIFunctionDef {
                        name: Some("ok".into()),
                        description: None,
                        parameters: None,
                    }),
                },
            ]),
            ..Default::default()
        };
        let loose = request.into_gen_ai();
        assert_eq!(loose.errors.len(), 1);
        assert_eq!(loose.errors[0].kind, ParseErrorKind::UnknownContentBlock);
        let tools = loose.value.tool_definitions.unwrap();
        assert_eq!(tools.len(), 1);
        match &tools[0] {
            GenAiToolDefinition::Function { name, .. } => assert_eq!(name, "ok"),
            other => panic!("expected Function, got {other:?}"),
        }
    }
}
