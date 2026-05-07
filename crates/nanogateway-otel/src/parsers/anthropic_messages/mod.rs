//! Anthropic Messages parser — request, non-streaming response, streaming.
//!
//! Three things make this parser bigger than OpenAI's:
//!
//! 1. `system` is a top-level field (string OR array), not a message role.
//! 2. Tool calls and results are content blocks (`tool_use`, `tool_result`)
//!    inside assistant/user messages — not separate roles.
//! 3. Streaming uses named SSE events with explicit content-block lifecycle
//!    (`content_block_start` / `content_block_delta` / `content_block_stop`),
//!    so the aggregator runs a small state machine indexed by block index.
//!
//! The mapping into OTel `RequestParts` / `ResponseParts` reuses the same
//! `GenAi*` types as the OpenAI parser; the differences are all on the
//! Anthropic side.

pub mod types;

use crate::extractor::{IntoGenAi, loose_parse};
use crate::loose::{Loose, ParseError, ParseErrorKind};
use crate::parsers::shared::{Context, role_to_genai, sse};
use crate::parts::{RequestParts, ResponseParts, SamplingParams, TokenUsage};
use nanogateway_genai_types::{
    GenAiFinishReason, GenAiInputMessage, GenAiKnownFinishReason, GenAiKnownModality,
    GenAiKnownRole, GenAiOutputMessage, GenAiPart, GenAiToolDefinition,
};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

pub use types::{
    AnthropicContent, AnthropicContentBlock, AnthropicMessage, AnthropicMessagesRequest,
    AnthropicMessagesResponse, AnthropicStreamEvent, AnthropicSystem, AnthropicTool,
    AnthropicUsage, ContentBlockDelta, ContentBlockDeltaInner, ContentBlockStart, ContentBlockStop,
    MessageDelta, MessageDeltaInner, MessageStart, MessageStartPayload, StreamError,
};

// =============================================================================
// Stage 2: typed mirrors -> OTel parts
// (Stage 1 is `loose_parse` in `crate::extractor`.)
// =============================================================================

impl IntoGenAi<RequestParts> for AnthropicMessagesRequest {
    fn into_gen_ai(self, ctx: &Context, errors: &mut Vec<ParseError>) -> RequestParts {
        let sampling = SamplingParams {
            temperature: self.temperature,
            top_p: self.top_p,
            top_k: self.top_k.map(|k| k as f64),
            max_tokens: self.max_tokens,
            // Anthropic has no frequency/presence penalties.
            frequency_penalty: None,
            presence_penalty: None,
        };

        let system_instructions = self
            .system
            .map(|s| {
                let sys_ctx = ctx.with_field("system");
                match s {
                    AnthropicSystem::Text(t) => vec![GenAiPart::Text { content: t }],
                    AnthropicSystem::Blocks(blocks) => blocks
                        .into_iter()
                        .enumerate()
                        .map(|(i, b)| convert_content_block(b, &sys_ctx.with_index(i), errors))
                        .collect(),
                }
            })
            .filter(|p: &Vec<GenAiPart>| !p.is_empty());

        let mut messages: Vec<GenAiInputMessage> = Vec::new();
        let messages_ctx = ctx.with_field("messages");
        for (i, msg) in self.messages.into_iter().enumerate() {
            let msg_ctx = messages_ctx.with_index(i);
            let role = role_to_genai(
                msg.role.as_deref().unwrap_or(""),
                GenAiKnownRole::User,
                &msg_ctx.with_field("role"),
                errors,
            );
            let parts = match msg.content {
                Some(AnthropicContent::Text(t)) => vec![GenAiPart::Text { content: t }],
                Some(AnthropicContent::Blocks(blocks)) => {
                    let content_ctx = msg_ctx.with_field("content");
                    blocks
                        .into_iter()
                        .enumerate()
                        .map(|(j, b)| convert_content_block(b, &content_ctx.with_index(j), errors))
                        .collect()
                }
                None => Vec::new(),
            };
            messages.push(GenAiInputMessage {
                role,
                parts,
                name: None,
            });
        }

        let tool_definitions = self.tools.map(|tools| {
            let tools_ctx = ctx.with_field("tools");
            tools
                .into_iter()
                .enumerate()
                .map(|(i, t)| convert_tool(t, &tools_ctx.with_index(i)))
                .collect()
        });

        RequestParts {
            model: self.model,
            messages: Some(messages).filter(|m| !m.is_empty()),
            system_instructions,
            tool_definitions,
            sampling,
            stream: self.stream,
            // Anthropic Messages doesn't expose a request-level seed.
            seed: None,
            stop_sequences: self.stop_sequences,
            // Anthropic doesn't have an `n` choice-count parameter (always 1).
            choice_count: None,
            // Anthropic doesn't expose `response_format`.
            output_type: None,
            tool_choice: self.tool_choice,
            request_metadata: self.metadata,
            reasoning: self.thinking,
        }
    }
}

impl IntoGenAi<ResponseParts> for AnthropicMessagesResponse {
    fn into_gen_ai(self, ctx: &Context, errors: &mut Vec<ParseError>) -> ResponseParts {
        let usage = self
            .usage
            .map(|u| TokenUsage {
                input: u.input_tokens,
                output: u.output_tokens,
                cache_creation: u.cache_creation_input_tokens,
                cache_read: u.cache_read_input_tokens,
            })
            .unwrap_or_default();

        let role = role_to_genai(
            self.role.as_deref().unwrap_or("assistant"),
            GenAiKnownRole::Assistant,
            &ctx.with_field("role"),
            errors,
        );
        let content_ctx = ctx.with_field("content");
        let parts: Vec<GenAiPart> = self
            .content
            .into_iter()
            .enumerate()
            .map(|(i, b)| convert_content_block(b, &content_ctx.with_index(i), errors))
            .collect();

        let finish_reason = stop_reason_to_genai(
            self.stop_reason.as_deref(),
            &ctx.with_field("stop_reason"),
            errors,
        );

        // Anthropic returns one message per response (no `n`). Skip the
        // synthetic message if the response carries no id and no content —
        // typical of a stage-1 JSON failure or an empty stream — so a
        // failed parse stays failed instead of looking like a partial.
        let (messages, finish_reasons) = if parts.is_empty() && self.id.is_none() {
            (None, None)
        } else {
            (
                Some(vec![GenAiOutputMessage {
                    role,
                    parts,
                    finish_reason: finish_reason.clone(),
                    name: None,
                }]),
                Some(vec![finish_reason]),
            )
        };

        ResponseParts {
            messages,
            response_id: self.id,
            response_model: self.model,
            finish_reasons,
            usage,
        }
    }
}

