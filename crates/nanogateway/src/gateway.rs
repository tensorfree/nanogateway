//! `/v1/gateway/<schema>/...` ingress.
//!
//! A second URL surface alongside the existing `/v1/proxy/{provider}/{*path}`.
//! Where `/v1/proxy/` is keyed on a *provider* (the request is forwarded
//! verbatim against that provider's configured `special_routes`), `/v1/gateway/`
//! is keyed on a *schema* (one of the well-known LLM API shapes), and the
//! model token in the body or URL is what decides which provider gets
//! called:
//!
//! - `model = "openai::gpt-5-mini"` — direct provider call.
//! - `model = "my_rule"` — routing-entry resolution (PR3 — stubbed below
//!   with 501).
//!
//! This module owns the schema route table, the model-token parser, and the
//! `gateway_handler` axum entrypoint. The actual upstream send lives in
//! `crate::proxy` today; PR2.5 will extract it into `crate::upstream` so
//! `gateway_handler` can dispatch `provider::model` calls end-to-end.

use std::sync::{Arc, LazyLock};

use axum::body::Body;
use axum::extract::State;
use axum::http::StatusCode;
use http::request::Parts;
use metrics::counter;
use nanogateway_config::SpecialRouteKind;
use regex::Regex;
use serde::Deserialize;
use serde_json::Value;

use crate::proxy::AppState;

/// Static route table mapping inbound `/v1/gateway/<schema>/...` paths to a
/// [`SpecialRouteKind`]. URL-based schemas (Google, Vertex, Bedrock) include
/// a single capture group containing the model token; body-based schemas
/// (OpenAI, Anthropic) match a literal path and pull the model from the
/// JSON body.
///
/// Each `(kind, pattern)` pair is also paired with the `(provider-side)`
/// path that the request should be forwarded to upstream — but path
/// rewriting is PR2.5's job, so this table only carries `kind` and `pattern`
/// for now.
struct GatewayRoute {
    kind: SpecialRouteKind,
    pattern: Regex,
}

/// Result of matching an inbound path against [`GATEWAY_ROUTES`].
#[derive(Debug, PartialEq, Eq)]
pub struct GatewayMatch<'a> {
    pub kind: SpecialRouteKind,
    /// Model token captured from the URL, for URL-based schemas. `None`
    /// for body-based schemas — the caller must pull `model` from the
    /// JSON body instead.
    pub url_model: Option<&'a str>,
}

/// The full set of gateway routes the gateway exposes. Anchored with `^$` so
/// partial matches don't accidentally pick up paths intended for another
/// schema. Built lazily at first use; the regexes are static and never
/// rebuilt.
#[expect(
    clippy::expect_used,
    reason = "Patterns are static literals; a compile-time test pins them via `match_gateway_path_all_kinds_round_trip`."
)]
static GATEWAY_ROUTES: LazyLock<Vec<GatewayRoute>> = LazyLock::new(|| {
    fn lit(kind: SpecialRouteKind, path: &str) -> GatewayRoute {
        GatewayRoute {
            kind,
            pattern: Regex::new(&format!("^{}$", regex::escape(path))).expect("static regex"),
        }
    }
    fn re(kind: SpecialRouteKind, pattern: &str) -> GatewayRoute {
        GatewayRoute {
            kind,
            pattern: Regex::new(pattern).expect("static regex"),
        }
    }
    vec![
        // Body-based — model token lives in the JSON body's `model` field.
        lit(
            SpecialRouteKind::OpenaiV1ChatCompletions,
            "/v1/gateway/openai/v1/chat/completions",
        ),
        lit(
            SpecialRouteKind::OpenaiV1Responses,
            "/v1/gateway/openai/v1/responses",
        ),
        lit(
            SpecialRouteKind::OpenaiV1Embeddings,
            "/v1/gateway/openai/v1/embeddings",
        ),
        lit(
            SpecialRouteKind::AnthropicV1Messages,
            "/v1/gateway/anthropic/v1/messages",
        ),
        // URL-based — single capture group holds the model token.
        re(
            SpecialRouteKind::GoogleV1betaModelsGenerateContent,
            r"^/v1/gateway/google/v1beta/models/([^/]+):generateContent$",
        ),
        re(
            SpecialRouteKind::GoogleV1betaModelsStreamGenerateContent,
            r"^/v1/gateway/google/v1beta/models/([^/]+):streamGenerateContent$",
        ),
        re(
            SpecialRouteKind::GcpVertexV1ModelsGenerateContent,
            r"^/v1/gateway/gcp_vertex/v1/projects/[^/]+/locations/[^/]+/publishers/[^/]+/models/([^/]+):generateContent$",
        ),
        re(
            SpecialRouteKind::GcpVertexV1ModelsStreamGenerateContent,
            r"^/v1/gateway/gcp_vertex/v1/projects/[^/]+/locations/[^/]+/publishers/[^/]+/models/([^/]+):streamGenerateContent$",
        ),
        re(
            SpecialRouteKind::AwsBedrockConverse,
            r"^/v1/gateway/aws_bedrock/model/([^/]+)/converse$",
        ),
        re(
            SpecialRouteKind::AwsBedrockConverseStream,
            r"^/v1/gateway/aws_bedrock/model/([^/]+)/converse-stream$",
        ),
        re(
            SpecialRouteKind::AwsBedrockInvokeModel,
            r"^/v1/gateway/aws_bedrock/model/([^/]+)/invoke$",
        ),
        re(
            SpecialRouteKind::AwsBedrockInvokeModelWithResponseStream,
            r"^/v1/gateway/aws_bedrock/model/([^/]+)/invoke-with-response-stream$",
        ),
    ]
});

