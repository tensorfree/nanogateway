//! Per-provider parsers + the dispatch entry point that
//! [`crate::middleware`] / `proxy_handler` use to convert an inbound request
//! body into [`crate::RequestParts`].
//!
//! Each submodule supplies typed Rust mirrors (request, response, streaming
//! response in later PRs) plus `LooseParseFromBytes` + `IntoGenAi` impls.
//! [`parse_request_for`] dispatches on the matched [`SpecialRoute`] variant.
//!
//! v1 ships parsers for OpenAI Chat Completions and Anthropic Messages.
//! All other `SpecialRoute` variants currently return an empty
//! [`Loose<RequestParts>`] — the inner CLIENT span still gets non-content
//! attributes (provider, operation, model from URL when available) via
//! §12's best-effort path.

pub mod anthropic_messages;
pub mod aws_bedrock_converse;
pub mod google_ai_studio;
pub mod openai_chat;
pub mod openai_embeddings;
pub mod openai_responses;
pub mod shared;

use crate::loose::Loose;
use crate::parts::{RequestParts, ResponseParts};
use nanogateway_config::SpecialRoute;
use serde_json::Value;

/// Function pointer type for non-streaming response parsers.
pub type ResponseParser = fn(&[u8]) -> Loose<ResponseParts>;

/// Function pointer type for request-body parsers.
///
/// Receives the request head ([`http::request::Parts`]) alongside a
/// pre-parsed [`Value`] body so per-provider parsers can lift
/// header-level signals (currently `X-Claude-Code-Session-Id` →
/// `gen_ai.conversation.id`) into [`RequestParts`] in the same pass as
/// body parsing, while sharing the proxy's single body parse with model
/// extraction. Providers that don't need headers ignore the first argument.
pub type RequestParser = fn(&http::request::Parts, &Value) -> Loose<RequestParts>;

/// Returns `true` if a request-body parser exists for this route variant.
/// `proxy_handler` consults this before reading the request body — for
/// routes with no parser there's no point spending parse-time.
pub fn has_request_parser(route: &SpecialRoute) -> bool {
    request_parser_for(route).is_some()
}

/// Returns `Some(parser)` if a request-body parser exists for this route.
/// Function-pointer return so the parser can be moved into a spawned task
/// without cloning the entire `SpecialRoute` (which contains a `Regex`).
pub fn request_parser_for(route: &SpecialRoute) -> Option<RequestParser> {
    match route {
        SpecialRoute::OpenaiV1ChatCompletions { .. } => Some(openai_chat::parse_request),
        SpecialRoute::OpenaiV1Embeddings { .. } => Some(openai_embeddings::parse_request),
        SpecialRoute::OpenaiV1Responses { .. } => Some(openai_responses::parse_request),
        // Vanilla Anthropic plus the two AWS-hosted Anthropic products
        // (Claude Platform on AWS, Claude on Bedrock-Mantle) share an
        // identical Messages JSON wire format. Distinct routes for
        // distinct products / billing / auth surfaces; same parser.
        SpecialRoute::AnthropicV1Messages { .. }
        | SpecialRoute::AnthropicAwsV1Messages { .. }
        | SpecialRoute::AwsBedrockAnthropicV1Messages { .. } => {
            Some(anthropic_messages::parse_request)
        }
        // Both Google AI Studio and Vertex use the same Gemini wire format
        // for {stream,}generateContent — request bodies are byte-identical
        // (system_instruction, contents, tools, generation_config, ...).
        // Reuse the AI Studio parser for both providers.
        SpecialRoute::GoogleV1betaModelsGenerateContent { .. }
        | SpecialRoute::GoogleV1betaModelsStreamGenerateContent { .. }
        | SpecialRoute::GcpVertexV1ModelsGenerateContent { .. }
        | SpecialRoute::GcpVertexV1ModelsStreamGenerateContent { .. } => {
            Some(google_ai_studio::parse_request)
        }
        // Converse and ConverseStream share an identical request body
        // schema (per the AWS reference); both dispatch through the
        // same parser. InvokeModel / InvokeModelWithResponseStream
        // forward arbitrary model-specific payloads (Claude / Llama /
        // Titan / Cohere, ...) and remain unparsed for now.
        SpecialRoute::AwsBedrockConverse { .. } | SpecialRoute::AwsBedrockConverseStream { .. } => {
            Some(aws_bedrock_converse::parse_request)
        }
        _ => None,
    }
}

/// Dispatch table for request-body parsing. Routes without a parser yield
/// an empty `Loose` (no value, no errors) — the caller decides whether to
/// skip the body read entirely via [`has_request_parser`].
pub fn parse_request_for(
    route: &SpecialRoute,
    parts: &http::request::Parts,
    value: &Value,
) -> Loose<RequestParts> {
    match request_parser_for(route) {
        Some(p) => p(parts, value),
        None => Loose::ok(RequestParts::default()),
    }
}