// =============================================================================
// Streaming response — SSE events → state machine → ResponseParts
// =============================================================================

#[derive(Debug, Default)]
pub struct AnthropicMessagesStream {
    pub events: Vec<AnthropicStreamEvent>,
    /// Stage-1 errors from `data:` payloads that didn't deserialize.
    pub stage1_errors: Vec<ParseError>,
}

impl AnthropicMessagesStream {
    /// Stage 1: tokenize the SSE buffer and JSON-parse each `data:` payload
    /// into an [`AnthropicStreamEvent`]. Per-event JSON failures are
    /// collected into `stage1_errors` rather than failing the whole parse.
    pub fn loose_parse(bytes: &[u8]) -> Loose<Self> {
        let sse_events = sse::parse_events(bytes);
        let mut events = Vec::new();
        let mut errors = Vec::new();

        for sse_event in sse_events {
            if sse_event.data.is_empty() {
                continue;
            }
            match serde_json::from_str::<AnthropicStreamEvent>(&sse_event.data) {
                Ok(ev) => events.push(ev),
                Err(e) => errors.push(ParseError::with_context(
                    ParseErrorKind::InvalidJson,
                    format!("anthropic stream event: {e}"),
                )),
            }
        }

        Loose {
            value: Self {
                events,
                stage1_errors: errors,
            },
            errors: Vec::new(),
        }
    }
}

impl IntoGenAi<ResponseParts> for AnthropicMessagesStream {
    fn into_gen_ai(self, ctx: &Context, errors: &mut Vec<ParseError>) -> ResponseParts {
        errors.extend(self.stage1_errors);
        let aggregated = aggregate_stream(self.events, ctx, errors);
        aggregated.into_gen_ai(ctx, errors)
    }
}

/// Two-stage convenience entry points used by `parsers/mod.rs`. Stage-1
/// shape errors at the top level pick up a JSON path from
/// [`loose_parse`]; per-field stage-1 failures (wrapped in
/// `Fallible::Err`) get their path during stage 2 by walking the typed
/// mirror with a [`Context`].
pub fn parse_request(bytes: &[u8]) -> Loose<RequestParts> {
    let stage1 = loose_parse::<AnthropicMessagesRequest>(bytes);
    let mut errors = stage1.errors;
    let value = stage1.value.into_gen_ai(&Context::new(), &mut errors);
    Loose { value, errors }
}

pub fn parse_response(bytes: &[u8]) -> Loose<ResponseParts> {
    let stage1 = loose_parse::<AnthropicMessagesResponse>(bytes);
    let mut errors = stage1.errors;
    let value = stage1.value.into_gen_ai(&Context::new(), &mut errors);
    Loose { value, errors }
}

pub fn parse_streaming_response(bytes: &[u8]) -> Loose<ResponseParts> {
    let stage1 = AnthropicMessagesStream::loose_parse(bytes);
    let mut errors = stage1.errors;
    let value = stage1.value.into_gen_ai(&Context::new(), &mut errors);
    Loose { value, errors }
}

// =============================================================================
// Streaming aggregation
// =============================================================================

/// Per-block accumulator. `text` accumulates `text_delta`s; `tool_use_args`
/// accumulates `input_json_delta` partials and JSON-parses once on
/// `content_block_stop` (or at the very end if no stop event arrived).
#[derive(Debug, Default)]
struct BlockAcc {
    /// The original `content_block` from `content_block_start`. Holds the
    /// type/id/name fields the deltas don't repeat.
    seed: AnthropicContentBlock,
    text: String,
    tool_use_args: String,
    thinking: String,
}

