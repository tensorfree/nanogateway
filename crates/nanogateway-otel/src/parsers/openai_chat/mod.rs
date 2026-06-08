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
//! Field-level resilience: every wire-mirror leaf field is wrapped in
//! [`Fallible`]. `Vec<T>` fields are wrapped *outside* the `Vec`
//! (`Fallible<Vec<T>>`) so a single `Fallible::Err` covers a wholly-bad
//! collection; per-element failures fall back to per-leaf `Fallible`s on
//! the elements themselves.

pub mod types;

use crate::extractor::{IntoGenAi, LooseParseFromBytes, loose_extract, loose_extract_from_value};
use crate::loose::{Fallible, Loose, ParseErr, ParseErrorKind, ParseErrorScope};
use crate::parts::{
    ChatCompletionRequestParts, ChatCompletionResponseParts, RequestParts, ResponseParts,
    SamplingParams, TokenUsage,
};
use nanogateway_genai_types::{
    GenAiFinishReason, GenAiInputMessage, GenAiKnownFinishReason, GenAiKnownRole,
    GenAiOutputMessage, GenAiPart, GenAiRole, GenAiToolDefinition,
};
use serde_json::Value;
pub use types::{
    OpenAIChatCompletionChunk, OpenAIChatCompletionsRequest, OpenAIChatCompletionsResponse,
    OpenAIChoice, OpenAIChoiceMessage, OpenAIChunkChoice, OpenAICompletionTokensDetails,
    OpenAIContentPart, OpenAIDelta, OpenAIDeltaToolCall, OpenAIDeltaToolCallFunction,
    OpenAIFunctionDef, OpenAIMessage, OpenAIMessageContent, OpenAIPromptTokensDetails,
    OpenAIResponseFormat, OpenAIStop, OpenAITool, OpenAIToolCall, OpenAIToolCallFunction,
    OpenAIUsage,
};

use crate::parsers::shared::{ok_nonempty, opt_into_ok, sse, wrap_ok};
use std::collections::BTreeMap;

// =============================================================================
// Stage 2: typed mirror -> OTel RequestParts
// (Stage 1 is the blanket impl in `crate::extractor`.)
// =============================================================================

impl IntoGenAi<RequestParts> for OpenAIChatCompletionsRequest {
    fn into_gen_ai(self, _scope: &ParseErrorScope) -> RequestParts {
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

        let stop_sequences: Option<Fallible<Vec<String>>> = self.stop.map(|f| match f {
            Fallible::Ok(OpenAIStop::Single(s)) => Fallible::Ok(vec![s]),
            Fallible::Ok(OpenAIStop::Multiple(vs)) => Fallible::Ok(vs),
            Fallible::Err(e) => Fallible::Err(e),
        });

        let output_type: Option<Fallible<String>> = self.response_format.and_then(|f| match f {
            Fallible::Ok(rf) => match rf.r#type {
                Some(Fallible::Ok(t)) => Some(Fallible::Ok(match t.as_str() {
                    "json_object" | "json_schema" => "json".to_owned(),
                    _ => t,
                })),
                Some(Fallible::Err(e)) => Some(Fallible::Err(e)),
                None => None,
            },
            Fallible::Err(e) => Some(Fallible::Err(e)),
        });

        // Split `messages` into messages + system_instructions. If the wire
        // value failed to deserialize as a Vec, propagate the single error
        // onto `messages` (the more user-facing of the two output fields).
        #[expect(clippy::type_complexity)]
        let (messages, system_instructions): (
            Option<Fallible<Vec<GenAiInputMessage>>>,
            Option<Fallible<Vec<GenAiPart>>>,
        ) = match self.messages {
            Fallible::Ok(msgs) => {
                let mut messages: Vec<GenAiInputMessage> = Vec::new();
                let mut system_parts: Vec<GenAiPart> = Vec::new();
                for msg in msgs {
                    classify_message(msg, &mut messages, &mut system_parts);
                }
                (ok_nonempty(messages), ok_nonempty(system_parts))
            }
            Fallible::Err(e) => (Some(Fallible::Err(e)), None),
        };

        let tool_definitions: Option<Fallible<Vec<GenAiToolDefinition>>> =
            self.tools.and_then(|f| match f {
                Fallible::Ok(tools) => {
                    let defs = convert_tools(tools);
                    ok_nonempty(defs)
                }
                Fallible::Err(e) => Some(Fallible::Err(e)),
            });

        // Per spec: only set when value is in the request and != 1.
        let choice_count = self.n.and_then(|f| match f {
            Fallible::Ok(n) if n != 1 => Some(Fallible::Ok(n)),
            Fallible::Ok(_) => None,
            Fallible::Err(e) => Some(Fallible::Err(e)),
        });

        RequestParts::chat_completion(ChatCompletionRequestParts {
            model: self.model,
            messages,
            system_instructions,
            tool_definitions,
            sampling,
            stream: self.stream,
            seed: self.seed,
            stop_sequences,
            choice_count,
            output_type,
            // The OpenAI request mirror doesn't yet model `tool_choice`,
            // `metadata.user`, or `reasoning`; left as None until those
            // fields are added.
            tool_choice: None,
            request_metadata: None,
            reasoning: None,
            conversation_id: None,
        })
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
) {
    let role_str = msg
        .role
        .as_ref()
        .and_then(Fallible::as_ok)
        .map(String::as_str);
    match role_str.unwrap_or("") {
        "system" | "developer" => {
            if let Some(content) = msg.content.and_then(Fallible::into_ok) {
                content_to_parts(content, system_parts);
            }
        }
        "tool" => {
            // Tool result: synthesize a single ToolCallResponse part.
            // OpenAI's tool messages have `content` as the response value
            // and `tool_call_id` as the matching call id.
            let response = msg
                .content
                .and_then(Fallible::into_ok)
                .map(content_to_value)
                .unwrap_or(Value::Null);
            messages.push(GenAiInputMessage {
                role: GenAiKnownRole::Tool.into(),
                parts: vec![GenAiPart::ToolCallResponse {
                    id: opt_into_ok(msg.tool_call_id),
                    response,
                }],
                name: opt_into_ok(msg.name),
            });
        }
        _ => {
            let role = role_to_genai(role_str, GenAiKnownRole::User);
            let mut parts: Vec<GenAiPart> = Vec::new();
            if let Some(content) = msg.content.and_then(Fallible::into_ok) {
                content_to_parts(content, &mut parts);
            }
            if let Some(tool_calls) = msg.tool_calls.and_then(Fallible::into_ok) {
                for tc in tool_calls {
                    parts.push(convert_tool_call(tc));
                }
            }
            messages.push(GenAiInputMessage {
                role,
                parts,
                name: opt_into_ok(msg.name),
            });
        }
    }
}

/// Append converted parts to `out`. Single-string content becomes one `Text`
/// part; array content becomes one part per entry.
fn content_to_parts(content: OpenAIMessageContent, out: &mut Vec<GenAiPart>) {
    match content {
        OpenAIMessageContent::Text(s) => out.push(GenAiPart::Text { content: s }),
        OpenAIMessageContent::Parts(parts) => {
            for part in parts {
                out.push(convert_content_part(part));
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
                    if let Some(t) = opt_into_ok(p.r#type) {
                        obj.insert("type".to_owned(), Value::String(t));
                    }
                    Value::Object(obj)
                })
                .collect();
            Value::Array(arr)
        }
    }
}

