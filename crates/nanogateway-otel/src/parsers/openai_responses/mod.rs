//! OpenAI Responses API parser (`POST /v1/responses`).
//!
//! Maps the Responses-API request and response into the chat-completion
//! shape used by every other text-generation route (per §10 of the design
//! doc: `gen_ai.operation.name = "chat"` is the closest predefined value).
//!
//! Item dispatch lives in [`classify_input_item`] / [`classify_output_item`]:
//! - `message` items split by role (`system`/`developer` → system instructions,
//!   `user`/`assistant` → input messages).
//! - `function_call` / `custom_tool_call` items map to [`GenAiPart::ToolCall`].
//! - `function_call_output` / `custom_tool_call_output` map to
//!   [`GenAiPart::ToolCallResponse`] on a `tool`-role message.
//! - `reasoning` items map to [`GenAiPart::Reasoning`]; the
//!   `encrypted_content` field (only present when
//!   `include: ["reasoning.encrypted_content"]` is set) is intentionally
//!   dropped — it has no operator value.
//! - Hosted-tool-call items (`web_search_call`, `file_search_call`,
//!   `code_interpreter_call`, `mcp_call`, …) map to
//!   [`GenAiPart::ServerToolCall`]; their matching `*_output` variants map
//!   to [`GenAiPart::ServerToolCallResponse`]. Both preserve the raw item
//!   payload verbatim. The end-of-pipeline attribute cap (see
//!   [`crate::report::report_fallible`]) collapses oversized payloads
//!   (e.g. base64 image bytes on `image_generation_call.result`) to
//!   `"<TRUNCATED>"` once the serialized attribute exceeds the configured
//!   maximum — the parser itself doesn't single out any one tool type.
//! - `compaction` items become a single
//!   `GenAiPart::NanogatewayUnknown { type: "compaction" }` sentinel; the
//!   `encrypted_content` blob is dropped.
//! - Anything else falls through to [`GenAiPart::Generic`] with the original
//!   `type` preserved and an `UnknownContentBlock` parse-error signal.
//!
//! Tool definitions: `function` and `custom` tools convert into
//! [`GenAiToolDefinition::Function`]; the `image_generation` hosted tool
//! converts into [`GenAiToolDefinition::Generic`], preserving every
//! operator-supplied knob (`quality`, `size`, `output_format`, …) under
//! `extra` and synthesizing `name = "image_generation"` so downstream
//! OTel consumers can identify it via `gen_ai.tool.definitions[].name`.
//! All other hosted tool types (`web_search`, `mcp`, `code_interpreter`,
//! …) are dropped with an `UnknownContentBlock` signal, matching the
//! chat-completions parser's convention.
//!
//! Streaming: the SSE body uses semantic events (`response.created`,
//! `response.output_text.delta`, `response.completed`, …). The terminal
//! `response.completed` event carries the fully-assembled `response` object
//! — same shape as the non-streaming response. The streaming parser scans
//! for that event in reverse, snapshots it, and runs it through the same
//! [`IntoGenAi<ResponseParts>`] impl as non-streaming. Missing terminal
//! event → `InvalidJson` parse-error.

pub mod types;

use crate::extractor::{IntoGenAi, LooseParseFromBytes, loose_extract, loose_extract_from_value};
use crate::loose::{Fallible, Loose, ParseErr, ParseErrorKind, ParseErrorScope};
use crate::parsers::shared::{ok_nonempty, sse};
use crate::parts::{
    ChatCompletionRequestParts, ChatCompletionResponseParts, RequestParts, ResponseParts,
    SamplingParams, TokenUsage,
};
use nanogateway_genai_types::{
    GenAiFinishReason, GenAiInputMessage, GenAiKnownFinishReason, GenAiKnownModality,
    GenAiKnownRole, GenAiModality, GenAiOutputMessage, GenAiPart, GenAiRole, GenAiToolDefinition,
};
use serde_json::{Map, Value, json};

pub use types::{
    OpenAIResponsesConversation, OpenAIResponsesConversationObj, OpenAIResponsesErrorBody,
    OpenAIResponsesIncompleteDetails, OpenAIResponsesInput, OpenAIResponsesInputTokensDetails,
    OpenAIResponsesOutputTokensDetails, OpenAIResponsesRequest, OpenAIResponsesResponse,
    OpenAIResponsesStream, OpenAIResponsesTextConfig, OpenAIResponsesTextFormat,
    OpenAIResponsesUsage,
};

// =============================================================================
// Request — IntoGenAi<RequestParts>
// =============================================================================