/// Returns `true` if a non-streaming response-body parser exists for this
/// route variant.
pub fn has_response_parser(route: &SpecialRoute) -> bool {
    response_parser_for(route).is_some()
}

/// Returns `Some(parser)` if a non-streaming response-body parser exists.
/// Used by `proxy.rs`'s spawned parse-and-record task — the function
/// pointer crosses the `tokio::spawn` boundary cleanly.
///
/// Streaming response parsing (different wire format) lands in PR 9.
pub fn response_parser_for(route: &SpecialRoute) -> Option<ResponseParser> {
    match route {
        SpecialRoute::OpenaiV1ChatCompletions { .. } => Some(openai_chat::parse_response),
        SpecialRoute::OpenaiV1Embeddings { .. } => Some(openai_embeddings::parse_response),
        SpecialRoute::OpenaiV1Responses { .. } => Some(openai_responses::parse_response),
        SpecialRoute::AnthropicV1Messages { .. }
        | SpecialRoute::AnthropicAwsV1Messages { .. }
        | SpecialRoute::AwsBedrockAnthropicV1Messages { .. } => {
            Some(anthropic_messages::parse_response)
        }
        SpecialRoute::GoogleV1betaModelsGenerateContent { .. }
        | SpecialRoute::GoogleV1betaModelsStreamGenerateContent { .. }
        | SpecialRoute::GcpVertexV1ModelsGenerateContent { .. }
        | SpecialRoute::GcpVertexV1ModelsStreamGenerateContent { .. } => {
            Some(google_ai_studio::parse_response)
        }
        // ConverseStream's response is `application/vnd.amazon.eventstream`
        // (binary frames, not SSE) — no parser today. Routes through
        // the non-streaming path only for the JSON Converse response.
        SpecialRoute::AwsBedrockConverse { .. } => Some(aws_bedrock_converse::parse_response),
        _ => None,
    }
}

/// Dispatch table for non-streaming response parsing.
pub fn parse_response_for(route: &SpecialRoute, bytes: &[u8]) -> Loose<ResponseParts> {
    match response_parser_for(route) {
        Some(p) => p(bytes),
        None => Loose::ok(ResponseParts::default()),
    }
}

/// Returns `Some(parser)` if a streaming response-body parser exists.
/// `proxy_handler` decides between this and the non-streaming parser based
/// on the upstream `Content-Type` header (`text/event-stream` → streaming).
/// Function-pointer return so the parser can move into a spawned task.
pub fn streaming_response_parser_for(route: &SpecialRoute) -> Option<ResponseParser> {
    match route {
        SpecialRoute::OpenaiV1ChatCompletions { .. } => Some(openai_chat::parse_streaming_response),
        SpecialRoute::OpenaiV1Responses { .. } => Some(openai_responses::parse_streaming_response),
        SpecialRoute::AnthropicV1Messages { .. }
        | SpecialRoute::AnthropicAwsV1Messages { .. }
        | SpecialRoute::AwsBedrockAnthropicV1Messages { .. } => {
            Some(anthropic_messages::parse_streaming_response)
        }
        SpecialRoute::GoogleV1betaModelsGenerateContent { .. }
        | SpecialRoute::GoogleV1betaModelsStreamGenerateContent { .. }
        | SpecialRoute::GcpVertexV1ModelsGenerateContent { .. }
        | SpecialRoute::GcpVertexV1ModelsStreamGenerateContent { .. } => {
            Some(google_ai_studio::parse_streaming_response)
        }
        _ => None,
    }
}