fn convert_content_part(part: OpenAIContentPart) -> GenAiPart {
    let type_owned = opt_into_ok(part.r#type).unwrap_or_default();
    let type_str = type_owned.as_str();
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
            ParseErr::capture_with_context(ParseErrorKind::UnknownContentBlock, other.to_owned());
            // Preserve the original shape (including the `type` tag) so
            // downstream consumers can inspect it.
            let mut obj = part.extra;
            if !type_str.is_empty() {
                obj.insert("type".to_owned(), Value::String(type_owned));
            }
            GenAiPart::NanogatewayUnknown {
                content: Value::Object(obj),
            }
        }
    }
}

fn convert_tool_call(tc: OpenAIToolCall) -> GenAiPart {
    let (name, arguments_str) = tc
        .function
        .and_then(Fallible::into_ok)
        .map(|f| {
            (
                opt_into_ok(f.name).unwrap_or_default(),
                opt_into_ok(f.arguments),
            )
        })
        .unwrap_or_default();
    let arguments = match arguments_str.as_deref() {
        None | Some("") => Value::Null,
        Some(s) => match serde_json::from_str::<Value>(s) {
            Ok(v) => v,
            Err(_) => {
                ParseErr::capture_with_context(
                    ParseErrorKind::ToolCallArgumentsNotJson,
                    s.to_owned(),
                );
                Value::String(s.to_owned())
            }
        },
    };
    GenAiPart::ToolCall {
        id: opt_into_ok(tc.id),
        name,
        arguments,
    }
}

fn convert_tools(tools: Vec<OpenAITool>) -> Vec<GenAiToolDefinition> {
    tools.into_iter().filter_map(convert_one_tool).collect()
}

fn convert_one_tool(t: OpenAITool) -> Option<GenAiToolDefinition> {
    let type_str = t
        .r#type
        .as_ref()
        .and_then(Fallible::as_ok)
        .map(String::as_str);
    match type_str {
        Some("function") | None => {
            t.function
                .and_then(Fallible::into_ok)
                .map(|f| GenAiToolDefinition::Function {
                    name: opt_into_ok(f.name).unwrap_or_default(),
                    description: opt_into_ok(f.description),
                    parameters: opt_into_ok(f.parameters),
                })
        }
        Some(other) => {
            ParseErr::capture_with_context(
                ParseErrorKind::UnknownContentBlock,
                format!("unrecognized tool type `{other}`"),
            );
            None
        }
    }
}

fn role_to_genai(role: Option<&str>, default: GenAiKnownRole) -> GenAiRole {
    match role {
        Some("user") => GenAiKnownRole::User.into(),
        Some("assistant") => GenAiKnownRole::Assistant.into(),
        Some("tool") => GenAiKnownRole::Tool.into(),
        Some("system") => GenAiKnownRole::System.into(),
        None | Some("") => {
            ParseErr::capture_with_kind(ParseErrorKind::MissingRequiredField);
            default.into()
        }
        Some(other) => {
            ParseErr::capture_with_context(ParseErrorKind::UnknownRole, other.to_owned());
            GenAiRole::Custom(other.to_owned())
        }
    }
}

/// Convenience for proxy.rs: parse bytes → mirror → RequestParts in one call.
/// Delegates to [`loose_extract`], which wraps the two stages in a
/// `ParseErrorScope` so per-field `Fallible` failures merge into
/// `Loose<T>.errors`.
///
/// Takes a pre-parsed [`Value`] so the proxy can share its single body
/// parse with model extraction. The `_parts` argument is unused by
/// OpenAI's parser — it exists to match the shared
/// [`crate::parsers::RequestParser`] signature, which carries the
/// request head so provider parsers that need header-level signals
/// (e.g. Anthropic's `X-Claude-Code-Session-Id`) can read them.
pub fn parse_request(_parts: &http::request::Parts, value: &Value) -> Loose<RequestParts> {
    loose_extract_from_value::<OpenAIChatCompletionsRequest, RequestParts>(value)
}

// =============================================================================
// Response parser
// =============================================================================

impl IntoGenAi<ResponseParts> for OpenAIChatCompletionsResponse {
    fn into_gen_ai(self, _scope: &ParseErrorScope) -> ResponseParts {
        let usage: TokenUsage = match self.usage.and_then(Fallible::into_ok) {
            Some(u) => TokenUsage {
                input: u.prompt_tokens,
                output: u.completion_tokens,
                cache_creation: None, // not separately reported by OpenAI
                cache_read: u
                    .prompt_tokens_details
                    .and_then(Fallible::into_ok)
                    .and_then(|d| d.cached_tokens),
                // o-series / gpt-5 reasoning models report
                // `usage.completion_tokens_details.reasoning_tokens` on the
                // chat-completions endpoint too. Always a sub-count of
                // `completion_tokens` (the spec note for
                // `gen_ai.usage.reasoning.output_tokens` makes this
                // explicit), so surfacing both is safe.
                reasoning: u
                    .completion_tokens_details
                    .and_then(Fallible::into_ok)
                    .and_then(|d| d.reasoning_tokens),
            },
            None => TokenUsage::default(),
        };

        #[expect(clippy::type_complexity)]
        let (messages, finish_reasons): (
            Option<Fallible<Vec<GenAiOutputMessage>>>,
            Option<Fallible<Vec<GenAiFinishReason>>>,
        ) = match self.choices {
            Fallible::Ok(choices) => {
                let mut msgs: Vec<GenAiOutputMessage> = Vec::new();
                let mut frs: Vec<GenAiFinishReason> = Vec::new();
                for choice in choices {
                    let finish_reason = match choice
                        .finish_reason
                        .as_ref()
                        .and_then(Fallible::as_ok)
                        .map(String::as_str)
                    {
                        Some(s) => finish_reason_to_genai(s),
                        None => {
                            // Mirror the missing-role handling: surface a parse signal
                            // rather than fabricating a benign `Stop`. The default
                            // remains `Stop` so the field stays populated.
                            ParseErr::capture_with_kind(ParseErrorKind::MissingRequiredField);
                            GenAiKnownFinishReason::Stop.into()
                        }
                    };
                    frs.push(finish_reason.clone());

                    if let Some(msg) = choice.message.and_then(Fallible::into_ok) {
                        let role_str = msg
                            .role
                            .as_ref()
                            .and_then(Fallible::as_ok)
                            .map(String::as_str);
                        let role = role_to_genai(role_str, GenAiKnownRole::Assistant);
                        let mut parts: Vec<GenAiPart> = Vec::new();
                        if let Some(content) = msg.content.and_then(Fallible::into_ok) {
                            content_to_parts(content, &mut parts);
                        }
                        if let Some(tool_calls) = msg.tool_calls.and_then(Fallible::into_ok) {
                            for tc in tool_calls {
                                parts.push(convert_tool_call(tc));
                            }
                        }
                        msgs.push(GenAiOutputMessage {
                            role,
                            parts,
                            finish_reason,
                            name: None,
                        });
                    }
                }
                (ok_nonempty(msgs), ok_nonempty(frs))
            }
            // The error is attached only to `messages`; `finish_reasons` is
            // left as `None` to avoid cloning the `Arc<ParseErr>`. The error
            // still surfaces in `Loose.errors` via the scope, and the
            // attribute name attached by `report_fallible` on `messages`
            // makes its origin clear in the end-of-span payload.
            Fallible::Err(e) => (Some(Fallible::Err(e)), None),
        };

        ResponseParts::chat_completion(ChatCompletionResponseParts {
            messages,
            response_id: self.id,
            response_model: self.model,
            finish_reasons,
            usage,
        })
    }
}

/// Two-stage response parse, for the dispatcher in `parsers/mod.rs`.
pub fn parse_response(bytes: &[u8]) -> Loose<ResponseParts> {
    loose_extract::<OpenAIChatCompletionsResponse, ResponseParts>(bytes)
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
}