impl IntoGenAi<RequestParts> for OpenAIResponsesRequest {
    fn into_gen_ai(self, _scope: &ParseErrorScope) -> RequestParts {
        let sampling = SamplingParams {
            temperature: self.temperature,
            top_p: self.top_p,
            top_k: None,
            // Responses API uses `max_output_tokens`; the canonical OTel
            // attribute is `gen_ai.request.max_tokens`.
            max_tokens: self.max_output_tokens,
            frequency_penalty: None,
            presence_penalty: None,
        };

        // `text.format.type` → `gen_ai.output.type`. `json_schema` and
        // `json_object` both collapse to `"json"` per the chat-completions
        // convention.
        let output_type = self
            .text
            .and_then(Fallible::into_ok)
            .and_then(|t| t.format)
            .and_then(|f| match f {
                Fallible::Ok(fmt) => fmt.r#type.map(|tt| tt.map(normalize_output_type)),
                Fallible::Err(e) => Some(Fallible::Err(e)),
            });

        // System instructions: top-level `instructions` first, then any
        // `system`/`developer` role messages encountered in array `input`.
        let mut system_parts: Vec<GenAiPart> = Vec::new();
        if let Some(Fallible::Ok(text)) = self.instructions
            && !text.is_empty()
        {
            system_parts.push(GenAiPart::Text { content: text });
        }

        let mut messages: Vec<GenAiInputMessage> = Vec::new();
        let messages_field: Option<Fallible<Vec<GenAiInputMessage>>> = match self.input {
            None => None,
            Some(Fallible::Err(e)) => Some(Fallible::Err(e)),
            Some(Fallible::Ok(OpenAIResponsesInput::Text(t))) => {
                messages.push(GenAiInputMessage {
                    role: GenAiKnownRole::User.into(),
                    parts: vec![GenAiPart::Text { content: t }],
                    name: None,
                });
                ok_nonempty(messages)
            }
            Some(Fallible::Ok(OpenAIResponsesInput::Items(items))) => {
                for item in items {
                    classify_input_item(item, &mut messages, &mut system_parts);
                }
                ok_nonempty(messages)
            }
        };

        let system_instructions = ok_nonempty(system_parts);

        let tool_definitions = self.tools.and_then(|f| match f {
            Fallible::Ok(tools) => ok_nonempty(convert_tools(tools)),
            Fallible::Err(e) => Some(Fallible::Err(e)),
        });

        let conversation_id = self.conversation.and_then(|f| match f {
            Fallible::Ok(OpenAIResponsesConversation::Id(s)) => Some(Fallible::Ok(s)),
            Fallible::Ok(OpenAIResponsesConversation::Obj(obj)) => obj.id,
            Fallible::Err(e) => Some(Fallible::Err(e)),
        });

        RequestParts::chat_completion(ChatCompletionRequestParts {
            model: self.model,
            messages: messages_field,
            system_instructions,
            tool_definitions,
            sampling,
            stream: self.stream,
            seed: None,
            stop_sequences: None,
            choice_count: None,
            output_type,
            tool_choice: self.tool_choice,
            request_metadata: None,
            reasoning: self.reasoning,
            conversation_id,
        })
    }
}

fn normalize_output_type(s: String) -> String {
    match s.as_str() {
        "json_object" | "json_schema" => "json".to_owned(),
        _ => s,
    }
}

// =============================================================================
// Item classification
// =============================================================================

/// Dispatch one input-array item into either `messages` or `system_parts`.
///
/// Untagged-message detection: if the item has a `role` field and either no
/// `type` field or `type = "message"`, treat it as a message regardless of
/// `type` tag presence (Responses-API `EasyInputMessage` makes `type`
/// optional).
fn classify_input_item(
    item: Value,
    messages: &mut Vec<GenAiInputMessage>,
    system_parts: &mut Vec<GenAiPart>,
) {
    let type_str = item
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let has_role = item.get("role").is_some();

    if (type_str.is_empty() || type_str == "message") && has_role {
        classify_message_item(item, messages, system_parts);
        return;
    }

    // `function_call_output` and `custom_tool_call_output` synthesize a
    // dedicated `tool`-role message so the tool-response history reads
    // cleanly.
    if type_str == "function_call_output" || type_str == "custom_tool_call_output" {
        messages.push(synthesize_tool_response_message(&item));
        return;
    }

    // Everything else becomes a part on (a continuation of) the most recent
    // assistant message.
    let part = match type_str.as_str() {
        "function_call" => convert_function_call_part(&item),
        "custom_tool_call" => convert_custom_tool_call_part(&item),
        "reasoning" => convert_reasoning_part(&item),
        "compaction" => GenAiPart::NanogatewayUnknown {
            content: json!({"type": "compaction"}),
        },
        "item_reference" => GenAiPart::NanogatewayUnknown {
            content: json!({
                "type": "item_reference",
                "id": item.get("id").cloned().unwrap_or(Value::Null),
            }),
        },
        t if is_hosted_tool_call(t) => convert_server_tool_call_part(t, &item),
        t if is_hosted_tool_call_output(t) => convert_server_tool_call_response_part(&item),
        other => {
            ParseErr::capture_with_context(
                ParseErrorKind::UnknownContentBlock,
                format!("unknown responses item type `{other}`"),
            );
            generic_part_from_value(other, item)
        }
    };

    append_to_assistant(messages, part);
}

/// Single-assistant-message dispatcher used on the response side. Identical
/// to [`classify_input_item`] except `message` items unwrap their content
/// directly into the parts list (no role routing — every output is from the
/// assistant) and tool-call outputs are not expected (the response never
/// includes them).
fn classify_output_item(item: Value, parts: &mut Vec<GenAiPart>) {
    let type_str = match item.get("type") {
        Some(Value::String(s)) => s.clone(),
        Some(_) => {
            ParseErr::capture_with_context(
                ParseErrorKind::UnexpectedShape,
                "responses output item has non-string `type` field".to_owned(),
            );
            String::new()
        }
        None => {
            ParseErr::capture_with_kind(ParseErrorKind::MissingRequiredField);
            String::new()
        }
    };

    match type_str.as_str() {
        "" | "message" => {
            if let Some(content) = item.get("content") {
                content_to_parts(content, parts);
            }
        }
        "function_call" => parts.push(convert_function_call_part(&item)),
        "custom_tool_call" => parts.push(convert_custom_tool_call_part(&item)),
        "reasoning" => parts.push(convert_reasoning_part(&item)),
        "compaction" => parts.push(GenAiPart::NanogatewayUnknown {
            content: json!({"type": "compaction"}),
        }),
        t if is_hosted_tool_call(t) => parts.push(convert_server_tool_call_part(t, &item)),
        t if is_hosted_tool_call_output(t) => {
            parts.push(convert_server_tool_call_response_part(&item));
        }
        other => {
            ParseErr::capture_with_context(
                ParseErrorKind::UnknownContentBlock,
                format!("unknown responses output item type `{other}`"),
            );
            parts.push(generic_part_from_value(other, item));
        }
    }
}

fn is_hosted_tool_call(t: &str) -> bool {
    matches!(
        t,
        "web_search_call"
            | "file_search_call"
            | "code_interpreter_call"
            | "mcp_call"
            | "image_generation_call"
            | "local_shell_call"
            | "shell_call"
            | "apply_patch_call"
            | "tool_search_call"
            | "mcp_approval_request"
    )
}