/// Run the Anthropic streaming state machine and produce a fully-formed
/// non-streaming response. Reusing the response type means the existing
/// `IntoGenAi<ResponseParts>` impl handles the actual OTel mapping.
fn aggregate_stream(
    events: Vec<AnthropicStreamEvent>,
    ctx: &Context,
    errors: &mut Vec<ParseError>,
) -> AnthropicMessagesResponse {
    let mut id = None;
    let mut model = None;
    let mut role = None;
    let mut stop_reason = None;
    let mut stop_sequence = None;
    // Usage may arrive partially in `message_start` (input_tokens) and
    // again in `message_delta` (output_tokens, cache_*). We merge fields
    // rather than last-write-wins.
    let mut input_tokens: Option<i64> = None;
    let mut output_tokens: Option<i64> = None;
    let mut cache_creation: Option<i64> = None;
    let mut cache_read: Option<i64> = None;
    let mut blocks: BTreeMap<u32, BlockAcc> = BTreeMap::new();

    for event in events {
        match event {
            AnthropicStreamEvent::MessageStart(MessageStart { message: Some(m) }) => {
                if id.is_none() {
                    id = m.id;
                }
                if model.is_none() {
                    model = m.model;
                }
                if role.is_none() {
                    role = m.role;
                }
                if let Some(u) = m.usage {
                    if u.input_tokens.is_some() {
                        input_tokens = u.input_tokens;
                    }
                    if u.output_tokens.is_some() {
                        output_tokens = u.output_tokens;
                    }
                    if u.cache_creation_input_tokens.is_some() {
                        cache_creation = u.cache_creation_input_tokens;
                    }
                    if u.cache_read_input_tokens.is_some() {
                        cache_read = u.cache_read_input_tokens;
                    }
                }
            }
            AnthropicStreamEvent::ContentBlockStart(ContentBlockStart {
                index: Some(idx),
                content_block: Some(cb),
            }) => {
                blocks.insert(
                    idx,
                    BlockAcc {
                        seed: cb,
                        ..Default::default()
                    },
                );
            }
            AnthropicStreamEvent::ContentBlockDelta(ContentBlockDelta {
                index: Some(idx),
                delta: Some(delta),
            }) => {
                let acc = blocks.entry(idx).or_default();
                let dtype = delta.r#type.as_deref().unwrap_or("");
                match dtype {
                    "text_delta" => {
                        if let Some(s) = delta.extra.get("text").and_then(Value::as_str) {
                            acc.text.push_str(s);
                        }
                    }
                    "input_json_delta" => {
                        if let Some(s) = delta.extra.get("partial_json").and_then(Value::as_str) {
                            acc.tool_use_args.push_str(s);
                        }
                    }
                    "thinking_delta" => {
                        if let Some(s) = delta.extra.get("thinking").and_then(Value::as_str) {
                            acc.thinking.push_str(s);
                        }
                    }
                    // `signature_delta` (extended-thinking sig), unknown types,
                    // etc. are tolerated silently — the seed block carries
                    // whatever fields were known.
                    _ => {}
                }
            }
            AnthropicStreamEvent::MessageDelta(MessageDelta { delta, usage }) => {
                if let Some(d) = delta {
                    if d.stop_reason.is_some() {
                        stop_reason = d.stop_reason;
                    }
                    if d.stop_sequence.is_some() {
                        stop_sequence = d.stop_sequence;
                    }
                }
                if let Some(u) = usage {
                    if u.output_tokens.is_some() {
                        output_tokens = u.output_tokens;
                    }
                    if u.cache_creation_input_tokens.is_some() {
                        cache_creation = u.cache_creation_input_tokens;
                    }
                    if u.cache_read_input_tokens.is_some() {
                        cache_read = u.cache_read_input_tokens;
                    }
                }
            }
            AnthropicStreamEvent::Error(e) => {
                let msg = e
                    .error
                    .as_ref()
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "anthropic stream error".to_owned());
                errors.push(ctx.error(ParseErrorKind::Other, msg));
            }
            // `content_block_stop`, `message_stop`, `ping`, and `Unknown`
            // carry no information we need to record.
            _ => {}
        }
    }

    let usage = if input_tokens.is_some()
        || output_tokens.is_some()
        || cache_creation.is_some()
        || cache_read.is_some()
    {
        Some(AnthropicUsage {
            input_tokens,
            output_tokens,
            cache_creation_input_tokens: cache_creation,
            cache_read_input_tokens: cache_read,
        })
    } else {
        None
    };

    // Materialize each accumulated block back into an
    // `AnthropicContentBlock` so the existing non-streaming
    // `IntoGenAi<ResponseParts>` does the OTel mapping.
    let content_ctx = ctx.with_field("content");
    let content: Vec<AnthropicContentBlock> = blocks
        .into_values()
        .enumerate()
        .map(|(i, acc)| materialize_block(acc, &content_ctx.with_index(i), errors))
        .collect();

    AnthropicMessagesResponse {
        id,
        r#type: Some("message".to_owned()),
        role,
        model,
        content,
        stop_reason,
        stop_sequence,
        usage,
    }
}

/// Re-emit a `BlockAcc` as a plain `AnthropicContentBlock` matching the
/// non-streaming response shape. For text and thinking blocks we set the
/// content field to the accumulated string; for tool_use we install the
/// concatenated arguments string into `input` (the non-streaming parser
/// will JSON-parse it during mapping).
fn materialize_block(
    acc: BlockAcc,
    ctx: &Context,
    errors: &mut Vec<ParseError>,
) -> AnthropicContentBlock {
    let mut out = acc.seed;
    let block_type = out.r#type.as_deref().unwrap_or("").to_owned();
    match block_type.as_str() {
        "text" => {
            // Replace the seed's `text` with the accumulated string. Seed
            // typically has `text: ""` from `content_block_start`.
            out.extra.insert("text".to_owned(), Value::String(acc.text));
        }
        "tool_use" => {
            // `input` arrives as `{}` on start; deltas concatenate a JSON
            // string into `tool_use_args`. Parse once here so the
            // non-streaming mapper sees a Value, not a string.
            let parsed = if acc.tool_use_args.is_empty() {
                out.extra
                    .get("input")
                    .cloned()
                    .unwrap_or(Value::Object(Map::new()))
            } else {
                match serde_json::from_str(&acc.tool_use_args) {
                    Ok(v) => v,
                    Err(_) => {
                        // Truncated / corrupt streams can leave `input_json_delta`
                        // chunks that don't form valid JSON. Surface this the
                        // same way the OpenAI parser does, so downstream
                        // parse-status logic doesn't treat the partial as clean.
                        errors.push(ctx.error(
                            ParseErrorKind::ToolCallArgumentsNotJson,
                            acc.tool_use_args.clone(),
                        ));
                        Value::String(acc.tool_use_args)
                    }
                }
            };
            out.extra.insert("input".to_owned(), parsed);
        }
        "thinking" => {
            out.extra
                .insert("thinking".to_owned(), Value::String(acc.thinking));
        }
        _ => {
            // Unknown block type — seed flows through untouched.
        }
    }
    out
}

// =============================================================================
// Helpers — content block conversion + role/finish_reason mapping
// =============================================================================