impl LooseParseFromBytes for OpenAIChatCompletionsStream {
    fn loose_parse(bytes: &[u8], _scope: &ParseErrorScope) -> Self {
        let events = sse::parse_events(bytes);
        let mut chunks = Vec::new();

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
                Err(e) => {
                    ParseErr::capture_with_context(
                        ParseErrorKind::InvalidJson,
                        format!("openai chat completions chunk: {e}"),
                    );
                }
            }
        }

        Self { chunks }
    }
}

impl IntoGenAi<ResponseParts> for OpenAIChatCompletionsStream {
    fn into_gen_ai(self, scope: &ParseErrorScope) -> ResponseParts {
        let aggregated = aggregate_chunks(self.chunks);
        aggregated.into_gen_ai(scope)
    }
}

/// Two-stage streaming-response parse, for the dispatcher.
pub fn parse_streaming_response(bytes: &[u8]) -> Loose<ResponseParts> {
    loose_extract::<OpenAIChatCompletionsStream, ResponseParts>(bytes)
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
    let mut id: Option<String> = None;
    let mut model: Option<String> = None;
    let mut created: Option<i64> = None;
    let mut usage: Option<OpenAIUsage> = None;
    let mut choices: BTreeMap<u32, ChoiceAcc> = BTreeMap::new();

    for chunk in chunks {
        if id.is_none() {
            id = opt_into_ok(chunk.id);
        }
        if model.is_none() {
            model = opt_into_ok(chunk.model);
        }
        if created.is_none() {
            created = opt_into_ok(chunk.created);
        }
        // Usage typically arrives only on the final chunk (and only if the
        // caller passed `stream_options.include_usage = true`). Last-write
        // wins in case the wire shape changes.
        if let Some(u) = chunk.usage.and_then(Fallible::into_ok) {
            usage = Some(u);
        }

        // Whole-`choices` shape failure on a chunk: skip that chunk and
        // continue — the per-element data is unavailable.
        let chunk_choices = match chunk.choices {
            Fallible::Ok(cs) => cs,
            Fallible::Err(_) => continue,
        };
        for chunk_choice in chunk_choices {
            let idx = opt_into_ok(chunk_choice.index).unwrap_or(0);
            let acc = choices.entry(idx).or_default();
            if let Some(delta) = chunk_choice.delta.and_then(Fallible::into_ok) {
                if let Some(role) = opt_into_ok(delta.role) {
                    acc.role = Some(role);
                }
                if let Some(content) = opt_into_ok(delta.content) {
                    acc.content.push_str(&content);
                    acc.content_seen = true;
                }
                if let Some(refusal) = opt_into_ok(delta.refusal) {
                    acc.refusal.push_str(&refusal);
                    acc.refusal_seen = true;
                }
                if let Some(tool_calls) = delta.tool_calls.and_then(Fallible::into_ok) {
                    for tc in tool_calls {
                        let tc_idx = opt_into_ok(tc.index).unwrap_or(0);
                        let tc_acc = acc.tool_calls.entry(tc_idx).or_default();
                        if let Some(id) = opt_into_ok(tc.id) {
                            tc_acc.id = Some(id);
                        }
                        if let Some(t) = opt_into_ok(tc.r#type) {
                            tc_acc.type_ = Some(t);
                        }
                        if let Some(f) = tc.function.and_then(Fallible::into_ok) {
                            if let Some(name) = opt_into_ok(f.name) {
                                tc_acc.name = Some(name);
                            }
                            if let Some(args) = opt_into_ok(f.arguments) {
                                tc_acc.arguments.push_str(&args);
                            }
                        }
                    }
                }
            }
            if let Some(fr) = opt_into_ok(chunk_choice.finish_reason) {
                acc.finish_reason = Some(fr);
            }
        }
    }

    let response_choices: Vec<OpenAIChoice> = choices
        .into_iter()
        .map(|(idx, acc)| {
            let content = if acc.content_seen {
                Some(Fallible::Ok(OpenAIMessageContent::Text(acc.content)))
            } else {
                None
            };
            let tool_calls = if acc.tool_calls.is_empty() {
                None
            } else {
                Some(Fallible::Ok(
                    acc.tool_calls
                        .into_values()
                        .map(|tc_acc| OpenAIToolCall {
                            id: wrap_ok(tc_acc.id),
                            r#type: wrap_ok(tc_acc.type_),
                            function: Some(Fallible::Ok(OpenAIToolCallFunction {
                                name: wrap_ok(tc_acc.name),
                                arguments: if tc_acc.arguments.is_empty() {
                                    None
                                } else {
                                    Some(Fallible::Ok(tc_acc.arguments))
                                },
                            })),
                        })
                        .collect(),
                ))
            };
            let refusal = if acc.refusal_seen {
                Some(Fallible::Ok(acc.refusal))
            } else {
                None
            };
            OpenAIChoice {
                index: Some(Fallible::Ok(idx)),
                finish_reason: wrap_ok(acc.finish_reason),
                message: Some(Fallible::Ok(OpenAIChoiceMessage {
                    role: wrap_ok(acc.role),
                    content,
                    tool_calls,
                    refusal,
                })),
            }
        })
        .collect();

    OpenAIChatCompletionsResponse {
        id: wrap_ok(id),
        object: Some(Fallible::Ok("chat.completion".to_owned())),
        created: wrap_ok(created),
        model: wrap_ok(model),
        choices: Fallible::Ok(response_choices),
        usage: usage.map(Fallible::Ok),
        system_fingerprint: None,
    }
}