fn is_hosted_tool_call_output(t: &str) -> bool {
    matches!(
        t,
        "local_shell_call_output"
            | "shell_call_output"
            | "apply_patch_call_output"
            | "mcp_list_tools"
            | "mcp_approval_response"
            | "tool_search_output"
    )
}

fn classify_message_item(
    item: Value,
    messages: &mut Vec<GenAiInputMessage>,
    system_parts: &mut Vec<GenAiPart>,
) {
    let role_owned = item
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let content_ref = item.get("content");

    match role_owned.as_str() {
        "system" | "developer" => {
            if let Some(c) = content_ref {
                content_to_parts(c, system_parts);
            }
        }
        role => {
            let mut parts = Vec::new();
            if let Some(c) = content_ref {
                content_to_parts(c, &mut parts);
            }
            let role = match role {
                "user" => GenAiKnownRole::User.into(),
                "assistant" => GenAiKnownRole::Assistant.into(),
                "" => {
                    ParseErr::capture_with_kind(ParseErrorKind::MissingRequiredField);
                    GenAiKnownRole::User.into()
                }
                other => {
                    ParseErr::capture_with_context(ParseErrorKind::UnknownRole, other.to_owned());
                    GenAiRole::Custom(other.to_owned())
                }
            };
            messages.push(GenAiInputMessage {
                role,
                parts,
                name: None,
            });
        }
    }
}

fn content_to_parts(content: &Value, out: &mut Vec<GenAiPart>) {
    if let Some(s) = content.as_str() {
        if !s.is_empty() {
            out.push(GenAiPart::Text {
                content: s.to_owned(),
            });
        }
        return;
    }
    if let Some(arr) = content.as_array() {
        for part in arr {
            out.push(convert_content_part(part));
        }
        return;
    }
    // Anything else — null, number, bool — is unexpected for `content`.
    out.push(GenAiPart::NanogatewayUnknown {
        content: content.clone(),
    });
}

fn convert_content_part(part: &Value) -> GenAiPart {
    let type_str = part.get("type").and_then(Value::as_str).unwrap_or("");
    match type_str {
        // `input_text` (request side), `output_text` (response side), `text`
        // (legacy / chat-style) all carry a `text` string.
        "input_text" | "output_text" | "text" => {
            let text = part
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            GenAiPart::Text { content: text }
        }
        "input_image" => {
            let url = part
                .get("image_url")
                .and_then(Value::as_str)
                .or_else(|| part.get("file_id").and_then(Value::as_str))
                .unwrap_or("")
                .to_owned();
            GenAiPart::Uri {
                modality: GenAiKnownModality::Image.into(),
                mime_type: None,
                uri: url,
            }
        }
        "input_file" => convert_input_file_part(part),
        "refusal" => {
            let refusal = part.get("refusal").and_then(Value::as_str).unwrap_or("");
            // Prefix the text so refusals show up in `gen_ai.output.messages`
            // without losing the signal that this is a refusal rather than a
            // normal completion.
            GenAiPart::Text {
                content: format!("[refusal] {refusal}"),
            }
        }
        other => {
            ParseErr::capture_with_context(
                ParseErrorKind::UnknownContentBlock,
                format!("unknown content part type `{other}`"),
            );
            GenAiPart::NanogatewayUnknown {
                content: part.clone(),
            }
        }
    }
}

fn convert_input_file_part(part: &Value) -> GenAiPart {
    let modality = GenAiModality::Custom("file".to_owned());
    if let Some(url) = part.get("file_url").and_then(Value::as_str) {
        return GenAiPart::Uri {
            modality,
            mime_type: None,
            uri: url.to_owned(),
        };
    }
    if let Some(data) = part.get("file_data").and_then(Value::as_str) {
        return GenAiPart::Blob {
            modality,
            mime_type: None,
            content: data.to_owned(),
        };
    }
    if let Some(id) = part.get("file_id").and_then(Value::as_str) {
        return GenAiPart::File {
            modality,
            mime_type: None,
            file_id: id.to_owned(),
        };
    }
    GenAiPart::NanogatewayUnknown {
        content: part.clone(),
    }
}

