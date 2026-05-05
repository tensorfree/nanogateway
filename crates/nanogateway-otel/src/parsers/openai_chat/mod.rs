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
    OpenAIChatCompletionsRequest, OpenAIChatCompletionsResponse, OpenAIChoice, OpenAIChoiceMessage,
    OpenAICompletionTokensDetails, OpenAIContentPart, OpenAIFunctionDef, OpenAIMessage,
    OpenAIMessageContent, OpenAIPromptTokensDetails, OpenAIResponseFormat, OpenAIStop, OpenAITool,
    OpenAIToolCall, OpenAIToolCallFunction, OpenAIUsage,
};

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
    use nanogateway_genai_types::{GenAiKnownRole, GenAiPart};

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
}