/// Match an inbound path against [`GATEWAY_ROUTES`]. Returns the matched
/// [`SpecialRouteKind`] and, for URL-based schemas, the captured model token.
pub fn match_gateway_path(path: &str) -> Option<GatewayMatch<'_>> {
    for route in GATEWAY_ROUTES.iter() {
        if let Some(caps) = route.pattern.captures(path) {
            return Some(GatewayMatch {
                kind: route.kind,
                url_model: caps.get(1).map(|m| m.as_str()),
            });
        }
    }
    None
}

/// A parsed `model` field — either a direct `provider::model` reference or
/// a bare routing-entry name.
#[derive(Debug, PartialEq, Eq)]
pub enum ModelRef<'a> {
    Direct { provider: &'a str, model: &'a str },
    Routing(&'a str),
}

/// Errors emitted by [`parse_model_token`].
#[derive(Debug, PartialEq, Eq)]
pub enum ParseModelTokenError {
    Empty,
    MultipleSeparators,
    EmptyProvider,
    EmptyModel,
}

impl ParseModelTokenError {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Empty => "model token is empty",
            Self::MultipleSeparators => {
                "model token must contain at most one `::` separator (got more than one)"
            }
            Self::EmptyProvider => "model token's provider half is empty",
            Self::EmptyModel => "model token's model half is empty",
        }
    }
}

/// Parse a `model` token into either a direct `provider::model` reference
/// or a routing-entry name. `::` is the literal separator; exactly zero
/// or one occurrence is allowed, and both halves of a separator-bearing
/// token must be non-empty.
pub fn parse_model_token(token: &str) -> Result<ModelRef<'_>, ParseModelTokenError> {
    if token.is_empty() {
        return Err(ParseModelTokenError::Empty);
    }
    let mut split = token.split("::");
    let first = split.next().ok_or(ParseModelTokenError::EmptyProvider)?;
    let second = split.next();
    if split.next().is_some() {
        return Err(ParseModelTokenError::MultipleSeparators);
    }
    match second {
        None => Ok(ModelRef::Routing(first)),
        Some(model) => {
            if first.is_empty() {
                return Err(ParseModelTokenError::EmptyProvider);
            }
            if model.is_empty() {
                return Err(ParseModelTokenError::EmptyModel);
            }
            Ok(ModelRef::Direct {
                provider: first,
                model,
            })
        }
    }
}

#[derive(Deserialize)]
struct ModelField {
    model: Value,
}

/// Pull the model token from the inbound request — either the URL capture
/// (URL-based schemas) or the `model` field of the JSON body (body-based
/// schemas). Returns the token string on success or an error tuple
/// `(StatusCode, message)` describing why extraction failed.
fn extract_model_token<'a>(
    gateway_match: &'a GatewayMatch<'_>,
    body: &'a bytes::Bytes,
) -> Result<String, (StatusCode, String)> {
    if let Some(url_model) = gateway_match.url_model {
        return Ok(url_model.to_owned());
    }
    if body.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "empty request body".to_string()));
    }
    let parsed: ModelField = serde_json::from_slice(body).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            format!("invalid request body: {e}"),
        )
    })?;
    let model = parsed.model.as_str().ok_or((
        StatusCode::BAD_REQUEST,
        "`model` field in body must be a string".to_string(),
    ))?;
    Ok(model.to_owned())
}