fn convert_function_call_part(item: &Value) -> GenAiPart {
    let id = item
        .get("call_id")
        .or_else(|| item.get("id"))
        .and_then(Value::as_str)
        .map(String::from);
    let name = item
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let arguments_str = item.get("arguments").and_then(Value::as_str).unwrap_or("");
    let arguments = match arguments_str {
        "" => Value::Null,
        s => match serde_json::from_str::<Value>(s) {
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
        id,
        name,
        arguments,
    }
}

fn convert_custom_tool_call_part(item: &Value) -> GenAiPart {
    let id = item
        .get("call_id")
        .or_else(|| item.get("id"))
        .and_then(Value::as_str)
        .map(String::from);
    let name = item
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    // Custom tools pass `input` (not `arguments`) and it can be a string or
    // any JSON value — preserve it verbatim.
    let arguments = item.get("input").cloned().unwrap_or(Value::Null);
    GenAiPart::ToolCall {
        id,
        name,
        arguments,
    }
}

fn synthesize_tool_response_message(item: &Value) -> GenAiInputMessage {
    let id = item
        .get("call_id")
        .or_else(|| item.get("id"))
        .and_then(Value::as_str)
        .map(String::from);
    let response = item.get("output").cloned().unwrap_or(Value::Null);
    GenAiInputMessage {
        role: GenAiKnownRole::Tool.into(),
        parts: vec![GenAiPart::ToolCallResponse { id, response }],
        name: None,
    }
}

fn convert_reasoning_part(item: &Value) -> GenAiPart {
    // Prefer `summary[].text` (the human-readable summary surfaced by
    // `reasoning.summary = "auto" | "concise" | "detailed"`); fall back to
    // `content[].text` which is the full reasoning text emitted only when
    // store=false / ZDR / encrypted modes off.
    let summary_text = item
        .get("summary")
        .and_then(Value::as_array)
        .map(|arr| concat_reasoning_text(arr))
        .filter(|s| !s.is_empty());
    let content = summary_text.unwrap_or_else(|| {
        item.get("content")
            .and_then(Value::as_array)
            .map(|arr| concat_reasoning_text(arr))
            .unwrap_or_default()
    });
    GenAiPart::Reasoning { content }
}

fn concat_reasoning_text(arr: &[Value]) -> String {
    arr.iter()
        .filter_map(|v| v.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("")
}

fn convert_server_tool_call_part(type_tag: &str, item: &Value) -> GenAiPart {
    let id = item
        .get("id")
        .or_else(|| item.get("call_id"))
        .and_then(Value::as_str)
        .map(String::from);
    GenAiPart::ServerToolCall {
        id,
        name: type_tag.to_owned(),
        server_tool_call: item.clone(),
    }
}

fn convert_server_tool_call_response_part(item: &Value) -> GenAiPart {
    let id = item
        .get("id")
        .or_else(|| item.get("call_id"))
        .and_then(Value::as_str)
        .map(String::from);
    GenAiPart::ServerToolCallResponse {
        id,
        server_tool_call_response: item.clone(),
    }
}

fn generic_part_from_value(type_tag: &str, item: Value) -> GenAiPart {
    let mut extra = match item {
        Value::Object(m) => m,
        v => {
            let mut m = Map::new();
            m.insert("value".to_owned(), v);
            m
        }
    };
    // `GenAiPart::Generic { type, extra }` re-serializes `type` as its own
    // key; remove it from `extra` so we don't double-tag.
    extra.remove("type");
    GenAiPart::Generic {
        r#type: type_tag.to_owned(),
        extra,
    }
}

fn append_to_assistant(messages: &mut Vec<GenAiInputMessage>, part: GenAiPart) {
    if let Some(last) = messages.last_mut()
        && last.role == GenAiKnownRole::Assistant.into()
    {
        last.parts.push(part);
        return;
    }
    messages.push(GenAiInputMessage {
        role: GenAiKnownRole::Assistant.into(),
        parts: vec![part],
        name: None,
    });
}

fn convert_tools(tools: Vec<Value>) -> Vec<GenAiToolDefinition> {
    tools.into_iter().filter_map(convert_one_tool).collect()
}

fn convert_one_tool(tool: Value) -> Option<GenAiToolDefinition> {
    // Responses-API tools default `type = "function"` when omitted (matches
    // chat-completions). `custom` tools also carry `name` directly.
    let type_str = tool
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("function");
    match type_str {
        "function" | "custom" => {
            let name = tool.get("name").and_then(Value::as_str)?.to_owned();
            let description = tool
                .get("description")
                .and_then(Value::as_str)
                .map(String::from);
            // `function` tools carry `parameters` directly (unlike chat's
            // `{function: {parameters}}` wrapper). `custom` tools have no
            // parameters slot; leave it `None`.
            let parameters = tool.get("parameters").cloned();
            Some(GenAiToolDefinition::Function {
                name,
                description,
                parameters,
            })
        }
        // Built-in `image_generation` hosted tool: the request spec is
        // `{"type":"image_generation", quality?, size?, output_format?, ...}`
        // — no operator-supplied `name`. Surface every knob under
        // `extra` and synthesize `name = "image_generation"` so OTel
        // consumers can identify the tool via
        // `gen_ai.tool.definitions[].name`. Other hosted tools
        // (`web_search`, `mcp`, …) still fall through to the
        // `UnknownContentBlock` arm until we have a request-side use
        // case for them.
        "image_generation" => Some(generic_hosted_tool("image_generation", tool)),
        other => {
            ParseErr::capture_with_context(
                ParseErrorKind::UnknownContentBlock,
                format!("unrecognized tool type `{other}`"),
            );
            None
        }
    }
}

/// Wrap a hosted-tool value as a [`GenAiToolDefinition::Generic`]. The
/// `type` and synthetic `name` both default to `type_tag`; every other
/// field on the input survives verbatim under `extra`. Non-object inputs
/// (defensive — the wire schema is always an object) round-trip with an
/// empty `extra`.
fn generic_hosted_tool(type_tag: &str, tool: Value) -> GenAiToolDefinition {
    let mut extra = match tool {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    // `type` is reified into [`GenAiToolDefinition::Generic`]'s own field;
    // dropping it from `extra` avoids double-tagging on serialize.
    extra.remove("type");
    GenAiToolDefinition::Generic {
        r#type: type_tag.to_owned(),
        name: type_tag.to_owned(),
        extra,
    }
}

/// Two-stage request parse, for the dispatcher. The proxy passes a
/// pre-parsed `Value` so its single body-parse is shared with model
/// extraction; `_parts` is unused.
pub fn parse_request(_parts: &http::request::Parts, value: &Value) -> Loose<RequestParts> {
    loose_extract_from_value::<OpenAIResponsesRequest, RequestParts>(value)
}

// =============================================================================
// Response — IntoGenAi<ResponseParts>
// =============================================================================

impl IntoGenAi<ResponseParts> for OpenAIResponsesResponse {
    fn into_gen_ai(self, _scope: &ParseErrorScope) -> ResponseParts {
        let usage: TokenUsage = match self.usage.and_then(Fallible::into_ok) {
            Some(u) => TokenUsage {
                input: u.input_tokens,
                output: u.output_tokens,
                cache_creation: None,
                cache_read: u
                    .input_tokens_details
                    .and_then(Fallible::into_ok)
                    .and_then(|d| d.cached_tokens),
                reasoning: u
                    .output_tokens_details
                    .and_then(Fallible::into_ok)
                    .and_then(|d| d.reasoning_tokens),
            },
            None => TokenUsage::default(),
        };

        let status = self
            .status
            .as_ref()
            .and_then(Fallible::as_ok)
            .map(String::as_str);
        let incomplete_reason = self
            .incomplete_details
            .as_ref()
            .and_then(Fallible::as_ok)
            .and_then(|d| d.reason.as_ref())
            .and_then(Fallible::as_ok)
            .map(String::as_str);
        let finish_reason = status_to_finish_reason(status, incomplete_reason);

        // Surface a non-empty `response.error.message` as a parse-error
        // signal so operators see provider-side failures.
        if let Some(Fallible::Ok(err)) = self.error.as_ref()
            && let Some(Fallible::Ok(msg)) = err.message.as_ref()
            && !msg.is_empty()
        {
            ParseErr::capture_with_context(
                ParseErrorKind::UnexpectedShape,
                format!("response.error: {msg}"),
            );
        }

        #[expect(clippy::type_complexity)]
        let (messages, finish_reasons): (
            Option<Fallible<Vec<GenAiOutputMessage>>>,
            Option<Fallible<Vec<GenAiFinishReason>>>,
        ) = match self.output {
            Fallible::Ok(items) => {
                let mut parts: Vec<GenAiPart> = Vec::new();
                for item in items {
                    classify_output_item(item, &mut parts);
                }
                let msg = GenAiOutputMessage {
                    role: GenAiKnownRole::Assistant.into(),
                    parts,
                    finish_reason: finish_reason.clone(),
                    name: None,
                };
                (
                    Some(Fallible::Ok(vec![msg])),
                    Some(Fallible::Ok(vec![finish_reason])),
                )
            }
            // Errors on `output` are attached only to `messages`; the error
            // still surfaces via the scope, and `finish_reasons` carries the
            // status-derived value so the attribute is still populated.
            Fallible::Err(e) => (
                Some(Fallible::Err(e)),
                Some(Fallible::Ok(vec![finish_reason])),
            ),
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

fn status_to_finish_reason(
    status: Option<&str>,
    incomplete_reason: Option<&str>,
) -> GenAiFinishReason {
    match status {
        Some("completed") => GenAiKnownFinishReason::Stop.into(),
        Some("incomplete") => match incomplete_reason {
            Some("max_output_tokens") => GenAiKnownFinishReason::Length.into(),
            Some("content_filter") => GenAiKnownFinishReason::ContentFilter.into(),
            Some(other) => {
                ParseErr::capture_with_context(
                    ParseErrorKind::UnknownFinishReason,
                    format!("incomplete: {other}"),
                );
                GenAiFinishReason::Custom(format!("incomplete:{other}"))
            }
            None => GenAiKnownFinishReason::Stop.into(),
        },
        Some("failed") => {
            ParseErr::capture_with_context(
                ParseErrorKind::UnknownFinishReason,
                "failed".to_owned(),
            );
            GenAiKnownFinishReason::Error.into()
        }
        Some(non_terminal @ ("in_progress" | "queued" | "cancelled")) => {
            GenAiFinishReason::Custom(non_terminal.to_owned())
        }
        Some(other) => {
            ParseErr::capture_with_context(ParseErrorKind::UnknownFinishReason, other.to_owned());
            GenAiFinishReason::Custom(other.to_owned())
        }
        None => {
            ParseErr::capture_with_kind(ParseErrorKind::MissingRequiredField);
            GenAiKnownFinishReason::Stop.into()
        }
    }
}

/// Two-stage non-streaming response parse, for the dispatcher.
pub fn parse_response(bytes: &[u8]) -> Loose<ResponseParts> {
    loose_extract::<OpenAIResponsesResponse, ResponseParts>(bytes)
}

// =============================================================================
// Streaming — terminal `response.completed` snapshot
// =============================================================================

impl LooseParseFromBytes for OpenAIResponsesStream {
    fn loose_parse(bytes: &[u8], _scope: &ParseErrorScope) -> Self {
        let events = sse::parse_events(bytes);
        // Walk in reverse so the last terminal event wins (in case
        // intermediate states mistakenly carry the same type).
        for event in events.iter().rev() {
            let parsed: Option<Value> = serde_json::from_str(&event.data).ok();
            let event_name = event.event.as_deref();
            let data_type = parsed
                .as_ref()
                .and_then(|v| v.get("type"))
                .and_then(Value::as_str);
            let is_terminal =
                event_name == Some("response.completed") || data_type == Some("response.completed");
            if !is_terminal {
                continue;
            }
            let Some(payload) = parsed else { continue };
            let Some(response_value) = payload.get("response") else {
                continue;
            };
            match serde_json::from_value::<OpenAIResponsesResponse>(response_value.clone()) {
                Ok(r) => return Self { response: Some(r) },
                Err(e) => {
                    ParseErr::capture_with_context(
                        ParseErrorKind::UnexpectedShape,
                        format!("response.completed.response: {e}"),
                    );
                    return Self { response: None };
                }
            }
        }
        ParseErr::capture_with_context(
            ParseErrorKind::InvalidJson,
            "no terminal response.completed event in stream",
        );
        Self { response: None }
    }
}

impl IntoGenAi<ResponseParts> for OpenAIResponsesStream {
    fn into_gen_ai(self, scope: &ParseErrorScope) -> ResponseParts {
        match self.response {
            Some(r) => r.into_gen_ai(scope),
            None => ResponseParts::default(),
        }
    }
}

/// Two-stage streaming-response parse, for the dispatcher.
pub fn parse_streaming_response(bytes: &[u8]) -> Loose<ResponseParts> {
    loose_extract::<OpenAIResponsesStream, ResponseParts>(bytes)
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parsers::shared::test_helpers::{
        loose_chat, loose_chat_response, opt_ok, unwrap_ok,
    };

    fn parse_request_from_bytes(bytes: &[u8]) -> Loose<RequestParts> {
        let v: serde_json::Value = serde_json::from_slice(bytes).expect("test json");
        let parts = http::Request::new(()).into_parts().0;
        super::parse_request(&parts, &v)
    }

    // ---- Request: input shapes --------------------------------------------

    #[test]
    fn parse_request_string_input_becomes_single_user_message() {
        let bytes = br#"{"model":"gpt-5","input":"hi there"}"#;
        let loose = loose_chat(parse_request_from_bytes(bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        assert_eq!(opt_ok(&loose.value.model), "gpt-5");
        let msgs = unwrap_ok(loose.value.messages.expect("messages"));
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].role, GenAiKnownRole::User.into());
        assert_eq!(msgs[0].parts.len(), 1);
        assert!(matches!(&msgs[0].parts[0], GenAiPart::Text { content } if content == "hi there"));
    }

    #[test]
    fn parse_request_instructions_become_system_instructions() {
        let bytes = br#"{
            "model":"gpt-5",
            "instructions":"You are helpful.",
            "input":"hi"
        }"#;
        let loose = loose_chat(parse_request_from_bytes(bytes));
        let sys = unwrap_ok(loose.value.system_instructions.expect("system parts"));
        assert_eq!(sys.len(), 1);
        assert!(matches!(&sys[0], GenAiPart::Text { content } if content == "You are helpful."));
    }

    #[test]
    fn parse_request_array_input_with_developer_message() {
        let bytes = br#"{
            "model":"gpt-5",
            "input":[
                {"type":"message","role":"developer","content":"Always answer in French."},
                {"type":"message","role":"user","content":[{"type":"input_text","text":"Hi"}]}
            ]
        }"#;
        let loose = loose_chat(parse_request_from_bytes(bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let sys = unwrap_ok(loose.value.system_instructions.expect("system parts"));
        assert!(
            matches!(&sys[0], GenAiPart::Text { content } if content == "Always answer in French.")
        );
        let msgs = unwrap_ok(loose.value.messages.expect("messages"));
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].role, GenAiKnownRole::User.into());
    }

    #[test]
    fn parse_request_function_call_history_preserved() {
        let bytes = br#"{
            "model":"gpt-5",
            "input":[
                {"type":"message","role":"user","content":"What's the weather?"},
                {"type":"function_call","call_id":"call_1","name":"get_weather","arguments":"{\"city\":\"sf\"}"},
                {"type":"function_call_output","call_id":"call_1","output":"sunny"}
            ]
        }"#;
        let loose = loose_chat(parse_request_from_bytes(bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let msgs = unwrap_ok(loose.value.messages.expect("messages"));
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0].role, GenAiKnownRole::User.into());
        assert_eq!(msgs[1].role, GenAiKnownRole::Assistant.into());
        assert!(matches!(
            &msgs[1].parts[0],
            GenAiPart::ToolCall { name, id: Some(id), arguments }
                if name == "get_weather"
                    && id == "call_1"
                    && arguments == &json!({"city":"sf"})
        ));
        assert_eq!(msgs[2].role, GenAiKnownRole::Tool.into());
        assert!(matches!(
            &msgs[2].parts[0],
            GenAiPart::ToolCallResponse { id: Some(id), response }
                if id == "call_1" && response == &json!("sunny")
        ));
    }

    #[test]
    fn parse_request_reasoning_item_concats_summary() {
        let bytes = br#"{
            "model":"gpt-5",
            "input":[
                {"type":"reasoning","summary":[{"type":"summary_text","text":"thinking..."},{"type":"summary_text","text":" done"}]}
            ]
        }"#;
        let loose = loose_chat(parse_request_from_bytes(bytes));
        let msgs = unwrap_ok(loose.value.messages.expect("messages"));
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].role, GenAiKnownRole::Assistant.into());
        assert!(
            matches!(&msgs[0].parts[0], GenAiPart::Reasoning { content } if content == "thinking... done")
        );
    }

    #[test]
    fn parse_request_compaction_drops_encrypted_payload() {
        let bytes = br#"{
            "model":"gpt-5",
            "input":[
                {"type":"compaction","encrypted_content":"AAAA-secret-BBBB"}
            ]
        }"#;
        let loose = loose_chat(parse_request_from_bytes(bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let msgs = unwrap_ok(loose.value.messages.expect("messages"));
        assert!(matches!(
            &msgs[0].parts[0],
            GenAiPart::NanogatewayUnknown { content }
                if content == &json!({"type": "compaction"})
        ));
    }

    #[test]
    fn parse_request_web_search_call_becomes_server_tool_call() {
        let bytes = br#"{
            "model":"gpt-5",
            "input":[
                {"type":"web_search_call","id":"ws_1","action":{"type":"search","query":"capital of japan"},"status":"completed"}
            ]
        }"#;
        let loose = loose_chat(parse_request_from_bytes(bytes));
        let msgs = unwrap_ok(loose.value.messages.expect("messages"));
        assert!(matches!(
            &msgs[0].parts[0],
            GenAiPart::ServerToolCall { id: Some(id), name, .. }
                if id == "ws_1" && name == "web_search_call"
        ));
    }

    #[test]
    fn parse_request_conversation_string_id_populates_conversation_id() {
        let bytes = br#"{"model":"gpt-5","input":"hi","conversation":"conv_abc"}"#;
        let loose = loose_chat(parse_request_from_bytes(bytes));
        assert_eq!(opt_ok(&loose.value.conversation_id), "conv_abc");
    }

    #[test]
    fn parse_request_conversation_obj_id_populates_conversation_id() {
        let bytes = br#"{"model":"gpt-5","input":"hi","conversation":{"id":"conv_xyz"}}"#;
        let loose = loose_chat(parse_request_from_bytes(bytes));
        assert_eq!(opt_ok(&loose.value.conversation_id), "conv_xyz");
    }

    // ---- Request: tools, sampling, misc -----------------------------------

    #[test]
    fn parse_request_function_tool_converts() {
        let bytes = br#"{
            "model":"gpt-5",
            "input":"hi",
            "tools":[
                {"type":"function","name":"get_weather","description":"weather","parameters":{"type":"object"}}
            ]
        }"#;
        let loose = loose_chat(parse_request_from_bytes(bytes));
        let tools = unwrap_ok(loose.value.tool_definitions.expect("tool defs"));
        assert_eq!(tools.len(), 1);
        assert!(matches!(
            &tools[0],
            GenAiToolDefinition::Function { name, description: Some(desc), .. }
                if name == "get_weather" && desc == "weather"
        ));
    }

    #[test]
    fn parse_request_unknown_tool_type_dropped_with_parse_error() {
        let bytes = br#"{
            "model":"gpt-5",
            "input":"hi",
            "tools":[
                {"type":"web_search"},
                {"type":"function","name":"f"}
            ]
        }"#;
        let loose = loose_chat(parse_request_from_bytes(bytes));
        let tools = unwrap_ok(loose.value.tool_definitions.expect("tool defs"));
        assert_eq!(tools.len(), 1); // web_search dropped
        assert!(
            loose
                .errors
                .iter()
                .any(|e| e.kind == ParseErrorKind::UnknownContentBlock),
            "errors: {:?}",
            loose.errors
        );
    }

    #[test]
    fn parse_request_image_generation_tool_converts_to_generic() {
        // `image_generation` is OpenAI's hosted image tool; it carries no
        // operator-supplied `name`, just a `type` plus configuration
        // knobs. The parser should accept it (no parse error), reify it
        // as `GenAiToolDefinition::Generic { type: "image_generation",
        // name: "image_generation", extra: {…knobs…} }`, and preserve
        // every knob under `extra`.
        let bytes = br#"{
            "model":"gpt-4.1-mini",
            "input":"Generate a small red circle.",
            "tools":[
                {"type":"image_generation","quality":"low","size":"1024x1024","output_format":"png"}
            ]
        }"#;
        let loose = loose_chat(parse_request_from_bytes(bytes));
        let tools = unwrap_ok(loose.value.tool_definitions.expect("tool defs"));
        assert_eq!(tools.len(), 1);
        match &tools[0] {
            GenAiToolDefinition::Generic {
                r#type,
                name,
                extra,
            } => {
                assert_eq!(r#type, "image_generation");
                assert_eq!(name, "image_generation");
                assert_eq!(extra.get("quality").and_then(Value::as_str), Some("low"));
                assert_eq!(extra.get("size").and_then(Value::as_str), Some("1024x1024"),);
                assert_eq!(
                    extra.get("output_format").and_then(Value::as_str),
                    Some("png"),
                );
                // `type` is reified into the variant's own field; it
                // must not also linger under `extra` or it would
                // double-tag on serialize.
                assert!(!extra.contains_key("type"));
            }
            other @ GenAiToolDefinition::Function { .. } => {
                panic!("expected Generic, got {other:?}")
            }
        }
        // No parse error: image_generation is no longer treated as
        // unknown.
        assert!(
            !loose
                .errors
                .iter()
                .any(|e| e.kind == ParseErrorKind::UnknownContentBlock),
            "unexpected UnknownContentBlock: {:?}",
            loose.errors
        );
    }

    #[test]
    fn parse_request_max_output_tokens_maps_to_max_tokens() {
        let bytes = br#"{"model":"gpt-5","input":"hi","max_output_tokens":256}"#;
        let loose = loose_chat(parse_request_from_bytes(bytes));
        assert_eq!(*opt_ok(&loose.value.sampling.max_tokens), 256);
    }

    #[test]
    fn parse_request_text_format_json_schema_maps_to_json() {
        let bytes = br#"{
            "model":"gpt-5","input":"hi",
            "text":{"format":{"type":"json_schema","name":"R","schema":{}}}
        }"#;
        let loose = loose_chat(parse_request_from_bytes(bytes));
        assert_eq!(opt_ok(&loose.value.output_type), "json");
    }

    #[test]
    fn parse_request_text_format_text_preserved() {
        let bytes = br#"{"model":"gpt-5","input":"hi","text":{"format":{"type":"text"}}}"#;
        let loose = loose_chat(parse_request_from_bytes(bytes));
        assert_eq!(opt_ok(&loose.value.output_type), "text");
    }

    #[test]
    fn parse_request_reasoning_and_tool_choice_preserved_verbatim() {
        let bytes = br#"{
            "model":"gpt-5","input":"hi",
            "reasoning":{"effort":"high","summary":"auto"},
            "tool_choice":{"type":"function","name":"f"}
        }"#;
        let loose = loose_chat(parse_request_from_bytes(bytes));
        let reasoning = opt_ok(&loose.value.reasoning);
        assert_eq!(reasoning, &json!({"effort":"high","summary":"auto"}));
        let tc = opt_ok(&loose.value.tool_choice);
        assert_eq!(tc, &json!({"type":"function","name":"f"}));
    }

    // ---- Response: non-streaming ------------------------------------------

    #[test]
    fn parse_response_populates_usage_with_reasoning_tokens() {
        let bytes = br#"{
            "id":"resp_1",
            "model":"gpt-5",
            "status":"completed",
            "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"hello"}]}],
            "usage":{
                "input_tokens":12,
                "output_tokens":48,
                "input_tokens_details":{"cached_tokens":4},
                "output_tokens_details":{"reasoning_tokens":32},
                "total_tokens":60
            }
        }"#;
        let loose = loose_chat_response(parse_response(bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        assert_eq!(opt_ok(&loose.value.response_id), "resp_1");
        assert_eq!(opt_ok(&loose.value.response_model), "gpt-5");
        assert_eq!(*opt_ok(&loose.value.usage.input), 12);
        assert_eq!(*opt_ok(&loose.value.usage.output), 48);
        assert_eq!(*opt_ok(&loose.value.usage.cache_read), 4);
        assert_eq!(*opt_ok(&loose.value.usage.reasoning), 32);
    }

    #[test]
    fn parse_response_assembles_single_assistant_message() {
        let bytes = br#"{
            "id":"resp_1","model":"gpt-5","status":"completed",
            "output":[
                {"type":"reasoning","summary":[{"type":"summary_text","text":"thinking"}]},
                {"type":"function_call","call_id":"c_1","name":"f","arguments":"{}"},
                {"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]}
            ]
        }"#;
        let loose = loose_chat_response(parse_response(bytes));
        let msgs = unwrap_ok(loose.value.messages.expect("messages"));
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].role, GenAiKnownRole::Assistant.into());
        assert_eq!(msgs[0].parts.len(), 3);
        assert!(matches!(&msgs[0].parts[0], GenAiPart::Reasoning { .. }));
        assert!(matches!(&msgs[0].parts[1], GenAiPart::ToolCall { .. }));
        assert!(matches!(
            &msgs[0].parts[2],
            GenAiPart::Text { content } if content == "done"
        ));
    }

    #[test]
    fn parse_response_output_item_missing_type_records_error_and_treats_as_message() {
        let bytes = br#"{
            "id":"r","model":"gpt-5","status":"completed",
            "output":[
                {"content":[{"type":"output_text","text":"hi"}]}
            ]
        }"#;
        let loose = loose_chat_response(parse_response(bytes));
        let msgs = unwrap_ok(loose.value.messages.expect("messages"));
        assert_eq!(msgs[0].parts.len(), 1);
        assert!(matches!(
            &msgs[0].parts[0],
            GenAiPart::Text { content } if content == "hi"
        ));
        assert!(
            loose
                .errors
                .iter()
                .any(|e| e.kind == ParseErrorKind::MissingRequiredField),
            "expected MissingRequiredField, got: {:?}",
            loose.errors
        );
    }

    #[test]
    fn parse_response_output_item_non_string_type_records_error_and_treats_as_message() {
        let bytes = br#"{
            "id":"r","model":"gpt-5","status":"completed",
            "output":[
                {"type":42,"content":[{"type":"output_text","text":"hi"}]}
            ]
        }"#;
        let loose = loose_chat_response(parse_response(bytes));
        let msgs = unwrap_ok(loose.value.messages.expect("messages"));
        assert_eq!(msgs[0].parts.len(), 1);
        assert!(matches!(
            &msgs[0].parts[0],
            GenAiPart::Text { content } if content == "hi"
        ));
        assert!(
            loose
                .errors
                .iter()
                .any(|e| e.kind == ParseErrorKind::UnexpectedShape),
            "expected UnexpectedShape, got: {:?}",
            loose.errors
        );
    }

    #[test]
    fn parse_response_status_incomplete_max_output_tokens_maps_to_length() {
        let bytes = br#"{
            "id":"r","model":"gpt-5","status":"incomplete",
            "incomplete_details":{"reason":"max_output_tokens"},
            "output":[]
        }"#;
        let loose = loose_chat_response(parse_response(bytes));
        let frs = unwrap_ok(loose.value.finish_reasons.expect("finish_reasons"));
        assert_eq!(frs.len(), 1);
        assert_eq!(frs[0], GenAiKnownFinishReason::Length.into());
    }

    #[test]
    fn parse_response_status_failed_signals_error() {
        let bytes = br#"{
            "id":"r","model":"gpt-5","status":"failed",
            "error":{"code":"server_error","message":"upstream blew up"},
            "output":[]
        }"#;
        let loose = loose_chat_response(parse_response(bytes));
        let frs = unwrap_ok(loose.value.finish_reasons.expect("finish_reasons"));
        assert_eq!(frs[0], GenAiKnownFinishReason::Error.into());
        // At least two errors expected: the "failed" status + the error.message.
        assert!(loose.errors.len() >= 2, "errors: {:?}", loose.errors);
    }

    // ---- Streaming snapshot -----------------------------------------------

    #[test]
    fn parse_streaming_terminal_completed_event_snapshots_response() {
        let sse = b"\
event: response.created\n\
data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"status\":\"in_progress\"}}\n\
\n\
event: response.output_text.delta\n\
data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\
\n\
event: response.completed\n\
data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-5\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"hi\"}]}],\"usage\":{\"input_tokens\":3,\"output_tokens\":2}}}\n\
\n";
        let loose = loose_chat_response(parse_streaming_response(sse));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        assert_eq!(opt_ok(&loose.value.response_id), "resp_1");
        assert_eq!(*opt_ok(&loose.value.usage.input), 3);
        assert_eq!(*opt_ok(&loose.value.usage.output), 2);
    }

    #[test]
    fn parse_streaming_missing_terminal_event_captures_parse_error() {
        let sse = b"\
event: response.created\n\
data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\"}}\n\
\n\
event: response.output_text.delta\n\
data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\
\n";
        let loose = loose_chat_response(parse_streaming_response(sse));
        assert!(
            loose
                .errors
                .iter()
                .any(|e| e.kind == ParseErrorKind::InvalidJson),
            "expected InvalidJson, got: {:?}",
            loose.errors
        );
    }

    // ---- Refusal mapping --------------------------------------------------

    #[test]
    fn refusal_part_prefixes_text() {
        let bytes = br#"{
            "id":"r","model":"gpt-5","status":"completed",
            "output":[{"type":"message","role":"assistant","content":[{"type":"refusal","refusal":"I can't do that"}]}]
        }"#;
        let loose = loose_chat_response(parse_response(bytes));
        let msgs = unwrap_ok(loose.value.messages.expect("messages"));
        assert!(matches!(
            &msgs[0].parts[0],
            GenAiPart::Text { content } if content == "[refusal] I can't do that"
        ));
    }
}
