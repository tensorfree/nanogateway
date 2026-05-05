//! Per-provider parsers + the dispatch entry point that
//! [`crate::middleware`] / `proxy_handler` use to convert an inbound request
//! body into [`crate::RequestParts`].
//!
//! Each submodule supplies typed Rust mirrors (request, response, streaming
//! response in later PRs) plus `LooseParseFromBytes` + `IntoGenAi` impls.
//! [`parse_request_for`] dispatches on the matched [`SpecialRoute`] variant.
//!
//! v1 ships parsers for OpenAI Chat Completions (PR 7 — this PR) and
//! Anthropic Messages (PR 10). All other `SpecialRoute` variants currently
//! return an empty [`Loose<RequestParts>`] — the inner CLIENT span still
//! gets non-content attributes (provider, operation, model from URL when
//! available) via §12's best-effort path.

pub mod anthropic_messages;
pub mod openai_chat;

use crate::loose::Loose;
use crate::parts::RequestParts;
use nanogateway_config::SpecialRoute;

/// Returns `true` if a request-body parser exists for this route variant.
/// `proxy_handler` consults this before reading the request body — for
/// routes with no parser there's no point spending parse-time.
pub fn has_request_parser(route: &SpecialRoute) -> bool {
    matches!(route, SpecialRoute::OpenaiV1ChatCompletions { .. })
}

/// Dispatch table: bytes → typed mirror → `RequestParts` keyed on the
/// matched [`SpecialRoute`] variant. Routes without a parser yield an empty
/// `Loose` (no value, no errors) — the caller decides whether to skip the
/// body read entirely via [`has_request_parser`].
pub fn parse_request_for(route: &SpecialRoute, bytes: &[u8]) -> Loose<RequestParts> {
    match route {
        SpecialRoute::OpenaiV1ChatCompletions { .. } => openai_chat::parse_request(bytes),
        // Other variants land in PRs 9 (OpenAI streaming response is
        // separate from the request parser) and 10 (Anthropic). Until
        // they ship, fall through to the empty default.
        _ => Loose::ok(RequestParts::default()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nanogateway_config::LiteralOrRegex;

    fn lit(s: &str) -> LiteralOrRegex {
        LiteralOrRegex::Literal(s.into())
    }

    #[test]
    fn has_request_parser_only_openai_chat_for_now() {
        assert!(has_request_parser(&SpecialRoute::OpenaiV1ChatCompletions {
            route: lit("/v1/chat/completions"),
            credential: None,
        }));
        // PR 10 will flip this on for Anthropic.
        assert!(!has_request_parser(&SpecialRoute::AnthropicV1Messages {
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
        let loose = parse_request_for(&route, bytes);
        assert!(loose.is_ok());
        assert_eq!(loose.value.model.as_deref(), Some("gpt-4o"));
    }

    #[test]
    fn parse_request_for_unmapped_route_returns_empty() {
        let route = SpecialRoute::AnthropicV1Messages {
            route: lit("/v1/messages"),
            credential: None,
        };
        let loose = parse_request_for(&route, b"any bytes");
        assert!(loose.is_ok());
        assert!(loose.value.model.is_none());
        assert!(loose.value.messages.is_none());
    }
}
