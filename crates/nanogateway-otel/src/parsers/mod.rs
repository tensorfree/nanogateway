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
pub mod openai_chat;
pub mod openai_embeddings;
pub mod shared;

use crate::loose::Loose;
use crate::parts::{RequestParts, ResponseParts};
use nanogateway_config::SpecialRoute;

/// Function pointer type for non-streaming response parsers.
pub type ResponseParser = fn(&[u8]) -> Loose<ResponseParts>;

/// Function pointer type for request-body parsers.
pub type RequestParser = fn(&[u8]) -> Loose<RequestParts>;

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
        SpecialRoute::AnthropicV1Messages { .. } => Some(anthropic_messages::parse_request),
        _ => None,
    }
}

/// Dispatch table for request-body parsing. Routes without a parser yield
/// an empty `Loose` (no value, no errors) — the caller decides whether to
/// skip the body read entirely via [`has_request_parser`].
pub fn parse_request_for(route: &SpecialRoute, bytes: &[u8]) -> Loose<RequestParts> {
    match request_parser_for(route) {
        Some(p) => p(bytes),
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
        SpecialRoute::AnthropicV1Messages { .. } => Some(anthropic_messages::parse_response),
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
        SpecialRoute::AnthropicV1Messages { .. } => {
            Some(anthropic_messages::parse_streaming_response)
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

    #[test]
    fn has_request_parser_for_supported_routes() {
        assert!(has_request_parser(&SpecialRoute::OpenaiV1ChatCompletions {
            route: lit("/v1/chat/completions"),
            credential: None,
        }));
        assert!(has_request_parser(&SpecialRoute::AnthropicV1Messages {
            route: lit("/v1/messages"),
            credential: None,
        }));
        assert!(!has_request_parser(
            &SpecialRoute::GoogleV1betaModelsGenerateContent {
                route: lit("/x"),
                credential: None,
            }
        ));
    }

    #[test]
    fn parse_request_for_openai_chat_routes_through() {
        let route = SpecialRoute::OpenaiV1ChatCompletions {
            route: lit("/v1/chat/completions"),
            credential: None,
        };
        let bytes = br#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}]}"#;
        let loose = loose_chat(parse_request_for(&route, bytes));
        assert!(loose.is_ok());
        assert_eq!(opt_ok(&loose.value.model), "gpt-4o");
    }

    #[test]
    fn parse_request_for_anthropic_messages_routes_through() {
        let route = SpecialRoute::AnthropicV1Messages {
            route: lit("/v1/messages"),
            credential: None,
        };
        let bytes = br#"{"model":"claude-3-5-sonnet","max_tokens":1,"messages":[{"role":"user","content":"hi"}]}"#;
        let loose = loose_chat(parse_request_for(&route, bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        assert_eq!(opt_ok(&loose.value.model), "claude-3-5-sonnet");
    }

    #[test]
    fn has_request_parser_for_openai_embeddings() {
        assert!(has_request_parser(&SpecialRoute::OpenaiV1Embeddings {
            route: lit("/v1/embeddings"),
            credential: None,
        }));
    }

    #[test]
    fn parse_request_for_openai_embeddings_routes_through() {
        let route = SpecialRoute::OpenaiV1Embeddings {
            route: lit("/v1/embeddings"),
            credential: None,
        };
        let bytes = br#"{"model":"text-embedding-3-small","input":"hello"}"#;
        let loose = loose_embeddings(parse_request_for(&route, bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        assert_eq!(opt_ok(&loose.value.model), "text-embedding-3-small");
    }

    #[test]
    fn parse_request_for_unmapped_route_returns_empty() {
        let route = SpecialRoute::GoogleV1betaModelsGenerateContent {
            route: lit("/x"),
            credential: None,
        };
        // Unmapped routes get the default RequestParts, which is the
        // ChatCompletion variant with no fields set.
        let loose = loose_chat(parse_request_for(&route, b"any bytes"));
        assert!(loose.is_ok());
        assert!(loose.value.model.is_none());
        assert!(loose.value.messages.is_none());
    }

    #[test]
    fn has_response_parser_for_supported_routes() {
        assert!(has_response_parser(
            &SpecialRoute::OpenaiV1ChatCompletions {
                route: lit("/v1/chat/completions"),
                credential: None,
            }
        ));
        assert!(has_response_parser(&SpecialRoute::AnthropicV1Messages {
            route: lit("/v1/messages"),
            credential: None,
        }));
    }

    #[test]
    fn parse_response_for_openai_chat_routes_through() {
        let route = SpecialRoute::OpenaiV1ChatCompletions {
            route: lit("/v1/chat/completions"),
            credential: None,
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
        }));
    }

    #[test]
    fn parse_response_for_openai_embeddings_routes_through() {
        let route = SpecialRoute::OpenaiV1Embeddings {
            route: lit("/v1/embeddings"),
            credential: None,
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
            })
            .is_some()
        );
        assert!(
            streaming_response_parser_for(&SpecialRoute::AnthropicV1Messages {
                route: lit("/v1/messages"),
                credential: None,
            })
            .is_some()
        );
    }

    #[test]
    fn streaming_response_parser_for_openai_chat_routes_through() {
        let route = SpecialRoute::OpenaiV1ChatCompletions {
            route: lit("/v1/chat/completions"),
            credential: None,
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
        };
        let bytes = b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"role\":\"assistant\",\"model\":\"claude-3-5-sonnet\"}}\n\nevent: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\nevent: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
        let loose = loose_chat_response(parse_streaming_response_for(&route, bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        assert_eq!(opt_ok(&loose.value.response_id), "msg_1");
    }
}