/// Map an Anthropic tool definition to the OTel-shaped `GenAiToolDefinition`.
///
/// Custom tools (no `type`, or `type: "custom"`) become `Function`. Server /
/// provider tools (`type: "web_search_..."`, `"bash_..."`, `"computer_..."`,
/// etc.) become `Generic` so the `type` discriminator and any tool-specific
/// configuration round-trip into telemetry rather than being silently
/// flattened into `Function`.
fn convert_tool(tool: AnthropicTool, _ctx: &Context) -> GenAiToolDefinition {
    let AnthropicTool {
        r#type,
        name,
        description,
        input_schema,
        mut extra,
    } = tool;
    let name = name.unwrap_or_default();
    let is_custom = matches!(r#type.as_deref(), None | Some("custom"));
    if is_custom {
        return GenAiToolDefinition::Function {
            name,
            description,
            parameters: input_schema,
        };
    }
    // Provider tool. Re-fold description/input_schema (when present) into
    // `extra` so the Generic variant carries the full wire shape.
    if let Some(d) = description {
        extra.insert("description".to_owned(), Value::String(d));
    }
    if let Some(s) = input_schema {
        extra.insert("input_schema".to_owned(), s);
    }
    GenAiToolDefinition::Generic {
        // Safe: `is_custom` rules out None.
        r#type: r#type.unwrap_or_default(),
        name,
        extra,
    }
}

fn convert_content_block(
    block: AnthropicContentBlock,
    ctx: &Context,
    errors: &mut Vec<ParseError>,
) -> GenAiPart {
    let block_type = block.r#type.as_deref().unwrap_or("").to_owned();
    let mut extra = block.extra;
    match block_type.as_str() {
        "text" => GenAiPart::Text {
            content: extra
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        },
        "image" => convert_image(extra, ctx, errors),
        "tool_use" => GenAiPart::ToolCall {
            id: extra.get("id").and_then(Value::as_str).map(str::to_owned),
            name: extra
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            arguments: extra.remove("input").unwrap_or(Value::Null),
        },
        "tool_result" => GenAiPart::ToolCallResponse {
            id: extra
                .get("tool_use_id")
                .and_then(Value::as_str)
                .map(str::to_owned),
            response: tool_result_response(extra.remove("content")),
        },
        "thinking" => GenAiPart::Reasoning {
            content: extra
                .get("thinking")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        },
        other => {
            errors.push(ctx.error(ParseErrorKind::UnknownContentBlock, other.to_owned()));
            // Preserve the original shape for diagnostic value.
            if !block_type.is_empty() {
                extra.insert("type".to_owned(), Value::String(block_type));
            }
            GenAiPart::NanogatewayUnknown {
                content: Value::Object(extra),
            }
        }
    }
}

/// Anthropic image: `{type:"image", source:{type:"base64",media_type:"...",data:"..."} | {type:"url",url:"..."}}`.
fn convert_image(
    mut extra: Map<String, Value>,
    ctx: &Context,
    errors: &mut Vec<ParseError>,
) -> GenAiPart {
    let source = extra.remove("source");
    match source {
        Some(Value::Object(mut src)) => {
            let src_type = src
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let media_type = src
                .get("media_type")
                .and_then(Value::as_str)
                .map(str::to_owned);
            match src_type.as_str() {
                "base64" => GenAiPart::Blob {
                    modality: GenAiKnownModality::Image.into(),
                    mime_type: media_type,
                    content: src
                        .get("data")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                },
                "url" => GenAiPart::Uri {
                    modality: GenAiKnownModality::Image.into(),
                    mime_type: media_type,
                    uri: src
                        .get("url")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                },
                other => {
                    errors.push(ctx.error(
                        ParseErrorKind::UnknownContentBlock,
                        format!("anthropic image source type `{other}`"),
                    ));
                    src.insert("type".to_owned(), Value::String(other.to_owned()));
                    extra.insert("source".to_owned(), Value::Object(src));
                    extra.insert("type".to_owned(), Value::String("image".to_owned()));
                    GenAiPart::NanogatewayUnknown {
                        content: Value::Object(extra),
                    }
                }
            }
        }
        _ => {
            errors.push(
                ctx.with_field("source")
                    .error_at_path(ParseErrorKind::MissingRequiredField),
            );
            extra.insert("type".to_owned(), Value::String("image".to_owned()));
            GenAiPart::NanogatewayUnknown {
                content: Value::Object(extra),
            }
        }
    }
}

/// Anthropic `tool_result.content` can be a string OR an array of content
/// blocks (text/image). Reduce to a single Value for `ToolCallResponse.response`.
fn tool_result_response(content: Option<Value>) -> Value {
    match content {
        Some(v) => v,
        None => Value::Null,
    }
}

fn stop_reason_to_genai(
    reason: Option<&str>,
    ctx: &Context,
    errors: &mut Vec<ParseError>,
) -> GenAiFinishReason {
    match reason {
        // `end_turn` is the model finishing of its own accord. `stop_sequence`
        // is when the caller's `stop_sequences` matched. Both → Stop.
        Some("end_turn") | Some("stop_sequence") => GenAiKnownFinishReason::Stop.into(),
        Some("max_tokens") => GenAiKnownFinishReason::Length.into(),
        Some("tool_use") => GenAiKnownFinishReason::ToolCall.into(),
        // Anthropic doesn't emit a content_filter stop reason as of v1
        // (refusals are a content block, not a stop reason). Default to
        // Stop on absent — not a partial response, just no explicit reason.
        None => GenAiKnownFinishReason::Stop.into(),
        Some(other) => {
            errors.push(ctx.error(ParseErrorKind::UnknownFinishReason, other.to_owned()));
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
    use serde_json::json;

    /// Test-only adapter: drive an [`IntoGenAi`] impl with a fresh
    /// [`Context`] and an empty error sink, returning the result wrapped
    /// in a [`Loose`] so existing assertions on `loose.value` /
    /// `loose.errors` keep working.
    #[allow(dead_code)] // not all anthropic tests reach for this helper
    fn into_gen_ai_loose<S, T>(input: S) -> Loose<T>
    where
        S: IntoGenAi<T>,
    {
        let mut errors = Vec::new();
        let value = input.into_gen_ai(&Context::new(), &mut errors);
        Loose { value, errors }
    }

    // ---- Request ----------------------------------------------------------

    #[test]
    fn request_minimal() {
        let bytes = br#"{
            "model": "claude-3-5-sonnet-20241022",
            "max_tokens": 1024,
            "messages": [{"role":"user","content":"hi"}]
        }"#;
        let loose = parse_request(bytes);
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let r = loose.value;
        assert_eq!(r.model.as_deref(), Some("claude-3-5-sonnet-20241022"));
        assert_eq!(r.sampling.max_tokens, Some(1024));
        let msgs = r.messages.unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].role, GenAiKnownRole::User.into());
        assert_eq!(
            msgs[0].parts[0],
            GenAiPart::Text {
                content: "hi".into()
            }
        );
    }

    #[test]
    fn request_system_string() {
        let bytes = br#"{"model":"x","max_tokens":1,"system":"be terse","messages":[]}"#;
        let loose = parse_request(bytes);
        let sys = loose.value.system_instructions.unwrap();
        assert_eq!(sys.len(), 1);
        assert_eq!(
            sys[0],
            GenAiPart::Text {
                content: "be terse".into()
            }
        );
    }

    #[test]
    fn request_system_blocks() {
        let bytes = br#"{
            "model":"x","max_tokens":1,
            "system":[
                {"type":"text","text":"line one"},
                {"type":"text","text":"line two"}
            ],
            "messages":[]
        }"#;
        let loose = parse_request(bytes);
        let sys = loose.value.system_instructions.unwrap();
        assert_eq!(sys.len(), 2);
    }

    #[test]
    fn request_tool_use_in_assistant_message() {
        let bytes = br#"{
            "model":"x","max_tokens":1,
            "messages":[{
                "role":"assistant",
                "content":[
                    {"type":"text","text":"sure"},
                    {"type":"tool_use","id":"toolu_1","name":"get_weather","input":{"city":"Paris"}}
                ]
            }]
        }"#;
        let loose = parse_request(bytes);
        let msgs = loose.value.messages.unwrap();
        assert_eq!(msgs[0].parts.len(), 2);
        match &msgs[0].parts[1] {
            GenAiPart::ToolCall {
                id,
                name,
                arguments,
            } => {
                assert_eq!(id.as_deref(), Some("toolu_1"));
                assert_eq!(name, "get_weather");
                assert_eq!(arguments, &json!({"city":"Paris"}));
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }
    }

    #[test]
    fn request_tool_result_in_user_message() {
        let bytes = br#"{
            "model":"x","max_tokens":1,
            "messages":[{
                "role":"user",
                "content":[
                    {"type":"tool_result","tool_use_id":"toolu_1","content":"57F"}
                ]
            }]
        }"#;
        let loose = parse_request(bytes);
        let parts = &loose.value.messages.unwrap()[0].parts;
        match &parts[0] {
            GenAiPart::ToolCallResponse { id, response } => {
                assert_eq!(id.as_deref(), Some("toolu_1"));
                assert_eq!(response, &json!("57F"));
            }
            other => panic!("expected ToolCallResponse, got {other:?}"),
        }
    }

    #[test]
    fn request_image_base64_maps_to_blob() {
        let bytes = br#"{
            "model":"x","max_tokens":1,
            "messages":[{
                "role":"user",
                "content":[{
                    "type":"image",
                    "source":{"type":"base64","media_type":"image/png","data":"AAAA"}
                }]
            }]
        }"#;
        let loose = parse_request(bytes);
        let parts = &loose.value.messages.unwrap()[0].parts;
        match &parts[0] {
            GenAiPart::Blob {
                modality,
                mime_type,
                content,
            } => {
                assert!(matches!(
                    modality,
                    nanogateway_genai_types::GenAiModality::Known(GenAiKnownModality::Image)
                ));
                assert_eq!(mime_type.as_deref(), Some("image/png"));
                assert_eq!(content, "AAAA");
            }
            other => panic!("expected Blob, got {other:?}"),
        }
    }

    #[test]
    fn request_image_url_maps_to_uri() {
        let bytes = br#"{
            "model":"x","max_tokens":1,
            "messages":[{
                "role":"user",
                "content":[{
                    "type":"image",
                    "source":{"type":"url","url":"https://example.com/cat.png"}
                }]
            }]
        }"#;
        let loose = parse_request(bytes);
        let parts = &loose.value.messages.unwrap()[0].parts;
        match &parts[0] {
            GenAiPart::Uri { uri, .. } => assert_eq!(uri, "https://example.com/cat.png"),
            other => panic!("expected Uri, got {other:?}"),
        }
    }

    #[test]
    fn request_tools_map_to_function_definitions() {
        let bytes = br#"{
            "model":"x","max_tokens":1,
            "messages":[],
            "tools":[
                {"name":"get_weather","description":"Get weather","input_schema":{"type":"object"}}
            ]
        }"#;
        let loose = parse_request(bytes);
        let tools = loose.value.tool_definitions.unwrap();
        assert_eq!(tools.len(), 1);
        match &tools[0] {
            GenAiToolDefinition::Function {
                name,
                description,
                parameters,
            } => {
                assert_eq!(name, "get_weather");
                assert_eq!(description.as_deref(), Some("Get weather"));
                assert_eq!(parameters.as_ref().unwrap(), &json!({"type":"object"}));
            }
            other => panic!("expected Function, got {other:?}"),
        }
    }

    #[test]
    fn request_provider_tool_round_trips_as_generic() {
        // Server tool — `type` is set, no `input_schema`. Must round-trip
        // through `GenAiToolDefinition::Generic` so the type discriminator
        // survives.
        let bytes = br#"{
            "model":"x","max_tokens":1,
            "messages":[],
            "tools":[
                {
                    "type":"web_search_20250305",
                    "name":"web_search",
                    "max_uses":5,
                    "user_location":{"type":"approximate","city":"Paris"}
                }
            ]
        }"#;
        let loose = parse_request(bytes);
        let tools = loose.value.tool_definitions.unwrap();
        assert_eq!(tools.len(), 1);
        match &tools[0] {
            GenAiToolDefinition::Generic {
                r#type,
                name,
                extra,
            } => {
                assert_eq!(r#type, "web_search_20250305");
                assert_eq!(name, "web_search");
                assert_eq!(extra.get("max_uses"), Some(&json!(5)));
                assert_eq!(
                    extra.get("user_location"),
                    Some(&json!({"type":"approximate","city":"Paris"})),
                );
            }
            other => panic!("expected Generic, got {other:?}"),
        }
    }

    #[test]
    fn request_explicit_custom_tool_type_still_function() {
        // Some Anthropic SDKs include `"type": "custom"` on user-defined tools.
        // Must still map to Function (not Generic).
        let bytes = br#"{
            "model":"x","max_tokens":1,
            "messages":[],
            "tools":[
                {"type":"custom","name":"f","description":"d","input_schema":{"type":"object"}}
            ]
        }"#;
        let loose = parse_request(bytes);
        match &loose.value.tool_definitions.unwrap()[0] {
            GenAiToolDefinition::Function { name, .. } => assert_eq!(name, "f"),
            other => panic!("expected Function, got {other:?}"),
        }
    }

    #[test]
    fn request_thinking_metadata_tool_choice_propagate() {
        let bytes = br#"{
            "model":"x","max_tokens":1,
            "messages":[],
            "thinking":{"type":"enabled","budget_tokens":8192},
            "metadata":{"user_id":"abc-123"},
            "tool_choice":{"type":"tool","name":"get_weather"}
        }"#;
        let loose = parse_request(bytes);
        let r = loose.value;
        assert_eq!(
            r.reasoning,
            Some(json!({"type":"enabled","budget_tokens":8192})),
        );
        assert_eq!(r.request_metadata, Some(json!({"user_id":"abc-123"})));
        assert_eq!(
            r.tool_choice,
            Some(json!({"type":"tool","name":"get_weather"})),
        );
    }

    #[test]
    fn request_top_k_promotes_to_f64() {
        let bytes = br#"{"model":"x","max_tokens":1,"top_k":40,"messages":[]}"#;
        let loose = parse_request(bytes);
        assert_eq!(loose.value.sampling.top_k, Some(40.0));
    }

    #[test]
    fn request_unknown_content_block_records_error() {
        let bytes = br#"{
            "model":"x","max_tokens":1,
            "messages":[{
                "role":"user",
                "content":[{"type":"document","source":{}}]
            }]
        }"#;
        let loose = parse_request(bytes);
        assert!(
            loose
                .errors
                .iter()
                .any(|e| e.kind == ParseErrorKind::UnknownContentBlock)
        );
    }

    #[test]
    fn request_invalid_json_yields_default_with_error() {
        let loose = parse_request(b"not json");
        assert!(!loose.is_ok());
        assert_eq!(loose.errors[0].kind, ParseErrorKind::InvalidJson);
    }

    // ---- Response ---------------------------------------------------------

    #[test]
    fn response_minimal() {
        let bytes = br#"{
            "id":"msg_1",
            "type":"message",
            "role":"assistant",
            "model":"claude-3-5",
            "content":[{"type":"text","text":"Hello"}],
            "stop_reason":"end_turn",
            "usage":{"input_tokens":12,"output_tokens":3}
        }"#;
        let loose = parse_response(bytes);
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let r = loose.value;
        assert_eq!(r.response_id.as_deref(), Some("msg_1"));
        assert_eq!(r.response_model.as_deref(), Some("claude-3-5"));
        assert_eq!(r.usage.input, Some(12));
        assert_eq!(r.usage.output, Some(3));
        let msg = &r.messages.unwrap()[0];
        assert_eq!(msg.role, GenAiKnownRole::Assistant.into());
        assert_eq!(msg.finish_reason, GenAiKnownFinishReason::Stop.into());
        assert_eq!(
            msg.parts[0],
            GenAiPart::Text {
                content: "Hello".into()
            }
        );
    }

    #[test]
    fn response_tool_use_finish_reason() {
        let bytes = br#"{
            "id":"x","type":"message","role":"assistant","model":"x",
            "content":[{"type":"tool_use","id":"toolu_1","name":"f","input":{"a":1}}],
            "stop_reason":"tool_use"
        }"#;
        let loose = parse_response(bytes);
        let msg = &loose.value.messages.unwrap()[0];
        assert_eq!(msg.finish_reason, GenAiKnownFinishReason::ToolCall.into());
        match &msg.parts[0] {
            GenAiPart::ToolCall {
                name, arguments, ..
            } => {
                assert_eq!(name, "f");
                assert_eq!(arguments, &json!({"a":1}));
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }
    }

    #[test]
    fn response_max_tokens_maps_to_length() {
        let bytes = br#"{
            "id":"x","type":"message","role":"assistant","model":"x",
            "content":[{"type":"text","text":"truncated"}],
            "stop_reason":"max_tokens"
        }"#;
        let loose = parse_response(bytes);
        assert_eq!(
            loose.value.messages.unwrap()[0].finish_reason,
            GenAiKnownFinishReason::Length.into()
        );
    }

    #[test]
    fn response_unknown_stop_reason_falls_through() {
        let bytes = br#"{
            "id":"x","type":"message","role":"assistant","model":"x",
            "content":[{"type":"text","text":"x"}],
            "stop_reason":"something_new"
        }"#;
        let loose = parse_response(bytes);
        assert!(
            loose
                .errors
                .iter()
                .any(|e| e.kind == ParseErrorKind::UnknownFinishReason)
        );
        assert_eq!(
            loose.value.messages.unwrap()[0].finish_reason,
            GenAiFinishReason::Custom("something_new".into())
        );
    }

    #[test]
    fn response_cache_tokens_pass_through_distinctly() {
        let bytes = br#"{
            "id":"x","type":"message","role":"assistant","model":"x",
            "content":[],
            "stop_reason":"end_turn",
            "usage":{
                "input_tokens":100,
                "output_tokens":20,
                "cache_creation_input_tokens":15,
                "cache_read_input_tokens":50
            }
        }"#;
        let loose = parse_response(bytes);
        let u = &loose.value.usage;
        assert_eq!(u.input, Some(100));
        assert_eq!(u.output, Some(20));
        assert_eq!(u.cache_creation, Some(15));
        assert_eq!(u.cache_read, Some(50));
    }

    // ---- Streaming --------------------------------------------------------

    fn streaming_event(event: &str, data: &str) -> String {
        format!("event: {event}\ndata: {data}\n\n")
    }

    #[test]
    fn streaming_minimal_text() {
        let mut s = String::new();
        s.push_str(&streaming_event(
            "message_start",
            r#"{"type":"message_start","message":{"id":"msg_1","role":"assistant","model":"claude-3-5","usage":{"input_tokens":5,"output_tokens":0}}}"#,
        ));
        s.push_str(&streaming_event(
            "content_block_start",
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        ));
        s.push_str(&streaming_event(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello"}}"#,
        ));
        s.push_str(&streaming_event(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":", world"}}"#,
        ));
        s.push_str(&streaming_event(
            "content_block_stop",
            r#"{"type":"content_block_stop","index":0}"#,
        ));
        s.push_str(&streaming_event(
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":7}}"#,
        ));
        s.push_str(&streaming_event(
            "message_stop",
            r#"{"type":"message_stop"}"#,
        ));

        let loose = parse_streaming_response(s.as_bytes());
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let r = loose.value;
        assert_eq!(r.response_id.as_deref(), Some("msg_1"));
        assert_eq!(r.response_model.as_deref(), Some("claude-3-5"));
        assert_eq!(r.usage.input, Some(5));
        assert_eq!(r.usage.output, Some(7));
        let msg = &r.messages.unwrap()[0];
        assert_eq!(msg.role, GenAiKnownRole::Assistant.into());
        assert_eq!(msg.finish_reason, GenAiKnownFinishReason::Stop.into());
        assert_eq!(
            msg.parts[0],
            GenAiPart::Text {
                content: "Hello, world".into()
            }
        );
    }

    #[test]
    fn streaming_tool_use_input_json_concat() {
        let mut s = String::new();
        s.push_str(&streaming_event(
            "message_start",
            r#"{"type":"message_start","message":{"id":"msg_x","role":"assistant","model":"x"}}"#,
        ));
        s.push_str(&streaming_event(
            "content_block_start",
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"get_weather","input":{}}}"#,
        ));
        s.push_str(&streaming_event(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"city\":"}}"#,
        ));
        s.push_str(&streaming_event(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"\"Paris\"}"}}"#,
        ));
        s.push_str(&streaming_event(
            "content_block_stop",
            r#"{"type":"content_block_stop","index":0}"#,
        ));
        s.push_str(&streaming_event(
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#,
        ));
        s.push_str(&streaming_event(
            "message_stop",
            r#"{"type":"message_stop"}"#,
        ));

        let loose = parse_streaming_response(s.as_bytes());
        let msg = &loose.value.messages.unwrap()[0];
        assert_eq!(msg.finish_reason, GenAiKnownFinishReason::ToolCall.into());
        match &msg.parts[0] {
            GenAiPart::ToolCall {
                id,
                name,
                arguments,
            } => {
                assert_eq!(id.as_deref(), Some("toolu_1"));
                assert_eq!(name, "get_weather");
                assert_eq!(arguments, &json!({"city":"Paris"}));
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }
    }

    #[test]
    fn streaming_thinking_block_accumulates() {
        let mut s = String::new();
        s.push_str(&streaming_event(
            "content_block_start",
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
        ));
        s.push_str(&streaming_event(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Let me "}}"#,
        ));
        s.push_str(&streaming_event(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"think..."}}"#,
        ));
        s.push_str(&streaming_event(
            "content_block_stop",
            r#"{"type":"content_block_stop","index":0}"#,
        ));
        s.push_str(&streaming_event(
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
        ));

        let loose = parse_streaming_response(s.as_bytes());
        let msg = &loose.value.messages.unwrap()[0];
        match &msg.parts[0] {
            GenAiPart::Reasoning { content } => {
                assert_eq!(content, "Let me think...");
            }
            other => panic!("expected Reasoning, got {other:?}"),
        }
    }

    #[test]
    fn streaming_invalid_event_doesnt_break_remainder() {
        let mut s = String::new();
        s.push_str(&streaming_event(
            "content_block_start",
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        ));
        s.push_str("data: { malformed garbage \n\n");
        s.push_str(&streaming_event(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}"#,
        ));
        s.push_str(&streaming_event(
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
        ));

        let loose = parse_streaming_response(s.as_bytes());
        assert!(
            loose
                .errors
                .iter()
                .any(|e| e.kind == ParseErrorKind::InvalidJson)
        );
        let parts = &loose.value.messages.unwrap()[0].parts;
        assert_eq!(
            parts[0],
            GenAiPart::Text {
                content: "hi".into()
            }
        );
    }

    #[test]
    fn streaming_partial_buffer_no_stop_still_aggregates() {
        let mut s = String::new();
        s.push_str(&streaming_event(
            "message_start",
            r#"{"type":"message_start","message":{"id":"msg_x","role":"assistant","model":"x"}}"#,
        ));
        s.push_str(&streaming_event(
            "content_block_start",
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        ));
        s.push_str(&streaming_event(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello"}}"#,
        ));
        // Client disconnects before content_block_stop / message_delta.

        let loose = parse_streaming_response(s.as_bytes());
        let msg = &loose.value.messages.unwrap()[0];
        assert_eq!(
            msg.parts[0],
            GenAiPart::Text {
                content: "hello".into()
            }
        );
        // Missing stop_reason → default Stop.
        assert_eq!(msg.finish_reason, GenAiKnownFinishReason::Stop.into());
    }

    #[test]
    fn streaming_cache_tokens_from_message_start() {
        let s = streaming_event(
            "message_start",
            r#"{"type":"message_start","message":{"id":"x","role":"assistant","model":"x","usage":{"input_tokens":100,"output_tokens":0,"cache_creation_input_tokens":15,"cache_read_input_tokens":50}}}"#,
        );
        let loose = parse_streaming_response(s.as_bytes());
        let u = &loose.value.usage;
        assert_eq!(u.input, Some(100));
        assert_eq!(u.cache_creation, Some(15));
        assert_eq!(u.cache_read, Some(50));
    }

    #[test]
    fn streaming_two_blocks_aggregate_independently() {
        let mut s = String::new();
        s.push_str(&streaming_event(
            "content_block_start",
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        ));
        s.push_str(&streaming_event(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"first"}}"#,
        ));
        s.push_str(&streaming_event(
            "content_block_start",
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
        ));
        s.push_str(&streaming_event(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"second"}}"#,
        ));
        s.push_str(&streaming_event(
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
        ));

        let loose = parse_streaming_response(s.as_bytes());
        let parts = &loose.value.messages.unwrap()[0].parts;
        assert_eq!(parts.len(), 2);
        assert_eq!(
            parts[0],
            GenAiPart::Text {
                content: "first".into()
            }
        );
        assert_eq!(
            parts[1],
            GenAiPart::Text {
                content: "second".into()
            }
        );
    }

    #[test]
    fn streaming_empty_buffer_yields_empty_loose() {
        let loose = parse_streaming_response(b"");
        assert!(loose.is_ok());
        assert!(loose.value.messages.is_none());
        // No output message materialized → no fabricated finish reason.
        assert!(loose.value.finish_reasons.is_none());
    }

    #[test]
    fn response_invalid_json_has_no_finish_reasons() {
        // Stage-1 JSON failure: empty `Loose` body has no id and no parts.
        // Must not synthesize `finish_reasons: [Stop]`, otherwise downstream
        // parse-status logic mistakes a failed parse for a partial.
        let loose = parse_response(b"not json");
        assert!(!loose.is_ok());
        assert!(loose.value.messages.is_none());
        assert!(loose.value.finish_reasons.is_none());
    }

    #[test]
    fn request_tool_result_array_content() {
        let bytes = br#"{
            "model":"x","max_tokens":1,
            "messages":[{
                "role":"user",
                "content":[{
                    "type":"tool_result",
                    "tool_use_id":"toolu_1",
                    "content":[
                        {"type":"text","text":"line one"},
                        {"type":"text","text":"line two"}
                    ]
                }]
            }]
        }"#;
        let loose = parse_request(bytes);
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let parts = &loose.value.messages.unwrap()[0].parts;
        match &parts[0] {
            GenAiPart::ToolCallResponse { id, response } => {
                assert_eq!(id.as_deref(), Some("toolu_1"));
                assert!(response.is_array(), "expected array, got {response:?}");
                assert_eq!(response.as_array().unwrap().len(), 2);
            }
            other => panic!("expected ToolCallResponse, got {other:?}"),
        }
    }

    #[test]
    fn streaming_interleaved_blocks_aggregate_to_correct_accumulators() {
        // Two blocks whose deltas arrive interleaved. Each accumulator must
        // only collect its own deltas.
        let mut s = String::new();
        s.push_str(&streaming_event(
            "content_block_start",
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        ));
        s.push_str(&streaming_event(
            "content_block_start",
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
        ));
        s.push_str(&streaming_event(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"block0"}}"#,
        ));
        s.push_str(&streaming_event(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"block1"}}"#,
        ));
        s.push_str(&streaming_event(
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
        ));

        let loose = parse_streaming_response(s.as_bytes());
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let parts = &loose.value.messages.unwrap()[0].parts;
        assert_eq!(parts.len(), 2);
        assert_eq!(
            parts[0],
            GenAiPart::Text {
                content: "block0".into()
            }
        );
        assert_eq!(
            parts[1],
            GenAiPart::Text {
                content: "block1".into()
            }
        );
    }

    #[test]
    fn streaming_out_of_order_start_indexes_produce_ordered_output() {
        // Blocks started in reverse index order; BTreeMap must return them
        // in ascending index order.
        let mut s = String::new();
        s.push_str(&streaming_event(
            "content_block_start",
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
        ));
        s.push_str(&streaming_event(
            "content_block_start",
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        ));
        s.push_str(&streaming_event(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"zero"}}"#,
        ));
        s.push_str(&streaming_event(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"one"}}"#,
        ));
        s.push_str(&streaming_event(
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
        ));

        let loose = parse_streaming_response(s.as_bytes());
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let parts = &loose.value.messages.unwrap()[0].parts;
        assert_eq!(parts.len(), 2);
        assert_eq!(
            parts[0],
            GenAiPart::Text {
                content: "zero".into()
            }
        );
        assert_eq!(
            parts[1],
            GenAiPart::Text {
                content: "one".into()
            }
        );
    }

    #[test]
    fn streaming_multiple_thinking_blocks() {
        let mut s = String::new();
        s.push_str(&streaming_event(
            "content_block_start",
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
        ));
        s.push_str(&streaming_event(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"first thought"}}"#,
        ));
        s.push_str(&streaming_event(
            "content_block_stop",
            r#"{"type":"content_block_stop","index":0}"#,
        ));
        s.push_str(&streaming_event(
            "content_block_start",
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"thinking","thinking":""}}"#,
        ));
        s.push_str(&streaming_event(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"thinking_delta","thinking":"second thought"}}"#,
        ));
        s.push_str(&streaming_event(
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
        ));

        let loose = parse_streaming_response(s.as_bytes());
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let parts = &loose.value.messages.unwrap()[0].parts;
        assert_eq!(parts.len(), 2);
        assert_eq!(
            parts[0],
            GenAiPart::Reasoning {
                content: "first thought".into()
            }
        );
        assert_eq!(
            parts[1],
            GenAiPart::Reasoning {
                content: "second thought".into()
            }
        );
    }

    #[test]
    fn streaming_error_event_records_error() {
        let mut s = String::new();
        s.push_str(&streaming_event(
            "error",
            r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
        ));

        let loose = parse_streaming_response(s.as_bytes());
        assert!(
            loose.errors.iter().any(|e| e.kind == ParseErrorKind::Other),
            "expected Other error, got {:?}",
            loose.errors,
        );
    }

    #[test]
    fn streaming_malformed_tool_json_records_parse_error() {
        let mut s = String::new();
        s.push_str(&streaming_event(
            "content_block_start",
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"f","input":{}}}"#,
        ));
        // First chunk arrives, second never lands → truncated JSON.
        s.push_str(&streaming_event(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"city\":"}}"#,
        ));
        s.push_str(&streaming_event(
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#,
        ));

        let loose = parse_streaming_response(s.as_bytes());
        assert!(
            loose
                .errors
                .iter()
                .any(|e| e.kind == ParseErrorKind::ToolCallArgumentsNotJson),
            "expected ToolCallArgumentsNotJson, got {:?}",
            loose.errors,
        );
        // Arguments fall back to the raw string (matches OpenAI behavior).
        match &loose.value.messages.unwrap()[0].parts[0] {
            GenAiPart::ToolCall { arguments, .. } => {
                assert_eq!(arguments, &Value::String("{\"city\":".to_owned()));
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }
    }
}