/// Dispatch table for streaming response parsing.
pub fn parse_streaming_response_for(route: &SpecialRoute, bytes: &[u8]) -> Loose<ResponseParts> {
    match streaming_response_parser_for(route) {
        Some(p) => p(bytes),
        None => Loose::ok(ResponseParts::default()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parsers::shared::test_helpers::{
        loose_chat, loose_chat_response, loose_embeddings, loose_embeddings_response, opt_ok,
    };
    use nanogateway_config::LiteralOrRegex;

    fn lit(s: &str) -> LiteralOrRegex {
        LiteralOrRegex::Literal(s.into())
    }

    fn empty_parts() -> http::request::Parts {
        http::Request::new(()).into_parts().0
    }

    fn parts_with_header(name: &'static str, value: &str) -> http::request::Parts {
        let mut req = http::Request::new(());
        req.headers_mut().insert(
            http::HeaderName::from_static(name),
            http::HeaderValue::from_str(value).unwrap(),
        );
        req.into_parts().0
    }

    #[test]
    fn has_request_parser_for_supported_routes() {
        assert!(has_request_parser(&SpecialRoute::OpenaiV1ChatCompletions {
            route: lit("/v1/chat/completions"),
            credential: None,
            region_capture_group: None,
        }));
        assert!(has_request_parser(&SpecialRoute::AnthropicV1Messages {
            route: lit("/v1/messages"),
            credential: None,
            region_capture_group: None,
        }));
        assert!(has_request_parser(
            &SpecialRoute::GoogleV1betaModelsGenerateContent {
                route: lit("/v1beta/models/gemini-2.5-flash:generateContent"),
                credential: None,
                region_capture_group: None,
            }
        ));
        assert!(has_request_parser(
            &SpecialRoute::GoogleV1betaModelsStreamGenerateContent {
                route: lit("/v1beta/models/gemini-2.5-flash:streamGenerateContent"),
                credential: None,
                region_capture_group: None,
            }
        ));
        // Converse + ConverseStream share the same request body parser
        // (#72). InvokeModel still has no parser — those routes forward
        // arbitrary model-specific payloads.
        assert!(has_request_parser(&SpecialRoute::AwsBedrockConverse {
            route: lit("/model/m/converse"),
            credential: None,
            region_capture_group: None,
        }));
        assert!(has_request_parser(
            &SpecialRoute::AwsBedrockConverseStream {
                route: lit("/model/m/converse-stream"),
                credential: None,
                region_capture_group: None,
            }
        ));
        assert!(!has_request_parser(&SpecialRoute::AwsBedrockInvokeModel {
            route: lit("/model/m/invoke"),
            credential: None,
            region_capture_group: None,
        }));
    }

    #[test]
    fn parse_request_for_openai_chat_routes_through() {
        let route = SpecialRoute::OpenaiV1ChatCompletions {
            route: lit("/v1/chat/completions"),
            credential: None,
            region_capture_group: None,
        };
        let value: serde_json::Value = serde_json::from_slice(
            br#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}]}"#,
        )
        .expect("valid json");
        let parts = empty_parts();
        let loose = loose_chat(parse_request_for(&route, &parts, &value));
        assert!(loose.is_ok());
        assert_eq!(opt_ok(&loose.value.model), "gpt-4o");
    }

    #[test]
    fn parse_request_for_anthropic_messages_routes_through() {
        let route = SpecialRoute::AnthropicV1Messages {
            route: lit("/v1/messages"),
            credential: None,
            region_capture_group: None,
        };
        let value: serde_json::Value =
            serde_json::from_slice(br#"{"model":"claude-3-5-sonnet","max_tokens":1,"messages":[{"role":"user","content":"hi"}]}"#)
                .expect("valid json");
        let parts = empty_parts();
        let loose = loose_chat(parse_request_for(&route, &parts, &value));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        assert_eq!(opt_ok(&loose.value.model), "claude-3-5-sonnet");
    }

    #[test]
    fn has_request_parser_for_openai_embeddings() {
        assert!(has_request_parser(&SpecialRoute::OpenaiV1Embeddings {
            route: lit("/v1/embeddings"),
            credential: None,
            region_capture_group: None,
        }));
    }

    #[test]
    fn parse_request_for_openai_embeddings_routes_through() {
        let route = SpecialRoute::OpenaiV1Embeddings {
            route: lit("/v1/embeddings"),
            credential: None,
            region_capture_group: None,
        };
        let value: serde_json::Value =
            serde_json::from_slice(br#"{"model":"text-embedding-3-small","input":"hello"}"#)
                .expect("valid json");
        let parts = empty_parts();
        let loose = loose_embeddings(parse_request_for(&route, &parts, &value));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        assert_eq!(opt_ok(&loose.value.model), "text-embedding-3-small");
    }

    #[test]
    fn parse_request_for_unmapped_route_returns_empty() {
        // InvokeModel has no parser (forwards arbitrary model-specific
        // payloads) — use it as the "no parser" case.
        let route = SpecialRoute::AwsBedrockInvokeModel {
            route: lit("/invoke"),
            credential: None,
            region_capture_group: None,
        };
        let parts = empty_parts();
        // Unmapped routes get the default RequestParts, which is the
        // ChatCompletion variant with no fields set.
        let value = serde_json::Value::Object(serde_json::Map::new());
        let loose = loose_chat(parse_request_for(&route, &parts, &value));
        assert!(loose.is_ok());
        assert!(loose.value.model.is_none());
        assert!(loose.value.messages.is_none());
        assert!(loose.value.conversation_id.is_none());
    }

    #[test]
    fn parse_request_for_anthropic_lifts_claude_code_session_header() {
        let route = SpecialRoute::AnthropicV1Messages {
            route: lit("/v1/messages"),
            credential: None,
            region_capture_group: None,
        };
        let value: serde_json::Value = serde_json::from_slice(
            br#"{"model":"claude-3-5-sonnet","max_tokens":1,"messages":[]}"#,
        )
        .expect("valid json");
        let parts = parts_with_header("x-claude-code-session-id", "session-abc-123");
        let loose = loose_chat(parse_request_for(&route, &parts, &value));
        assert_eq!(opt_ok(&loose.value.conversation_id), "session-abc-123");
    }

    #[test]
    fn parse_request_for_anthropic_non_utf8_session_header_records_err() {
        use crate::loose::{Fallible, ParseErrorKind};

        let route = SpecialRoute::AnthropicV1Messages {
            route: lit("/v1/messages"),
            credential: None,
            region_capture_group: None,
        };
        let value: serde_json::Value = serde_json::from_slice(
            br#"{"model":"claude-3-5-sonnet","max_tokens":1,"messages":[]}"#,
        )
        .expect("valid json");
        let mut req = http::Request::new(());
        // 0xFF is not valid in HTTP header `Visible-Ascii` ranges; insert
        // raw bytes through `HeaderValue::from_bytes` to bypass the str-only
        // builder and exercise the `to_str()` failure path.
        req.headers_mut().insert(
            http::HeaderName::from_static("x-claude-code-session-id"),
            http::HeaderValue::from_bytes(&[0xFF, 0xFE]).unwrap(),
        );
        let parts = req.into_parts().0;
        let loose = loose_chat(parse_request_for(&route, &parts, &value));
        assert!(matches!(
            loose.value.conversation_id,
            Some(Fallible::Err(_))
        ));
        // Exact match — `extract_conversation_id` formats the context as
        // `"<header-name>: <ToStrError display>"`. The Display impl on
        // `http::header::ToStrError` is the literal string below; if the
        // `http` crate ever changes it this assertion catches the drift.
        let err = loose
            .errors
            .iter()
            .find(|e| e.kind == ParseErrorKind::UnexpectedShape)
            .unwrap_or_else(|| panic!("no UnexpectedShape error, got {:?}", loose.errors));
        assert_eq!(
            err.context.as_deref(),
            Some("x-claude-code-session-id: failed to convert header to a str"),
        );
    }

    #[test]
    fn parse_request_for_openai_ignores_claude_code_session_header() {
        // The Claude Code session header is Anthropic-specific. OpenAI
        // requests must leave `conversation_id` untouched even when the
        // header happens to be present.
        let route = SpecialRoute::OpenaiV1ChatCompletions {
            route: lit("/v1/chat/completions"),
            credential: None,
            region_capture_group: None,
        };
        let value: serde_json::Value =
            serde_json::from_slice(br#"{"model":"gpt-4o","messages":[]}"#).expect("valid json");
        let parts = parts_with_header("x-claude-code-session-id", "session-xyz");
        let loose = loose_chat(parse_request_for(&route, &parts, &value));
        assert!(loose.value.conversation_id.is_none());
    }

    #[test]
    fn parse_request_for_google_ai_studio_routes_through() {
        let route = SpecialRoute::GoogleV1betaModelsGenerateContent {
            route: lit("/v1beta/models/gemini-2.5-flash:generateContent"),
            credential: None,
            region_capture_group: None,
        };
        let value: serde_json::Value = serde_json::from_slice(
            br#"{
            "contents":[{"role":"user","parts":[{"text":"hi"}]}],
            "generationConfig":{"temperature":0.5,"maxOutputTokens":256}
        }"#,
        )
        .expect("valid json");
        let parts = empty_parts();
        let loose = loose_chat(parse_request_for(&route, &parts, &value));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        // One user message with one text part.
        let msgs = opt_ok(&loose.value.messages);
        assert_eq!(msgs.len(), 1);
        // Sampling propagated from generationConfig.
        assert!(loose.value.sampling.temperature.is_some());
        assert!(loose.value.sampling.max_tokens.is_some());
    }

    #[test]
    fn parse_response_for_google_ai_studio_routes_through() {
        let route = SpecialRoute::GoogleV1betaModelsGenerateContent {
            route: lit("/v1beta/models/gemini-2.5-flash:generateContent"),
            credential: None,
            region_capture_group: None,
        };
        let bytes = br#"{
            "candidates":[{
                "content":{"role":"model","parts":[{"text":"Tokyo"}]},
                "finishReason":"STOP",
                "index":0
            }],
            "usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":1,"totalTokenCount":11},
            "modelVersion":"gemini-2.5-flash-001",
            "responseId":"resp-1"
        }"#;
        let loose = loose_chat_response(parse_response_for(&route, bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        assert_eq!(opt_ok(&loose.value.response_id), "resp-1");
        assert_eq!(opt_ok(&loose.value.response_model), "gemini-2.5-flash-001");
    }

    #[test]
    fn parse_streaming_response_for_google_ai_studio_routes_through() {
        let route = SpecialRoute::GoogleV1betaModelsStreamGenerateContent {
            route: lit("/v1beta/models/gemini-2.5-flash:streamGenerateContent"),
            credential: None,
            region_capture_group: None,
        };
        let bytes = b"data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Tok\"}]},\"index\":0}]}\n\ndata: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"yo\"}]},\"index\":0}]}\n\ndata: {\"candidates\":[{\"finishReason\":\"STOP\",\"index\":0}],\"usageMetadata\":{\"promptTokenCount\":5,\"candidatesTokenCount\":1,\"totalTokenCount\":6}}\n\n";
        let loose = loose_chat_response(parse_streaming_response_for(&route, bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
    }

    // ----- Vertex shares the Gemini parsers ---------------------------------

    #[test]
    fn parse_request_for_vertex_routes_through() {
        let route = SpecialRoute::GcpVertexV1ModelsGenerateContent {
            route: lit(
                "/v1/projects/my-proj/locations/us-central1/publishers/google/models/gemini-2.5-flash:generateContent",
            ),
            credential: None,
            region_capture_group: None,
        };
        let value: serde_json::Value = serde_json::from_slice(
            br#"{
            "contents":[{"role":"user","parts":[{"text":"hi"}]}],
            "generationConfig":{"temperature":0.5,"maxOutputTokens":256}
        }"#,
        )
        .expect("valid json");
        let parts = empty_parts();
        let loose = loose_chat(parse_request_for(&route, &parts, &value));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let msgs = opt_ok(&loose.value.messages);
        assert_eq!(msgs.len(), 1);
        assert!(loose.value.sampling.temperature.is_some());
        assert!(loose.value.sampling.max_tokens.is_some());
    }

    #[test]
    fn parse_response_for_vertex_routes_through() {
        let route = SpecialRoute::GcpVertexV1ModelsGenerateContent {
            route: lit(
                "/v1/projects/my-proj/locations/us-central1/publishers/google/models/gemini-2.5-flash:generateContent",
            ),
            credential: None,
            region_capture_group: None,
        };
        let bytes = br#"{
            "candidates":[{
                "content":{"role":"model","parts":[{"text":"Tokyo"}]},
                "finishReason":"STOP",
                "index":0
            }],
            "usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":1,"totalTokenCount":11},
            "modelVersion":"gemini-2.5-flash-001",
            "responseId":"resp-1"
        }"#;
        let loose = loose_chat_response(parse_response_for(&route, bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        assert_eq!(opt_ok(&loose.value.response_id), "resp-1");
        assert_eq!(opt_ok(&loose.value.response_model), "gemini-2.5-flash-001");
    }

    #[test]
    fn parse_streaming_response_for_vertex_routes_through() {
        let route = SpecialRoute::GcpVertexV1ModelsStreamGenerateContent {
            route: lit(
                "/v1/projects/my-proj/locations/us-central1/publishers/google/models/gemini-2.5-flash:streamGenerateContent",
            ),
            credential: None,
            region_capture_group: None,
        };
        let bytes = b"data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Tok\"}]},\"index\":0}]}\n\ndata: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"yo\"}]},\"index\":0}]}\n\ndata: {\"candidates\":[{\"finishReason\":\"STOP\",\"index\":0}],\"usageMetadata\":{\"promptTokenCount\":5,\"candidatesTokenCount\":1,\"totalTokenCount\":6}}\n\n";
        let loose = loose_chat_response(parse_streaming_response_for(&route, bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
    }

    #[test]
    fn parse_streaming_response_for_vertex_json_array_variant() {
        // Vertex `streamGenerateContent` without `?alt=sse` returns a
        // JSON array of partial responses. Dispatch must route through
        // the same parser and produce the same aggregated result.
        let route = SpecialRoute::GcpVertexV1ModelsStreamGenerateContent {
            route: lit(
                "/v1/projects/my-proj/locations/us-central1/publishers/google/models/gemini-2.5-flash:streamGenerateContent",
            ),
            credential: None,
            region_capture_group: None,
        };
        let bytes = br#"[
            {"candidates":[{"content":{"role":"model","parts":[{"text":"Tok"}]},"index":0}]},
            {"candidates":[{"content":{"role":"model","parts":[{"text":"yo"}]},"index":0}]},
            {"candidates":[{"finishReason":"STOP","index":0}],"usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":1,"totalTokenCount":6}}
        ]"#;
        let loose = loose_chat_response(parse_streaming_response_for(&route, bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let msgs = opt_ok(&loose.value.messages);
        assert_eq!(msgs.len(), 1);
        assert_eq!(*opt_ok(&loose.value.usage.input), 5);
    }

    #[test]
    fn parse_streaming_response_for_ai_studio_json_array_variant() {
        // AI Studio also returns JSON array without `?alt=sse`; same
        // parser, same expectation.
        let route = SpecialRoute::GoogleV1betaModelsStreamGenerateContent {
            route: lit("/v1beta/models/gemini-2.5-flash:streamGenerateContent"),
            credential: None,
            region_capture_group: None,
        };
        let bytes = br#"[
            {"candidates":[{"content":{"role":"model","parts":[{"text":"hi"}]},"finishReason":"STOP","index":0}]}
        ]"#;
        let loose = loose_chat_response(parse_streaming_response_for(&route, bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let msgs = opt_ok(&loose.value.messages);
        assert_eq!(msgs.len(), 1);
    }

    #[test]
    fn has_request_parser_for_vertex_routes() {
        assert!(has_request_parser(
            &SpecialRoute::GcpVertexV1ModelsGenerateContent {
                route: lit("/x"),
                credential: None,
                region_capture_group: None,
            }
        ));
        assert!(has_request_parser(
            &SpecialRoute::GcpVertexV1ModelsStreamGenerateContent {
                route: lit("/x"),
                credential: None,
                region_capture_group: None,
            }
        ));
    }

    #[test]
    fn has_response_parser_for_supported_routes() {
        assert!(has_response_parser(
            &SpecialRoute::OpenaiV1ChatCompletions {
                route: lit("/v1/chat/completions"),
                credential: None,
                region_capture_group: None,
            }
        ));
        assert!(has_response_parser(&SpecialRoute::AnthropicV1Messages {
            route: lit("/v1/messages"),
            credential: None,
            region_capture_group: None,
        }));
    }

    #[test]
    fn parse_response_for_openai_chat_routes_through() {
        let route = SpecialRoute::OpenaiV1ChatCompletions {
            route: lit("/v1/chat/completions"),
            credential: None,
            region_capture_group: None,
        };
        let bytes = br#"{
            "id": "chatcmpl-1",
            "model": "gpt-4o",
            "choices": [{"finish_reason":"stop","message":{"role":"assistant","content":"hi"}}]
        }"#;
        let loose = loose_chat_response(parse_response_for(&route, bytes));
        assert!(loose.is_ok());
        assert_eq!(opt_ok(&loose.value.response_id), "chatcmpl-1");
    }

    #[test]
    fn parse_response_for_anthropic_messages_routes_through() {
        let route = SpecialRoute::AnthropicV1Messages {
            route: lit("/v1/messages"),
            credential: None,
            region_capture_group: None,
        };
        let bytes = br#"{
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "model": "claude-3-5-sonnet",
            "content": [{"type":"text","text":"hi"}],
            "stop_reason": "end_turn"
        }"#;
        let loose = loose_chat_response(parse_response_for(&route, bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        assert_eq!(opt_ok(&loose.value.response_id), "msg_1");
    }

    #[test]
    fn has_response_parser_for_openai_embeddings() {
        assert!(has_response_parser(&SpecialRoute::OpenaiV1Embeddings {
            route: lit("/v1/embeddings"),
            credential: None,
            region_capture_group: None,
        }));
    }

    #[test]
    fn parse_response_for_openai_embeddings_routes_through() {
        let route = SpecialRoute::OpenaiV1Embeddings {
            route: lit("/v1/embeddings"),
            credential: None,
            region_capture_group: None,
        };
        let bytes = br#"{
            "object":"list",
            "data":[{"object":"embedding","index":0,"embedding":[0.1,0.2,0.3]}],
            "model":"text-embedding-3-small",
            "usage":{"prompt_tokens":5,"total_tokens":5}
        }"#;
        let loose = loose_embeddings_response(parse_response_for(&route, bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        assert_eq!(
            opt_ok(&loose.value.response_model),
            "text-embedding-3-small"
        );
    }

    #[test]
    fn streaming_response_parser_for_openai_embeddings_is_none() {
        assert!(
            streaming_response_parser_for(&SpecialRoute::OpenaiV1Embeddings {
                route: lit("/v1/embeddings"),
                credential: None,
                region_capture_group: None,
            })
            .is_none()
        );
    }

    #[test]
    fn has_streaming_response_parser_for_supported_routes() {
        assert!(
            streaming_response_parser_for(&SpecialRoute::OpenaiV1ChatCompletions {
                route: lit("/v1/chat/completions"),
                credential: None,
                region_capture_group: None,
            })
            .is_some()
        );
        assert!(
            streaming_response_parser_for(&SpecialRoute::AnthropicV1Messages {
                route: lit("/v1/messages"),
                credential: None,
                region_capture_group: None,
            })
            .is_some()
        );
    }

    #[test]
    fn streaming_response_parser_for_openai_chat_routes_through() {
        let route = SpecialRoute::OpenaiV1ChatCompletions {
            route: lit("/v1/chat/completions"),
            credential: None,
            region_capture_group: None,
        };
        let bytes = b"data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let parser = streaming_response_parser_for(&route).expect("parser exists");
        let loose = loose_chat_response(parser(bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        assert_eq!(opt_ok(&loose.value.response_id), "chatcmpl-1");
    }

    #[test]
    fn parse_streaming_response_for_anthropic_messages_routes_through() {
        let route = SpecialRoute::AnthropicV1Messages {
            route: lit("/v1/messages"),
            credential: None,
            region_capture_group: None,
        };
        let bytes = b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"role\":\"assistant\",\"model\":\"claude-3-5-sonnet\"}}\n\nevent: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\nevent: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
        let loose = loose_chat_response(parse_streaming_response_for(&route, bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        assert_eq!(opt_ok(&loose.value.response_id), "msg_1");
    }

    // ----- Anthropic Messages on AWS -----
    //
    // Both variants share the parser with vanilla `AnthropicV1Messages`
    // — the products differ (Claude Platform on AWS vs Bedrock-Mantle)
    // but the wire format does not. These tests pin that the dispatch
    // table actually routes both variants through the Anthropic parser
    // for request, response, and streaming.

    #[test]
    fn parse_request_for_anthropic_aws_routes_through() {
        // Claude Platform on AWS (`aws-external-anthropic.{region}.api.aws`)
        // — operator-side TOML key example, model in body, no Bedrock prefix.
        let route = SpecialRoute::AnthropicAwsV1Messages {
            route: lit("/v1/messages"),
            credential: None,
            region_capture_group: None,
        };
        let value: serde_json::Value = serde_json::from_slice(
            br#"{"model":"claude-sonnet-4-5","max_tokens":64,"messages":[{"role":"user","content":"hi"}]}"#,
        )
        .expect("valid json");
        let parts = empty_parts();
        let loose = loose_chat(parse_request_for(&route, &parts, &value));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        assert_eq!(opt_ok(&loose.value.model), "claude-sonnet-4-5");
        assert_eq!(*opt_ok(&loose.value.sampling.max_tokens), 64);
    }

    #[test]
    fn parse_response_for_anthropic_aws_routes_through() {
        let route = SpecialRoute::AnthropicAwsV1Messages {
            route: lit("/v1/messages"),
            credential: None,
            region_capture_group: None,
        };
        let bytes = br#"{
            "id":"msg_aws_1",
            "type":"message",
            "role":"assistant",
            "model":"claude-sonnet-4-5",
            "content":[{"type":"text","text":"Tokyo"}],
            "stop_reason":"end_turn",
            "usage":{"input_tokens":7,"output_tokens":1}
        }"#;
        let loose = loose_chat_response(parse_response_for(&route, bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        assert_eq!(opt_ok(&loose.value.response_id), "msg_aws_1");
        assert_eq!(*opt_ok(&loose.value.usage.input), 7);
    }

    #[test]
    fn parse_streaming_response_for_anthropic_aws_routes_through() {
        let route = SpecialRoute::AnthropicAwsV1Messages {
            route: lit("/v1/messages"),
            credential: None,
            region_capture_group: None,
        };
        let bytes = b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_aws_stream\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5\"}}\n\nevent: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\nevent: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
        let loose = loose_chat_response(parse_streaming_response_for(&route, bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        assert_eq!(opt_ok(&loose.value.response_id), "msg_aws_stream");
    }

    #[test]
    fn parse_request_for_aws_bedrock_anthropic_routes_through() {
        // Bedrock-Mantle (`bedrock-mantle.{region}.api.aws/anthropic/v1/messages`)
        // — same Anthropic wire format, but model IDs use the Bedrock
        // `anthropic.` prefix. The parser still reads `body.model` as-is.
        let route = SpecialRoute::AwsBedrockAnthropicV1Messages {
            route: lit("/anthropic/v1/messages"),
            credential: None,
            region_capture_group: None,
        };
        let value: serde_json::Value = serde_json::from_slice(
            br#"{"model":"anthropic.claude-sonnet-4-5","max_tokens":64,"messages":[{"role":"user","content":"hi"}]}"#,
        )
        .expect("valid json");
        let parts = empty_parts();
        let loose = loose_chat(parse_request_for(&route, &parts, &value));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        // Model is preserved verbatim from the body — the Bedrock-style
        // `anthropic.` prefix is what operators send and what observability
        // tooling should see, not a normalized form.
        assert_eq!(opt_ok(&loose.value.model), "anthropic.claude-sonnet-4-5");
    }

    #[test]
    fn parse_response_for_aws_bedrock_anthropic_routes_through() {
        let route = SpecialRoute::AwsBedrockAnthropicV1Messages {
            route: lit("/anthropic/v1/messages"),
            credential: None,
            region_capture_group: None,
        };
        let bytes = br#"{
            "id":"msg_bedrock_1",
            "type":"message",
            "role":"assistant",
            "model":"anthropic.claude-sonnet-4-5",
            "content":[{"type":"text","text":"Tokyo"}],
            "stop_reason":"end_turn",
            "usage":{"input_tokens":7,"output_tokens":1}
        }"#;
        let loose = loose_chat_response(parse_response_for(&route, bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        assert_eq!(opt_ok(&loose.value.response_id), "msg_bedrock_1");
    }

    #[test]
    fn parse_streaming_response_for_aws_bedrock_anthropic_routes_through() {
        let route = SpecialRoute::AwsBedrockAnthropicV1Messages {
            route: lit("/anthropic/v1/messages"),
            credential: None,
            region_capture_group: None,
        };
        let bytes = b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_bedrock_stream\",\"role\":\"assistant\",\"model\":\"anthropic.claude-sonnet-4-5\"}}\n\nevent: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\nevent: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
        let loose = loose_chat_response(parse_streaming_response_for(&route, bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        assert_eq!(opt_ok(&loose.value.response_id), "msg_bedrock_stream");
    }

    // ----- AWS Bedrock Converse -----

    #[test]
    fn parse_request_for_aws_bedrock_converse_routes_through() {
        let route = SpecialRoute::AwsBedrockConverse {
            route: lit("/model/anthropic.claude-3-sonnet-20240229-v1:0/converse"),
            credential: None,
            region_capture_group: None,
        };
        let value: serde_json::Value = serde_json::from_slice(
            br#"{
                "messages":[{"role":"user","content":[{"text":"hi"}]}],
                "inferenceConfig":{"maxTokens":64,"temperature":0.3}
            }"#,
        )
        .expect("valid json");
        let parts = empty_parts();
        let loose = loose_chat(parse_request_for(&route, &parts, &value));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let msgs = opt_ok(&loose.value.messages);
        assert_eq!(msgs.len(), 1);
        // Bedrock puts the model in the URL, so the body parser leaves
        // it unset — the dispatch layer fills the URL-extracted model.
        assert!(loose.value.model.is_none());
        assert_eq!(*opt_ok(&loose.value.sampling.max_tokens), 64);
    }

    #[test]
    fn parse_request_for_aws_bedrock_converse_stream_uses_same_parser() {
        // ConverseStream's request body is byte-identical to Converse's
        // — the dispatch table routes both through the same parser.
        let route = SpecialRoute::AwsBedrockConverseStream {
            route: lit("/model/anthropic.claude-3-sonnet-20240229-v1:0/converse-stream"),
            credential: None,
            region_capture_group: None,
        };
        let value: serde_json::Value = serde_json::from_slice(
            br#"{"messages":[{"role":"user","content":[{"text":"stream please"}]}]}"#,
        )
        .expect("valid json");
        let parts = empty_parts();
        let loose = loose_chat(parse_request_for(&route, &parts, &value));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        let msgs = opt_ok(&loose.value.messages);
        assert_eq!(msgs.len(), 1);
    }

    #[test]
    fn parse_response_for_aws_bedrock_converse_routes_through() {
        let route = SpecialRoute::AwsBedrockConverse {
            route: lit("/model/anthropic.claude-3-sonnet-20240229-v1:0/converse"),
            credential: None,
            region_capture_group: None,
        };
        let bytes = br#"{
            "output":{"message":{"role":"assistant","content":[{"text":"Tokyo"}]}},
            "stopReason":"end_turn",
            "usage":{"inputTokens":10,"outputTokens":1,"totalTokens":11}
        }"#;
        let loose = loose_chat_response(parse_response_for(&route, bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        assert_eq!(*opt_ok(&loose.value.usage.input), 10);
        assert_eq!(*opt_ok(&loose.value.usage.output), 1);
    }

    #[test]
    fn aws_bedrock_converse_stream_has_no_response_or_streaming_parser() {
        // The streaming wire format is application/vnd.amazon.eventstream
        // (binary frames, not SSE), so no streaming parser is wired up.
        // The non-streaming response_parser is also unwired for the
        // -stream variant — it would never receive a JSON body.
        let route = SpecialRoute::AwsBedrockConverseStream {
            route: lit("/model/m/converse-stream"),
            credential: None,
            region_capture_group: None,
        };
        assert!(streaming_response_parser_for(&route).is_none());
        assert!(response_parser_for(&route).is_none());
    }

    #[test]
    fn aws_bedrock_invoke_model_routes_remain_unparsed() {
        // InvokeModel{,WithResponseStream} forward arbitrary
        // model-specific payloads — left for a follow-up.
        let route = SpecialRoute::AwsBedrockInvokeModel {
            route: lit("/model/m/invoke"),
            credential: None,
            region_capture_group: None,
        };
        assert!(request_parser_for(&route).is_none());
        assert!(response_parser_for(&route).is_none());
        let stream_route = SpecialRoute::AwsBedrockInvokeModelWithResponseStream {
            route: lit("/model/m/invoke-with-response-stream"),
            credential: None,
            region_capture_group: None,
        };
        assert!(request_parser_for(&stream_route).is_none());
        assert!(response_parser_for(&stream_route).is_none());
    }
}