/// Map OpenAI's `finish_reason` strings to the OTel-blessed enum.
fn finish_reason_to_genai(s: &str) -> GenAiFinishReason {
    match s {
        "stop" => GenAiKnownFinishReason::Stop.into(),
        "length" => GenAiKnownFinishReason::Length.into(),
        "content_filter" => GenAiKnownFinishReason::ContentFilter.into(),
        // OpenAI also emits "function_call" for legacy function-calling
        // responses; treat as `tool_call` per intent.
        "tool_calls" | "function_call" => GenAiKnownFinishReason::ToolCall.into(),
        other => {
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
    use crate::extractor::with_scope;
    use crate::loose::ParseErrorScope;
    use crate::parsers::shared::test_helpers::{
        loose_chat, loose_chat_response, opt_ok, unwrap_ok,
    };
    use nanogateway_genai_types::{GenAiKnownRole, GenAiPart, GenAiRole};
    use serde_json::json;

    /// Build `Some(Fallible::Ok(v))` ergonomically inside test fixtures.
    #[expect(
        clippy::unnecessary_wraps,
        reason = "ergonomic constructor for Option<Fallible<T>> test fixtures"
    )]
    fn ok<T>(v: T) -> Option<Fallible<T>> {
        Some(Fallible::Ok(v))
    }

    /// Test helper: parse bytes into a `Value` and dispatch to
    /// [`super::parse_request`] with an empty `http::request::Parts`. The
    /// production parser takes both a request head (unused for OpenAI)
    /// and a pre-parsed `Value` (so proxy.rs shares its single body parse
    /// with model extraction), so test inputs need a bytes → Value step.
    fn parse_request_from_bytes(bytes: &[u8]) -> Loose<RequestParts> {
        let v: serde_json::Value = serde_json::from_slice(bytes).expect("test json");
        let parts = http::Request::new(()).into_parts().0;
        super::parse_request(&parts, &v)
    }

    /// Pull `Option<&T>` out of `Option<Fallible<T>>` for assertions that
    /// also need to handle the `None` case without panicking.
    #[expect(
        clippy::ref_option,
        reason = "test helper borrows an Option field in place; callers pass &field"
    )]
    fn ok_val<T>(o: &Option<Fallible<T>>) -> Option<&T> {
        o.as_ref().and_then(Fallible::as_ok)
    }

    // ---- Stage 1: byte-level (LooseParseFromBytes) -----------------------

    #[test]
    fn stage1_minimal_request_parses() {
        let bytes = br#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}]}"#;
        let scope = ParseErrorScope::enter();
        let req = OpenAIChatCompletionsRequest::loose_parse(bytes, &scope);
        let errors = scope.drain();
        assert!(errors.is_empty(), "errors: {errors:?}");
        assert_eq!(opt_ok(&req.model), "gpt-4o");
        assert_eq!(unwrap_ok(req.messages).len(), 1);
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
        let scope = ParseErrorScope::enter();
        let req = OpenAIChatCompletionsRequest::loose_parse(bytes, &scope);
        let errors = scope.drain();
        assert!(errors.is_empty());
        assert_eq!(opt_ok(&req.model), "gpt-4o");
    }

    #[test]
    fn stage1_invalid_json_yields_default_with_error() {
        let scope = ParseErrorScope::enter();
        let req = OpenAIChatCompletionsRequest::loose_parse(b"not json at all", &scope);
        let errors = scope.drain();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].kind, ParseErrorKind::InvalidJson);
        assert!(req.model.is_none());
        // `messages` is a `Fallible<Vec<_>>`; default is `Fallible::Ok(vec![])`.
        assert!(unwrap_ok(req.messages).is_empty());
    }

    #[test]
    fn stage1_empty_body_invalid_json() {
        let scope = ParseErrorScope::enter();
        let _req = OpenAIChatCompletionsRequest::loose_parse(b"", &scope);
        let errors = scope.drain();
        assert_eq!(errors[0].kind, ParseErrorKind::InvalidJson);
    }

    #[test]
    fn stage1_messages_wrong_shape_is_field_level_err() {
        // `messages: 42` is wrong shape for `Vec<OpenAIMessage>` — but the
        // outer `Fallible<Vec<OpenAIMessage>>` catches it as a single Err
        // without sinking the rest of the request.
        let bytes = br#"{"model":"gpt-4o","messages":42}"#;
        let loose = loose_chat(parse_request_from_bytes(bytes));
        // Sibling field `model` survived.
        assert_eq!(opt_ok(&loose.value.model), "gpt-4o");
        // Output `messages` carries the Err.
        assert!(loose.value.messages.as_ref().unwrap().is_err());
        assert!(
            loose
                .errors
                .iter()
                .any(|e| e.kind == ParseErrorKind::UnexpectedShape)
        );
    }

    #[test]
    fn stage1_field_level_shape_failures_become_fallible_err() {
        // `temperature: "hot"` fails to deserialize as f64 but doesn't
        // sink the rest of the request — sibling fields still land. The
        // captured error reaches the scope and is exposed via parse_request.
        let bytes = br#"{"model":"gpt-4o","temperature":"hot","top_p":0.9,"messages":[]}"#;
        let loose = loose_chat(parse_request_from_bytes(bytes));
        assert_eq!(opt_ok(&loose.value.model), "gpt-4o");
        // top_p still came through.
        assert!(loose.value.sampling.top_p.is_some());
        assert!(loose.value.sampling.top_p.as_ref().unwrap().is_ok());
        // temperature is Fallible::Err.
        assert!(loose.value.sampling.temperature.is_some());
        assert!(loose.value.sampling.temperature.as_ref().unwrap().is_err());
        // Error pushed to scope.
        assert!(
            loose
                .errors
                .iter()
                .any(|e| e.kind == ParseErrorKind::UnexpectedShape)
        );
    }

    #[test]
    fn stage1_content_can_be_string_or_array() {
        let bytes = br#"{
            "messages":[
                {"role":"user","content":"plain text"},
                {"role":"user","content":[{"type":"text","text":"part 1"}]}
            ]
        }"#;
        let scope = ParseErrorScope::enter();
        let req = OpenAIChatCompletionsRequest::loose_parse(bytes, &scope);
        let errors = scope.drain();
        assert!(errors.is_empty());
        assert_eq!(unwrap_ok(req.messages).len(), 2);
    }

    // ---- Stage 2: typed mapping (IntoGenAi) ------------------------------

    fn req(text: &str) -> OpenAIChatCompletionsRequest {
        OpenAIChatCompletionsRequest {
            messages: Fallible::Ok(vec![OpenAIMessage {
                role: Some(Fallible::Ok("user".into())),
                content: Some(Fallible::Ok(OpenAIMessageContent::Text(text.into()))),
                ..Default::default()
            }]),
            ..Default::default()
        }
    }

    #[test]
    fn stage2_minimal_user_message() {
        let _scope = ParseErrorScope::enter();
        let loose = loose_chat(with_scope(|s| req("hi").into_gen_ai(s)));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let msgs = unwrap_ok(loose.value.messages.expect("messages"));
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
        let _scope = ParseErrorScope::enter();
        let mut request = req("user msg");
        let mut existing = unwrap_ok(request.messages);
        existing.insert(
            0,
            OpenAIMessage {
                role: Some(Fallible::Ok("system".into())),
                content: Some(Fallible::Ok(OpenAIMessageContent::Text(
                    "be helpful".into(),
                ))),
                ..Default::default()
            },
        );
        request.messages = Fallible::Ok(existing);
        let loose = loose_chat(with_scope(|s| request.into_gen_ai(s)));
        let sys = unwrap_ok(
            loose
                .value
                .system_instructions
                .expect("system_instructions"),
        );
        assert_eq!(sys.len(), 1);
        assert_eq!(
            sys[0],
            GenAiPart::Text {
                content: "be helpful".into()
            }
        );
        let msgs = unwrap_ok(loose.value.messages.expect("messages"));
        assert_eq!(msgs.len(), 1);
    }

    #[test]
    fn stage2_developer_role_routes_to_system_instructions() {
        let _scope = ParseErrorScope::enter();
        let request = OpenAIChatCompletionsRequest {
            messages: Fallible::Ok(vec![OpenAIMessage {
                role: Some(Fallible::Ok("developer".into())),
                content: Some(Fallible::Ok(OpenAIMessageContent::Text(
                    "dev guidance".into(),
                ))),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let loose = loose_chat(with_scope(|s| request.into_gen_ai(s)));
        assert_eq!(unwrap_ok(loose.value.system_instructions.unwrap()).len(), 1);
        assert!(loose.value.messages.is_none());
    }

    #[test]
    fn stage2_assistant_tool_call_is_parsed() {
        let _scope = ParseErrorScope::enter();
        let request = OpenAIChatCompletionsRequest {
            messages: Fallible::Ok(vec![OpenAIMessage {
                role: Some(Fallible::Ok("assistant".into())),
                tool_calls: Some(Fallible::Ok(vec![OpenAIToolCall {
                    id: Some(Fallible::Ok("call_1".into())),
                    r#type: Some(Fallible::Ok("function".into())),
                    function: Some(Fallible::Ok(OpenAIToolCallFunction {
                        name: Some(Fallible::Ok("get_weather".into())),
                        arguments: Some(Fallible::Ok(r#"{"city":"Paris"}"#.into())),
                    })),
                }])),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let loose = loose_chat(with_scope(|s| request.into_gen_ai(s)));
        let msgs = unwrap_ok(loose.value.messages.unwrap());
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
        let _scope = ParseErrorScope::enter();
        let request = OpenAIChatCompletionsRequest {
            messages: Fallible::Ok(vec![OpenAIMessage {
                role: Some(Fallible::Ok("assistant".into())),
                tool_calls: Some(Fallible::Ok(vec![OpenAIToolCall {
                    id: None,
                    r#type: Some(Fallible::Ok("function".into())),
                    function: Some(Fallible::Ok(OpenAIToolCallFunction {
                        name: Some(Fallible::Ok("f".into())),
                        arguments: Some(Fallible::Ok("not-json {".into())),
                    })),
                }])),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let loose = loose_chat(with_scope(|s| request.into_gen_ai(s)));
        assert_eq!(loose.errors.len(), 1);
        assert_eq!(
            loose.errors[0].kind,
            ParseErrorKind::ToolCallArgumentsNotJson
        );
        let msgs = unwrap_ok(loose.value.messages.unwrap());
        match &msgs[0].parts[0] {
            GenAiPart::ToolCall { arguments, .. } => {
                assert_eq!(arguments, &Value::String("not-json {".into()));
            }
            _ => panic!("expected ToolCall"),
        }
    }

    #[test]
    fn stage2_assistant_with_text_and_tool_calls_emits_both() {
        // An assistant input message with both `content` and `tool_calls`
        // — all parts must be present, with text emitted before tool
        // calls.
        let _scope = ParseErrorScope::enter();
        let request = OpenAIChatCompletionsRequest {
            messages: Fallible::Ok(vec![OpenAIMessage {
                role: Some(Fallible::Ok("assistant".into())),
                content: Some(Fallible::Ok(OpenAIMessageContent::Text(
                    "Calling now".into(),
                ))),
                tool_calls: Some(Fallible::Ok(vec![OpenAIToolCall {
                    id: Some(Fallible::Ok("c".into())),
                    r#type: Some(Fallible::Ok("function".into())),
                    function: Some(Fallible::Ok(OpenAIToolCallFunction {
                        name: Some(Fallible::Ok("f".into())),
                        arguments: Some(Fallible::Ok("{}".into())),
                    })),
                }])),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let loose = loose_chat(with_scope(|s| request.into_gen_ai(s)));
        let msgs = unwrap_ok(loose.value.messages.unwrap());
        let parts = &msgs[0].parts;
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
        let _scope = ParseErrorScope::enter();
        let request = OpenAIChatCompletionsRequest {
            messages: Fallible::Ok(vec![OpenAIMessage {
                role: Some(Fallible::Ok("assistant".into())),
                tool_calls: Some(Fallible::Ok(vec![OpenAIToolCall {
                    id: Some(Fallible::Ok("c".into())),
                    r#type: Some(Fallible::Ok("function".into())),
                    function: None,
                }])),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let loose = loose_chat(with_scope(|s| request.into_gen_ai(s)));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let msgs = unwrap_ok(loose.value.messages.unwrap());
        match &msgs[0].parts[0] {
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
    fn stage2_tool_message_becomes_tool_call_response() {
        let _scope = ParseErrorScope::enter();
        let request = OpenAIChatCompletionsRequest {
            messages: Fallible::Ok(vec![OpenAIMessage {
                role: Some(Fallible::Ok("tool".into())),
                tool_call_id: Some(Fallible::Ok("call_1".into())),
                content: Some(Fallible::Ok(OpenAIMessageContent::Text("57°F".into()))),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let loose = loose_chat(with_scope(|s| request.into_gen_ai(s)));
        let msgs = unwrap_ok(loose.value.messages.unwrap());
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
        let _scope = ParseErrorScope::enter();
        let mut extra = serde_json::Map::new();
        extra.insert(
            "image_url".to_owned(),
            json!({"url":"https://example.com/cat.png", "detail":"auto"}),
        );
        let request = OpenAIChatCompletionsRequest {
            messages: Fallible::Ok(vec![OpenAIMessage {
                role: Some(Fallible::Ok("user".into())),
                content: Some(Fallible::Ok(OpenAIMessageContent::Parts(vec![
                    OpenAIContentPart {
                        r#type: Some(Fallible::Ok("image_url".into())),
                        extra,
                    },
                ]))),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let loose = loose_chat(with_scope(|s| request.into_gen_ai(s)));
        let msgs = unwrap_ok(loose.value.messages.unwrap());
        match &msgs[0].parts[0] {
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
        let _scope = ParseErrorScope::enter();
        let mut extra = serde_json::Map::new();
        extra.insert(
            "input_audio".to_owned(),
            json!({"data":"...", "format":"mp3"}),
        );
        let request = OpenAIChatCompletionsRequest {
            messages: Fallible::Ok(vec![OpenAIMessage {
                role: Some(Fallible::Ok("user".into())),
                content: Some(Fallible::Ok(OpenAIMessageContent::Parts(vec![
                    OpenAIContentPart {
                        r#type: Some(Fallible::Ok("input_audio".into())),
                        extra,
                    },
                ]))),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let loose = loose_chat(with_scope(|s| request.into_gen_ai(s)));
        assert!(
            loose
                .errors
                .iter()
                .any(|e| e.kind == ParseErrorKind::UnknownContentBlock)
        );
        let msgs = unwrap_ok(loose.value.messages.unwrap());
        match &msgs[0].parts[0] {
            GenAiPart::NanogatewayUnknown { content } => {
                let obj = content.as_object().unwrap();
                assert_eq!(obj.get("type").unwrap(), &json!("input_audio"));
                assert_eq!(
                    obj.get("input_audio").unwrap(),
                    &json!({"data":"...","format":"mp3"})
                );
            }
            other => panic!("expected NanogatewayUnknown, got {other:?}"),
        }
    }

    #[test]
    fn stage2_unknown_role_records_error_and_uses_custom() {
        let _scope = ParseErrorScope::enter();
        let request = OpenAIChatCompletionsRequest {
            messages: Fallible::Ok(vec![OpenAIMessage {
                role: Some(Fallible::Ok("alien".into())),
                content: Some(Fallible::Ok(OpenAIMessageContent::Text("hi".into()))),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let loose = loose_chat(with_scope(|s| request.into_gen_ai(s)));
        assert!(
            loose
                .errors
                .iter()
                .any(|e| e.kind == ParseErrorKind::UnknownRole)
        );
        let msgs = unwrap_ok(loose.value.messages.unwrap());
        match &msgs[0].role {
            GenAiRole::Custom(s) => assert_eq!(s, "alien"),
            other @ GenAiRole::Known(_) => panic!("expected Custom, got {other:?}"),
        }
    }

    #[test]
    fn stage2_n_of_one_is_filtered_out() {
        let _scope = ParseErrorScope::enter();
        let request = OpenAIChatCompletionsRequest {
            n: Some(Fallible::Ok(1)),
            ..Default::default()
        };
        let loose = loose_chat(with_scope(|s| request.into_gen_ai(s)));
        assert!(loose.value.choice_count.is_none());
    }

    #[test]
    fn stage2_n_greater_than_one_passes_through() {
        let _scope = ParseErrorScope::enter();
        let request = OpenAIChatCompletionsRequest {
            n: Some(Fallible::Ok(3)),
            ..Default::default()
        };
        let loose = loose_chat(with_scope(|s| request.into_gen_ai(s)));
        assert_eq!(opt_ok(&loose.value.choice_count), &3u32);
    }

    #[test]
    fn stage2_response_format_json_object_maps_to_json() {
        let _scope = ParseErrorScope::enter();
        let request = OpenAIChatCompletionsRequest {
            response_format: Some(Fallible::Ok(OpenAIResponseFormat {
                r#type: Some(Fallible::Ok("json_object".into())),
            })),
            ..Default::default()
        };
        let loose = loose_chat(with_scope(|s| request.into_gen_ai(s)));
        assert_eq!(opt_ok(&loose.value.output_type), "json");
    }

    #[test]
    fn stage2_stop_string_to_single_element_vec() {
        let _scope = ParseErrorScope::enter();
        let request = OpenAIChatCompletionsRequest {
            stop: Some(Fallible::Ok(OpenAIStop::Single("end".into()))),
            ..Default::default()
        };
        let loose = loose_chat(with_scope(|s| request.into_gen_ai(s)));
        let stops = unwrap_ok(loose.value.stop_sequences.expect("stops"));
        assert_eq!(stops.len(), 1);
        assert_eq!(stops[0], "end");
    }

    #[test]
    fn stage2_stop_array_passes_through() {
        let _scope = ParseErrorScope::enter();
        let request = OpenAIChatCompletionsRequest {
            stop: Some(Fallible::Ok(OpenAIStop::Multiple(vec![
                "a".into(),
                "b".into(),
            ]))),
            ..Default::default()
        };
        let loose = loose_chat(with_scope(|s| request.into_gen_ai(s)));
        let stops = unwrap_ok(loose.value.stop_sequences.expect("stops"));
        assert_eq!(stops.len(), 2);
    }

    // ---- End-to-end via parse_request -----------------------------------

    #[test]
    fn parse_request_field_level_failure_attaches_scope_error() {
        let bytes = br#"{
            "model":"gpt-4o",
            "messages":[],
            "temperature":"hot",
            "top_p":0.9
        }"#;
        let loose = loose_chat(parse_request_from_bytes(bytes));
        // top_p is Ok.
        assert!(loose.value.sampling.top_p.as_ref().unwrap().is_ok());
        // temperature is Err.
        assert!(loose.value.sampling.temperature.as_ref().unwrap().is_err());
        // Error reached Loose.errors via the scope.
        assert!(
            loose
                .errors
                .iter()
                .any(|e| e.kind == ParseErrorKind::UnexpectedShape)
        );
    }

    #[test]
    fn parse_request_field_name_propagates_via_arc() {
        let bytes = br#"{"temperature":"hot","messages":[]}"#;
        let loose = loose_chat(parse_request_from_bytes(bytes));
        // Mutate the field name on the embedded Fallible::Err.
        let Fallible::Err(embedded) = loose.value.sampling.temperature.as_ref().unwrap() else {
            panic!("expected Err")
        };
        embedded.set_field_name("gen_ai.request.temperature");
        // The shared Arc is also held by the entry in Loose.errors.
        assert!(
            loose
                .errors
                .iter()
                .any(|e| e.field_name() == Some("gen_ai.request.temperature".to_owned()))
        );
    }

    #[test]
    fn stage2_sampling_and_stop_and_response_format() {
        let request = OpenAIChatCompletionsRequest {
            messages: Fallible::Ok(vec![]),
            temperature: ok(0.7),
            top_p: ok(0.9),
            max_completion_tokens: ok(256),
            max_tokens: ok(128),
            frequency_penalty: ok(0.1),
            presence_penalty: ok(0.2),
            seed: ok(42),
            n: ok(3),
            stream: ok(true),
            stop: ok(OpenAIStop::Multiple(vec!["A".into(), "B".into()])),
            response_format: ok(OpenAIResponseFormat {
                r#type: ok("json_object".into()),
            }),
            ..Default::default()
        };
        let loose = loose_chat(with_scope(|s| request.into_gen_ai(s)));
        let r = loose.value;
        assert_eq!(ok_val(&r.sampling.temperature).copied(), Some(0.7));
        assert_eq!(ok_val(&r.sampling.top_p).copied(), Some(0.9));
        // max_completion_tokens wins over max_tokens
        assert_eq!(ok_val(&r.sampling.max_tokens).copied(), Some(256));
        assert_eq!(ok_val(&r.sampling.frequency_penalty).copied(), Some(0.1));
        assert_eq!(ok_val(&r.sampling.presence_penalty).copied(), Some(0.2));
        assert_eq!(ok_val(&r.seed).copied(), Some(42));
        assert_eq!(ok_val(&r.choice_count).copied(), Some(3));
        assert_eq!(ok_val(&r.stream).copied(), Some(true));
        assert_eq!(
            ok_val(&r.stop_sequences).map(Vec::as_slice),
            Some(&["A".to_owned(), "B".to_owned()][..])
        );
        assert_eq!(ok_val(&r.output_type).map(String::as_str), Some("json"));
    }

    #[test]
    fn stage2_tools_become_function_definitions() {
        let request = OpenAIChatCompletionsRequest {
            messages: Fallible::Ok(vec![]),
            tools: Some(Fallible::Ok(vec![OpenAITool {
                r#type: ok("function".into()),
                function: ok(OpenAIFunctionDef {
                    name: ok("get_weather".into()),
                    description: ok("Get the current weather".into()),
                    parameters: ok(json!({"type":"object","properties":{}})),
                }),
            }])),
            ..Default::default()
        };
        let loose = loose_chat(with_scope(|s| request.into_gen_ai(s)));
        let tools = loose.value.tool_definitions.unwrap().into_ok().unwrap();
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
            other @ GenAiToolDefinition::Generic { .. } => {
                panic!("expected Function, got {other:?}")
            }
        }
    }

    // ---- Non-streaming tool-call edge cases ------------------------------

    #[test]
    fn stage2_assistant_multiple_tool_calls_preserves_order() {
        let request = OpenAIChatCompletionsRequest {
            messages: Fallible::Ok(vec![OpenAIMessage {
                role: ok("assistant".into()),
                content: None,
                tool_calls: ok(vec![
                    OpenAIToolCall {
                        id: ok("call_1".into()),
                        r#type: ok("function".into()),
                        function: ok(OpenAIToolCallFunction {
                            name: ok("a".into()),
                            arguments: ok("{}".into()),
                        }),
                    },
                    OpenAIToolCall {
                        id: ok("call_2".into()),
                        r#type: ok("function".into()),
                        function: ok(OpenAIToolCallFunction {
                            name: ok("b".into()),
                            arguments: ok("{}".into()),
                        }),
                    },
                ]),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let loose = loose_chat(with_scope(|s| request.into_gen_ai(s)));
        let msgs = loose.value.messages.unwrap().into_ok().unwrap();
        let parts = &msgs[0].parts;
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
    fn stage2_tool_call_empty_arguments_string_yields_null() {
        let request = OpenAIChatCompletionsRequest {
            messages: Fallible::Ok(vec![OpenAIMessage {
                role: ok("assistant".into()),
                tool_calls: ok(vec![OpenAIToolCall {
                    id: ok("c".into()),
                    r#type: ok("function".into()),
                    function: ok(OpenAIToolCallFunction {
                        name: ok("ping".into()),
                        arguments: ok(String::new()),
                    }),
                }]),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let loose = loose_chat(with_scope(|s| request.into_gen_ai(s)));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let msgs = loose.value.messages.unwrap().into_ok().unwrap();
        match &msgs[0].parts[0] {
            GenAiPart::ToolCall { arguments, .. } => {
                assert_eq!(arguments, &Value::Null);
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }
    }

    #[test]
    fn stage2_tool_message_with_array_content_serializes_as_json_array() {
        let mut extra1 = serde_json::Map::new();
        extra1.insert("text".to_owned(), json!("first"));
        let mut extra2 = serde_json::Map::new();
        extra2.insert("text".to_owned(), json!("second"));
        let request = OpenAIChatCompletionsRequest {
            messages: Fallible::Ok(vec![OpenAIMessage {
                role: ok("tool".into()),
                tool_call_id: ok("c1".into()),
                content: ok(OpenAIMessageContent::Parts(vec![
                    OpenAIContentPart {
                        r#type: ok("text".into()),
                        extra: extra1,
                    },
                    OpenAIContentPart {
                        r#type: ok("text".into()),
                        extra: extra2,
                    },
                ])),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let loose = loose_chat(with_scope(|s| request.into_gen_ai(s)));
        let msgs = loose.value.messages.unwrap().into_ok().unwrap();
        match &msgs[0].parts[0] {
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
        let request = OpenAIChatCompletionsRequest {
            messages: Fallible::Ok(vec![]),
            tools: Some(Fallible::Ok(vec![
                OpenAITool {
                    r#type: ok("code_interpreter".into()),
                    function: None,
                },
                OpenAITool {
                    r#type: ok("function".into()),
                    function: ok(OpenAIFunctionDef {
                        name: ok("ok".into()),
                        description: None,
                        parameters: None,
                    }),
                },
            ])),
            ..Default::default()
        };
        let loose = loose_chat(with_scope(|s| request.into_gen_ai(s)));
        assert_eq!(loose.errors.len(), 1);
        assert_eq!(loose.errors[0].kind, ParseErrorKind::UnknownContentBlock);
        let tools = loose.value.tool_definitions.unwrap().into_ok().unwrap();
        assert_eq!(tools.len(), 1);
        match &tools[0] {
            GenAiToolDefinition::Function { name, .. } => assert_eq!(name, "ok"),
            other @ GenAiToolDefinition::Generic { .. } => {
                panic!("expected Function, got {other:?}")
            }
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
        let loose = loose_chat(parse_request_from_bytes(bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let r = loose.value;
        assert_eq!(
            ok_val(&r.model).map(String::as_str),
            Some("gpt-4o-2024-08-06")
        );
        assert_eq!(r.system_instructions.unwrap().into_ok().unwrap().len(), 1);
        assert_eq!(r.messages.unwrap().into_ok().unwrap().len(), 1);
        assert_eq!(ok_val(&r.sampling.temperature).copied(), Some(0.5));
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
        let loose = loose_chat_response(parse_response(bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let r = loose.value;
        assert_eq!(
            ok_val(&r.response_id).map(String::as_str),
            Some("chatcmpl-abc")
        );
        assert_eq!(
            ok_val(&r.response_model).map(String::as_str),
            Some("gpt-4o-2024-08-06")
        );
        assert_eq!(ok_val(&r.usage.input).copied(), Some(12));
        assert_eq!(ok_val(&r.usage.output).copied(), Some(5));
        assert!(r.usage.cache_read.is_none());
        let msgs = r.messages.unwrap().into_ok().unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].role, GenAiKnownRole::Assistant.into());
        assert_eq!(msgs[0].finish_reason, GenAiKnownFinishReason::Stop.into());
        assert_eq!(
            msgs[0].parts[0],
            GenAiPart::Text {
                content: "Hello!".into()
            }
        );
        let frs = r.finish_reasons.unwrap().into_ok().unwrap();
        assert_eq!(frs, vec![GenAiKnownFinishReason::Stop.into()]);
    }

    #[test]
    fn response_invalid_json_yields_error() {
        let loose = loose_chat_response(parse_response(b"<not json>"));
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
        let loose = loose_chat_response(parse_response(bytes));
        let r = loose.value;
        let msg = &r.messages.unwrap().into_ok().unwrap()[0];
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
        let loose = loose_chat_response(parse_response(bytes));
        assert_eq!(loose.errors.len(), 1);
        assert_eq!(loose.errors[0].kind, ParseErrorKind::MissingRequiredField);
        // Default still populated so consumers can render the field.
        assert_eq!(
            loose.value.messages.unwrap().into_ok().unwrap()[0].finish_reason,
            GenAiKnownFinishReason::Stop.into()
        );
    }

    #[test]
    fn response_unknown_finish_reason_falls_through() {
        let bytes = br#"{
            "choices":[{"finish_reason":"max_steps","message":{"role":"assistant","content":""}}]
        }"#;
        let loose = loose_chat_response(parse_response(bytes));
        assert_eq!(loose.errors.len(), 1);
        assert_eq!(loose.errors[0].kind, ParseErrorKind::UnknownFinishReason);
        assert_eq!(
            loose.value.messages.unwrap().into_ok().unwrap()[0].finish_reason,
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
        let loose = loose_chat_response(parse_response(bytes));
        let u = &loose.value.usage;
        assert_eq!(ok_val(&u.input).copied(), Some(100));
        assert_eq!(ok_val(&u.output).copied(), Some(30));
        assert_eq!(ok_val(&u.cache_read).copied(), Some(64));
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
        let loose = loose_chat_response(parse_response(bytes));
        let frs = loose
            .value
            .finish_reasons
            .clone()
            .unwrap()
            .into_ok()
            .unwrap();
        assert_eq!(
            frs,
            vec![
                GenAiKnownFinishReason::Stop.into(),
                GenAiKnownFinishReason::Length.into()
            ]
        );
        assert_eq!(loose.value.messages.unwrap().into_ok().unwrap().len(), 2);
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
        let loose = loose_chat_response(parse_response(bytes));
        let msgs = loose.value.messages.unwrap().into_ok().unwrap();
        let parts = &msgs[0].parts;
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
        let loose = loose_chat_response(parse_response(bytes));
        assert!(
            loose
                .errors
                .iter()
                .any(|e| e.kind == ParseErrorKind::MissingRequiredField)
        );
        assert_eq!(
            loose.value.messages.unwrap().into_ok().unwrap()[0].role,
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
        let loose = loose_chat_response(parse_response(bytes));
        assert!(
            loose.is_ok(),
            "system role should not error: {:?}",
            loose.errors
        );
        assert_eq!(
            loose.value.messages.unwrap().into_ok().unwrap()[0].role,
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
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let r = loose.value;
        assert_eq!(
            ok_val(&r.response_id).map(String::as_str),
            Some("chatcmpl-x")
        );
        assert_eq!(
            ok_val(&r.response_model).map(String::as_str),
            Some("gpt-4o")
        );
        let msgs = r.messages.unwrap().into_ok().unwrap();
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
        let stream_bytes = make_stream(&[
            r#"{"id":"x","model":"gpt-4o","choices":[{"index":0,"delta":{"role":"assistant","content":""}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"content":""}}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
            "[DONE]",
        ]);
        let stream_loose = loose_chat_response(parse_streaming_response(&stream_bytes));
        assert!(stream_loose.is_ok(), "errors: {:?}", stream_loose.errors);
        let stream_msgs = stream_loose.value.messages.unwrap().into_ok().unwrap();
        let stream_msg = &stream_msgs[0];
        assert_eq!(stream_msg.parts.len(), 1);
        assert_eq!(
            stream_msg.parts[0],
            GenAiPart::Text {
                content: String::new()
            }
        );

        let non_streaming_bytes = br#"{
            "id":"x",
            "model":"gpt-4o",
            "choices":[{
                "index":0,
                "finish_reason":"stop",
                "message":{"role":"assistant","content":""}
            }]
        }"#;
        let non_streaming_loose = loose_chat_response(parse_response(non_streaming_bytes));
        assert!(
            non_streaming_loose.is_ok(),
            "errors: {:?}",
            non_streaming_loose.errors
        );
        let non_streaming_msgs = non_streaming_loose
            .value
            .messages
            .unwrap()
            .into_ok()
            .unwrap();
        let non_streaming_msg = &non_streaming_msgs[0];
        assert_eq!(non_streaming_msg.parts, stream_msg.parts);
    }

    #[test]
    fn streaming_no_content_delta_yields_no_text_part() {
        let bytes = make_stream(&[
            r#"{"id":"x","choices":[{"index":0,"delta":{"role":"assistant"}}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
            "[DONE]",
        ]);
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let msgs = loose.value.messages.unwrap().into_ok().unwrap();
        let msg = &msgs[0];
        assert!(msg.parts.is_empty(), "unexpected parts: {:?}", msg.parts);
    }

    #[test]
    fn streaming_done_sentinel_skipped() {
        let bytes = b"data: [DONE]\n\n";
        let loose = loose_chat_response(parse_streaming_response(bytes));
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
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let msgs = loose.value.messages.unwrap().into_ok().unwrap();
        let msg = &msgs[0];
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
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        assert_eq!(ok_val(&loose.value.usage.input).copied(), Some(10));
        assert_eq!(ok_val(&loose.value.usage.output).copied(), Some(2));
    }

    #[test]
    fn streaming_invalid_chunk_json_doesnt_break_remainder() {
        let bytes = make_stream(&[
            r#"{"choices":[{"index":0,"delta":{"role":"assistant","content":"a"}}]}"#,
            r"{ malformed garbage ",
            r#"{"choices":[{"index":0,"delta":{"content":"b"},"finish_reason":"stop"}]}"#,
            "[DONE]",
        ]);
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        assert_eq!(loose.errors.len(), 1);
        assert_eq!(loose.errors[0].kind, ParseErrorKind::InvalidJson);
        let msgs = loose.value.messages.unwrap().into_ok().unwrap();
        let parts = &msgs[0].parts;
        assert_eq!(
            parts[0],
            GenAiPart::Text {
                content: "ab".into()
            }
        );
    }

    #[test]
    fn streaming_empty_buffer_yields_empty_loose() {
        let loose = loose_chat_response(parse_streaming_response(b""));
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
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        let msgs = loose.value.messages.clone().unwrap().into_ok().unwrap();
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
        let frs = loose.value.finish_reasons.unwrap().into_ok().unwrap();
        assert_eq!(frs.len(), 2);
    }

    #[test]
    fn streaming_refusal_concatenates_across_chunks() {
        let bytes = make_stream(&[
            r#"{"id":"x","choices":[{"index":0,"delta":{"role":"assistant","refusal":"I can't"}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"refusal":" help with that."}}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"content_filter"}]}"#,
            "[DONE]",
        ]);
        let scope = ParseErrorScope::enter();
        let stream = OpenAIChatCompletionsStream::loose_parse(&bytes, &scope);
        let _ = scope.drain();
        let aggregated = aggregate_chunks(stream.chunks);
        let choices = aggregated.choices.into_ok().expect("choices Ok");
        let choice = &choices[0];
        let msg = choice
            .message
            .as_ref()
            .and_then(Fallible::as_ok)
            .expect("message present");
        assert_eq!(
            msg.refusal
                .as_ref()
                .and_then(Fallible::as_ok)
                .map(String::as_str),
            Some("I can't help with that.")
        );
    }

    #[test]
    fn streaming_partial_buffer_no_done_still_aggregates() {
        let bytes = make_stream(&[
            r#"{"id":"x","model":"gpt-4o","choices":[{"index":0,"delta":{"role":"assistant","content":"hello"}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"content":" world"}}]}"#,
        ]);
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        let msgs = loose.value.messages.unwrap().into_ok().unwrap();
        let msg = &msgs[0];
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
        let bytes = make_stream(&[
            r#"{"id":"x","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"f1","arguments":""}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"id":"call_b","type":"function","function":{"name":"f2","arguments":""}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"a\":1}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"function":{"arguments":"{\"b\":2}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            "[DONE]",
        ]);
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let msgs = loose.value.messages.unwrap().into_ok().unwrap();
        let parts = &msgs[0].parts;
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
        let bytes = make_stream(&[
            r#"{"id":"x","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"call_z","type":"function","function":{"name":"do_thing"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"k\":"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"v\"}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            "[DONE]",
        ]);
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let msgs = loose.value.messages.unwrap().into_ok().unwrap();
        match &msgs[0].parts[0] {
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
        let bytes = make_stream(&[
            r#"{"id":"x","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"id":"call_q","type":"function","function":{"name":"f","arguments":""}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"function":{"arguments":"{\"x\":1}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            "[DONE]",
        ]);
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        let msgs = loose.value.messages.unwrap().into_ok().unwrap();
        let parts = &msgs[0].parts;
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
        let bytes = make_stream(&[
            r#"{"id":"x","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"c","type":"function","function":{"name":"f","arguments":"{\"a\":"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"1"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            "[DONE]",
        ]);
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        assert_eq!(loose.errors.len(), 1);
        assert_eq!(
            loose.errors[0].kind,
            ParseErrorKind::ToolCallArgumentsNotJson
        );
        let msgs = loose.value.messages.unwrap().into_ok().unwrap();
        match &msgs[0].parts[0] {
            GenAiPart::ToolCall { arguments, .. } => {
                assert_eq!(arguments, &Value::String("{\"a\":1".into()));
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }
    }

    #[test]
    fn streaming_content_and_tool_calls_in_same_choice() {
        let bytes = make_stream(&[
            r#"{"id":"x","choices":[{"index":0,"delta":{"role":"assistant","content":"Let me check"}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"content":" the weather."}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c","type":"function","function":{"name":"get_weather","arguments":"{}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            "[DONE]",
        ]);
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        let msgs = loose.value.messages.unwrap().into_ok().unwrap();
        let parts = &msgs[0].parts;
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
        let bytes = make_stream(&[
            r#"{"id":"first","model":"gpt-4o","created":1700000000,"choices":[{"index":0,"delta":{"role":"assistant","content":"hi"}}]}"#,
            r#"{"id":"second","model":"different","created":1800000000,"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
            "[DONE]",
        ]);
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        assert_eq!(
            ok_val(&loose.value.response_id).map(String::as_str),
            Some("first")
        );
        assert_eq!(
            ok_val(&loose.value.response_model).map(String::as_str),
            Some("gpt-4o")
        );
    }

    #[test]
    fn streaming_finish_reason_last_write_wins_per_choice() {
        let bytes = make_stream(&[
            r#"{"id":"x","choices":[{"index":0,"delta":{"role":"assistant","content":"a"},"finish_reason":"length"}]}"#,
            r#"{"choices":[{"index":0,"delta":{"content":"b"},"finish_reason":"stop"}]}"#,
            "[DONE]",
        ]);
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        let msgs = loose.value.messages.unwrap().into_ok().unwrap();
        let msg = &msgs[0];
        assert_eq!(msg.finish_reason, GenAiKnownFinishReason::Stop.into());
    }

    #[test]
    fn streaming_usage_last_write_wins() {
        let bytes = make_stream(&[
            r#"{"id":"x","choices":[{"index":0,"delta":{"role":"assistant","content":"hi"}}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}"#,
            "[DONE]",
        ]);
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        assert_eq!(ok_val(&loose.value.usage.input).copied(), Some(10));
        assert_eq!(ok_val(&loose.value.usage.output).copied(), Some(5));
    }

    #[test]
    fn streaming_tool_call_no_args_streamed_yields_null() {
        let bytes = make_stream(&[
            r#"{"id":"x","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"c","type":"function","function":{"name":"noop"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            "[DONE]",
        ]);
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let msgs = loose.value.messages.unwrap().into_ok().unwrap();
        match &msgs[0].parts[0] {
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
        let bytes = make_stream(&[
            r#"{"id":"x","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":2,"id":"c2","type":"function","function":{"name":"third","arguments":"{}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c0","type":"function","function":{"name":"first","arguments":"{}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"id":"c1","type":"function","function":{"name":"second","arguments":"{}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            "[DONE]",
        ]);
        let loose = loose_chat_response(parse_streaming_response(&bytes));
        let msgs = loose.value.messages.unwrap().into_ok().unwrap();
        let parts = &msgs[0].parts;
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
}