/// Axum handler for `/v1/gateway/<schema>/...`.
///
/// v1 scope: parses the path → schema, the body/URL → model token, and
/// returns 501 for both direct (`provider::model`) and routing-entry
/// dispatch. PR2.5 will wire direct dispatch through `crate::upstream::send_once`;
/// PR3 wires routing-entry execution.
pub async fn gateway_handler(
    State(state): State<Arc<AppState>>,
    parts: Parts,
    body: bytes::Bytes,
) -> axum::response::Response {
    counter!("nanogateway_request_total").increment(1);

    let Some(gateway_match) = match_gateway_path(parts.uri.path()) else {
        return error_response(
            StatusCode::NOT_FOUND,
            "unknown gateway route; expected `/v1/gateway/<schema>/...`",
        );
    };

    let token = match extract_model_token(&gateway_match, &body) {
        Ok(t) => t,
        Err((status, msg)) => return error_response(status, &msg),
    };

    let parsed = match parse_model_token(&token) {
        Ok(p) => p,
        Err(e) => return error_response(StatusCode::BAD_REQUEST, e.as_str()),
    };

    match parsed {
        ModelRef::Direct { provider, model } => {
            let Some(provider_cfg) = state.config.providers.get(provider) else {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "unknown provider in `provider::model` token",
                );
            };
            // Schema match: provider must declare a special_route of the
            // matched kind. We don't pick a specific named route here — the
            // direct surface doesn't take a `special_route` disambiguator,
            // so any route of the kind is acceptable. PR2.5 will pick the
            // unnamed (default-named) one when multiple exist.
            let has_kind = provider_cfg
                .special_routes
                .iter()
                .any(|sr| sr.kind() == gateway_match.kind);
            if !has_kind {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "provider does not declare a `special_route` of this schema's kind",
                );
            }
            let _ = model;
            error_response(
                StatusCode::NOT_IMPLEMENTED,
                "direct `provider::model` dispatch via `/v1/gateway/...` is not yet implemented (PR2.5)",
            )
        }
        ModelRef::Routing(name) => {
            let Some(entry) = state.config.routing.get(name) else {
                return error_response(StatusCode::BAD_REQUEST, "unknown routing entry name");
            };
            if entry.special_route != gateway_match.kind {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "routing entry's `special_route` type does not match the gateway schema",
                );
            }
            error_response(
                StatusCode::NOT_IMPLEMENTED,
                "routing-entry dispatch via `/v1/gateway/...` is not yet implemented (PR3)",
            )
        }
    }
}

fn error_response(status: StatusCode, message: &str) -> axum::response::Response {
    let body = format!("{message}\n");
    axum::response::Response::builder()
        .status(status)
        .body(Body::from(body))
        .unwrap_or_else(|_| {
            let mut resp = axum::response::Response::new(Body::empty());
            *resp.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
            resp
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn match_gateway_path_openai_chat() {
        let m = match_gateway_path("/v1/gateway/openai/v1/chat/completions").expect("matches");
        assert_eq!(m.kind, SpecialRouteKind::OpenaiV1ChatCompletions);
        assert!(m.url_model.is_none());
    }

    #[test]
    fn match_gateway_path_anthropic_messages() {
        let m = match_gateway_path("/v1/gateway/anthropic/v1/messages").expect("matches");
        assert_eq!(m.kind, SpecialRouteKind::AnthropicV1Messages);
        assert!(m.url_model.is_none());
    }

    #[test]
    fn match_gateway_path_google_generate_content_captures_model() {
        let m =
            match_gateway_path("/v1/gateway/google/v1beta/models/gemini-2.0-flash:generateContent")
                .expect("matches");
        assert_eq!(m.kind, SpecialRouteKind::GoogleV1betaModelsGenerateContent);
        assert_eq!(m.url_model, Some("gemini-2.0-flash"));
    }

    #[test]
    fn match_gateway_path_google_stream_distinct_from_unary() {
        let stream = match_gateway_path(
            "/v1/gateway/google/v1beta/models/gemini-2.0-flash:streamGenerateContent",
        )
        .expect("stream matches");
        assert_eq!(
            stream.kind,
            SpecialRouteKind::GoogleV1betaModelsStreamGenerateContent
        );
        let unary =
            match_gateway_path("/v1/gateway/google/v1beta/models/gemini-2.0-flash:generateContent")
                .expect("unary matches");
        assert_eq!(
            unary.kind,
            SpecialRouteKind::GoogleV1betaModelsGenerateContent,
        );
    }

    #[test]
    fn match_gateway_path_gcp_vertex_captures_model() {
        let m = match_gateway_path(
            "/v1/gateway/gcp_vertex/v1/projects/p/locations/us-central1/publishers/google/models/gemini-2.0-flash:generateContent",
        )
        .expect("matches");
        assert_eq!(m.kind, SpecialRouteKind::GcpVertexV1ModelsGenerateContent);
        assert_eq!(m.url_model, Some("gemini-2.0-flash"));
    }

    #[test]
    fn match_gateway_path_aws_bedrock_variants() {
        let cases = [
            (
                "/v1/gateway/aws_bedrock/model/m/converse",
                SpecialRouteKind::AwsBedrockConverse,
            ),
            (
                "/v1/gateway/aws_bedrock/model/m/converse-stream",
                SpecialRouteKind::AwsBedrockConverseStream,
            ),
            (
                "/v1/gateway/aws_bedrock/model/m/invoke",
                SpecialRouteKind::AwsBedrockInvokeModel,
            ),
            (
                "/v1/gateway/aws_bedrock/model/m/invoke-with-response-stream",
                SpecialRouteKind::AwsBedrockInvokeModelWithResponseStream,
            ),
        ];
        for (path, expected_kind) in cases {
            let m = match_gateway_path(path).expect(path);
            assert_eq!(m.kind, expected_kind, "kind for {path}");
            assert_eq!(m.url_model, Some("m"), "url_model for {path}");
        }
    }

    /// URL-based gateway routes must accept `provider::model` tokens in the
    /// model position so direct dispatch is reachable through every URL
    /// schema. Covers all URL-based routes (Google, Vertex, Bedrock) and
    /// asserts that the captured token round-trips through
    /// `parse_model_token` as `ModelRef::Direct`.
    #[test]
    fn match_gateway_path_captures_direct_provider_model_token() {
        let cases = [
            (
                "/v1/gateway/google/v1beta/models/google::gemini-2.0-flash:generateContent",
                SpecialRouteKind::GoogleV1betaModelsGenerateContent,
                "google::gemini-2.0-flash",
            ),
            (
                "/v1/gateway/google/v1beta/models/google::gemini-2.0-flash:streamGenerateContent",
                SpecialRouteKind::GoogleV1betaModelsStreamGenerateContent,
                "google::gemini-2.0-flash",
            ),
            (
                "/v1/gateway/gcp_vertex/v1/projects/p/locations/us-central1/publishers/google/models/gcp_vertex::gemini-2.0-flash:generateContent",
                SpecialRouteKind::GcpVertexV1ModelsGenerateContent,
                "gcp_vertex::gemini-2.0-flash",
            ),
            (
                "/v1/gateway/gcp_vertex/v1/projects/p/locations/us-central1/publishers/google/models/gcp_vertex::gemini-2.0-flash:streamGenerateContent",
                SpecialRouteKind::GcpVertexV1ModelsStreamGenerateContent,
                "gcp_vertex::gemini-2.0-flash",
            ),
            (
                "/v1/gateway/aws_bedrock/model/aws_bedrock::claude-3/converse",
                SpecialRouteKind::AwsBedrockConverse,
                "aws_bedrock::claude-3",
            ),
            (
                "/v1/gateway/aws_bedrock/model/aws_bedrock::claude-3/converse-stream",
                SpecialRouteKind::AwsBedrockConverseStream,
                "aws_bedrock::claude-3",
            ),
            (
                "/v1/gateway/aws_bedrock/model/aws_bedrock::claude-3/invoke",
                SpecialRouteKind::AwsBedrockInvokeModel,
                "aws_bedrock::claude-3",
            ),
            (
                "/v1/gateway/aws_bedrock/model/aws_bedrock::claude-3/invoke-with-response-stream",
                SpecialRouteKind::AwsBedrockInvokeModelWithResponseStream,
                "aws_bedrock::claude-3",
            ),
        ];
        for (path, expected_kind, expected_model) in cases {
            let m = match_gateway_path(path).expect(path);
            assert_eq!(m.kind, expected_kind, "kind for {path}");
            assert_eq!(m.url_model, Some(expected_model), "url_model for {path}");
            let (provider, model) = expected_model.split_once("::").expect("test token has ::");
            assert_eq!(
                parse_model_token(expected_model),
                Ok(ModelRef::Direct { provider, model }),
                "parse_model_token for {expected_model}",
            );
        }
    }

    /// Greedy `[^/]+` plus the anchored trailing literal must still
    /// disambiguate `:generateContent` from `:streamGenerateContent` —
    /// each path may only match its own kind, even when the model token
    /// itself contains `::`.
    #[test]
    fn match_gateway_path_generate_vs_stream_disambiguation_with_double_colon() {
        let unary = match_gateway_path(
            "/v1/gateway/google/v1beta/models/google::gemini-2.0-flash:generateContent",
        )
        .expect("unary matches");
        assert_eq!(
            unary.kind,
            SpecialRouteKind::GoogleV1betaModelsGenerateContent,
        );
        let stream = match_gateway_path(
            "/v1/gateway/google/v1beta/models/google::gemini-2.0-flash:streamGenerateContent",
        )
        .expect("stream matches");
        assert_eq!(
            stream.kind,
            SpecialRouteKind::GoogleV1betaModelsStreamGenerateContent,
        );
    }

    #[test]
    fn match_gateway_path_unknown_returns_none() {
        assert!(match_gateway_path("/v1/gateway/openai/v1/chat/completionz").is_none());
        assert!(match_gateway_path("/v1/gateway/").is_none());
        assert!(match_gateway_path("/v1/proxy/openai/v1/chat/completions").is_none());
        assert!(match_gateway_path("/v1/gateway/google/v1beta/models/").is_none());
    }

    /// Every `SpecialRouteKind` variant must have at least one gateway-route
    /// entry. If we ever add a kind without surfacing it through `/v1/gateway/`,
    /// this test fails so we notice.
    #[test]
    fn match_gateway_path_all_kinds_round_trip() {
        let kinds_covered: std::collections::HashSet<_> =
            GATEWAY_ROUTES.iter().map(|r| r.kind).collect();
        let all_kinds = [
            SpecialRouteKind::AnthropicV1Messages,
            SpecialRouteKind::AwsBedrockConverse,
            SpecialRouteKind::AwsBedrockConverseStream,
            SpecialRouteKind::AwsBedrockInvokeModel,
            SpecialRouteKind::AwsBedrockInvokeModelWithResponseStream,
            SpecialRouteKind::GcpVertexV1ModelsGenerateContent,
            SpecialRouteKind::GcpVertexV1ModelsStreamGenerateContent,
            SpecialRouteKind::GoogleV1betaModelsGenerateContent,
            SpecialRouteKind::GoogleV1betaModelsStreamGenerateContent,
            SpecialRouteKind::OpenaiV1ChatCompletions,
            SpecialRouteKind::OpenaiV1Embeddings,
            SpecialRouteKind::OpenaiV1Responses,
        ];
        for k in all_kinds {
            assert!(kinds_covered.contains(&k), "no gateway route for {k:?}");
        }
    }

    #[test]
    fn parse_model_token_direct() {
        assert_eq!(
            parse_model_token("openai::gpt-5-mini"),
            Ok(ModelRef::Direct {
                provider: "openai",
                model: "gpt-5-mini",
            }),
        );
    }

    #[test]
    fn parse_model_token_routing() {
        assert_eq!(
            parse_model_token("my_rule"),
            Ok(ModelRef::Routing("my_rule"))
        );
    }

    #[test]
    fn parse_model_token_rejects_empty() {
        assert_eq!(parse_model_token(""), Err(ParseModelTokenError::Empty));
    }

    #[test]
    fn parse_model_token_rejects_empty_provider_or_model() {
        assert_eq!(
            parse_model_token("::gpt-5"),
            Err(ParseModelTokenError::EmptyProvider),
        );
        assert_eq!(
            parse_model_token("openai::"),
            Err(ParseModelTokenError::EmptyModel),
        );
        assert_eq!(
            parse_model_token("::"),
            Err(ParseModelTokenError::EmptyProvider)
        );
    }

    #[test]
    fn parse_model_token_rejects_multiple_separators() {
        assert_eq!(
            parse_model_token("a::b::c"),
            Err(ParseModelTokenError::MultipleSeparators),
        );
    }
}
