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
//! - `model = "my_rule"` — routing-entry resolution via the strategy
//!   executor in `crate::strategy`.
//!
//! This module owns the schema route table, the model-token parser, and the
//! `gateway_handler` axum entrypoint. The actual upstream send is delegated
//! to `crate::strategy::dispatch_resolved` (and onward to
//! `crate::upstream::send_once`) once we've resolved provider/model and
//! rewritten the body.
//!
//! v1 dispatch scope:
//! - Body-based schemas (OpenAI, Anthropic) → full direct dispatch with
//!   JSON `model` field rewrite.
//! - URL-based schemas (Google, Vertex, Bedrock) → full direct dispatch
//!   with URL model-token rewrite; the body forwards verbatim.
//! - AWS-credentialed providers (Bedrock) → region is derived from the
//!   inbound SigV4 `Authorization` header (the gateway URL doesn't carry
//!   region). Requests without a SigV4 header are rejected with 400.
//! - Routing-entry resolution → `Strategy::Request` is fully wired through
//!   the strategy executor; `Strategy::Fallback` returns 501 (PR4).

use std::sync::{Arc, LazyLock};

use axum::extract::State;
use bytes::Bytes;
use http::request::Parts;
use metrics::counter;
use nanogateway_config::SpecialRouteKind;
use regex::Regex;

use crate::error::NanogatewayError;
use crate::proxy::AppState;
use crate::strategy::{AttemptOutcome, InboundContext, dispatch_resolved, execute_routing_entry};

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

/// URL-captured model token plus its byte range in the matched input path.
/// Packaged together so the dispatcher can splice the resolved model into
/// the *captured* segment by range instead of searching for the token
/// text, which would silently mutate the wrong segment when the same text
/// also appears earlier in the URL (e.g. a Vertex project/location whose
/// name collides with the model).
#[derive(Debug, PartialEq, Eq, Clone)]
pub struct UrlModelCapture<'a> {
    pub value: &'a str,
    pub range: std::ops::Range<usize>,
}

/// Result of matching an inbound path against [`GATEWAY_ROUTES`].
#[derive(Debug, PartialEq, Eq)]
pub struct GatewayMatch<'a> {
    pub kind: SpecialRouteKind,
    /// Model token captured from the URL, for URL-based schemas. `None`
    /// for body-based schemas — the caller must pull `model` from the
    /// JSON body instead.
    pub url_model: Option<UrlModelCapture<'a>>,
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
        // URL-based — single capture group holds the model token. The
        // captured token must allow `:` so a `provider::model` form
        // (e.g. `openai::gpt-5`) survives the URL. `[^/]+` is greedy and
        // pairs with the anchored literal suffix to land the split at the
        // *last* `:` before `generateContent` / `streamGenerateContent`.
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
        // Anthropic-only on the gateway path: the variant name itself
        // encodes the wire format (`...RawPredictAnthropic`), and the
        // parser dispatch in `nanogateway-otel/src/parsers/mod.rs`
        // hardwires it to `anthropic_messages`. Matching
        // `publishers/anthropic/` here keeps the `/v1/gateway/` surface
        // aligned with the `defaults.toml` proxy route's publisher
        // restriction; other Vertex publishers (Mistral, Llama, OSS via
        // Model Garden) would need their own kind-per-wire-format
        // variants.
        re(
            SpecialRouteKind::GcpVertexV1ModelsRawPredictAnthropic,
            r"^/v1/gateway/gcp_vertex/v1/projects/[^/]+/locations/[^/]+/publishers/anthropic/models/([^/]+):rawPredict$",
        ),
        re(
            SpecialRouteKind::GcpVertexV1ModelsStreamRawPredictAnthropic,
            r"^/v1/gateway/gcp_vertex/v1/projects/[^/]+/locations/[^/]+/publishers/anthropic/models/([^/]+):streamRawPredict$",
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
                url_model: caps.get(1).map(|m| UrlModelCapture {
                    value: m.as_str(),
                    range: m.range(),
                }),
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

/// Pull the model token from the inbound request — either the URL capture
/// (URL-based schemas) or the `model` field of the parsed JSON body
/// (body-based schemas). The body is parsed once upfront by the caller, so
/// this function only inspects the already-parsed `Value`.
fn extract_model_token(
    gateway_match: &GatewayMatch<'_>,
    parsed_body: &serde_json::Value,
) -> Result<String, NanogatewayError> {
    if let Some(url_model) = gateway_match.url_model.as_ref() {
        return Ok(url_model.value.to_owned());
    }
    let model = parsed_body
        .get("model")
        .and_then(|v| v.as_str())
        .ok_or(NanogatewayError::ModelFieldNotString)?
        .to_owned();
    Ok(model)
}

/// Axum handler for `/v1/gateway/<schema>/...`.
///
/// v1 dispatch scope:
/// - `provider::model` against a body-based provider: end-to-end through
///   [`dispatch_resolved`].
/// - URL-based schemas: full direct dispatch with URL model-token rewrite.
/// - AWS-credentialed providers: region from SigV4 header.
/// - Routing entries: `Strategy::Request` dispatches via
///   [`execute_routing_entry`]; `Strategy::Fallback` returns 501.
pub async fn gateway_handler(
    State(state): State<Arc<AppState>>,
    parts: Parts,
    body: Bytes,
) -> Result<axum::response::Response, NanogatewayError> {
    counter!("nanogateway_request_total").increment(1);

    let Some(gateway_match) = match_gateway_path(parts.uri.path()) else {
        return Err(NanogatewayError::UnknownGatewayRoute);
    };

    // All gateway requests must carry a valid JSON body. Body-based schemas
    // need it to read `model`; URL-based schemas read `model` from the URL
    // but the body is still expected to be JSON so `dispatch_direct` and
    // OTel's request parser can rely on a non-optional `Value`.
    if body.is_empty() {
        return Err(NanogatewayError::EmptyRequestBody);
    }
    let parsed_body: serde_json::Value = serde_json::from_slice(&body)
        .map_err(|e| NanogatewayError::InvalidRequestBody(e.to_string()))?;

    let token = extract_model_token(&gateway_match, &parsed_body)?;

    let parsed_ref =
        parse_model_token(&token).map_err(|e| NanogatewayError::InvalidModelToken(e.as_str()))?;

    // Hoist the fields we need out of `gateway_match` so we can move `parts`
    // and `body` into the dispatch path without tripping on
    // `gateway_match`'s borrow against `parts.uri`.
    let kind = gateway_match.kind;
    let url_model_range = gateway_match.url_model.as_ref().map(|c| c.range.clone());

    match parsed_ref {
        ModelRef::Direct { provider, model } => {
            dispatch_direct(
                state,
                parts,
                parsed_body,
                body,
                kind,
                url_model_range,
                provider.to_owned(),
                model.to_owned(),
            )
            .await
        }
        ModelRef::Routing(name) => {
            // Verify the routing entry exists + kind matches before
            // building the inbound context. The entry borrow is dropped
            // before we move `state` into `execute_routing_entry`.
            let Some(entry_special_route) = state.config.routing.get(name).map(|e| e.special_route)
            else {
                return Err(NanogatewayError::UnknownRoutingEntry(name.to_owned()));
            };
            if entry_special_route != kind {
                return Err(NanogatewayError::RoutingEntrySchemaMismatch);
            }
            let inbound = InboundContext {
                parts,
                body,
                parsed_body,
                kind,
                url_model_range,
            };
            execute_routing_entry(state, name, &inbound).await
        }
    }
}

/// `ModelRef::Direct` path: pick a matching `special_route` by kind, build
/// the inbound context, and hand off to [`dispatch_resolved`].
#[expect(
    clippy::too_many_arguments,
    reason = "Threads inbound context + parsed gateway state into a single dispatch step; splitting would just pass tuples."
)]
async fn dispatch_direct(
    state: Arc<AppState>,
    parts: Parts,
    parsed_body: serde_json::Value,
    body: Bytes,
    kind: SpecialRouteKind,
    url_model_range: Option<std::ops::Range<usize>>,
    provider_name: String,
    model: String,
) -> Result<axum::response::Response, NanogatewayError> {
    let Some(provider) = state.config.providers.get(provider_name.as_str()) else {
        return Err(NanogatewayError::UnknownProviderInToken(provider_name));
    };

    // Schema match: the provider must declare a `special_route` of the
    // matched kind. Direct dispatch doesn't carry a `name` disambiguator
    // (that lives on routing entries), so when a provider declares multiple
    // siblings of the same kind — config validation allows distinctly-named
    // siblings plus at most one unnamed — the only defensible pick is the
    // unnamed default (`effective_name() == kind.as_str()`). Picking by
    // declaration order would silently route to a named sibling and apply
    // its upstream path/credential overrides to traffic that didn't ask
    // for them; if all siblings are named, the request is ambiguous and
    // must be rejected rather than guessed.
    let same_kind: Vec<usize> = provider
        .special_routes
        .iter()
        .enumerate()
        .filter(|(_, sr)| sr.kind() == kind)
        .map(|(i, _)| i)
        .collect();
    let matched_special_route_index = match same_kind.as_slice() {
        [] => return Err(NanogatewayError::ProviderSchemaMismatch),
        [only] => *only,
        many => match many
            .iter()
            .copied()
            .find(|&i| provider.special_routes[i].effective_name() == kind.as_str())
        {
            Some(i) => i,
            None => {
                return Err(NanogatewayError::AmbiguousDirectDispatch {
                    provider: provider_name,
                    kind: kind.as_str(),
                });
            }
        },
    };

    // If the matched route declares a method constraint, the inbound request
    // method must match — otherwise the client asked for a kind whose
    // configured method differs from what they sent, which is a schema
    // mismatch on the gateway surface.
    if let Some(required) = provider.special_routes[matched_special_route_index]
        .route()
        .method
        .as_ref()
        && required != parts.method
    {
        return Err(NanogatewayError::ProviderSchemaMismatch);
    }

    let inbound = InboundContext {
        parts,
        body,
        parsed_body,
        kind,
        url_model_range,
    };
    // Direct dispatch wraps every upstream failure into the gateway's
    // `UpstreamEnvelope`: network errors and any non-2xx upstream response
    // both flow back as `AttemptOutcome::Wrapped` and surface as a 503
    // envelope. 2xx upstream responses still pass through verbatim.
    match dispatch_resolved(
        &state,
        provider_name.as_str(),
        model.as_str(),
        matched_special_route_index,
        &inbound,
    )
    .await
    {
        AttemptOutcome::Committed(resp) => Ok(resp),
        AttemptOutcome::Wrapped(entry) => Err(direct_dispatch_envelope(entry)),
    }
}

/// Build the 503 `UpstreamEnvelope` for a single-attempt direct dispatch
/// that wrapped. The message distinguishes the two failure modes so
/// operators can tell at a glance whether the upstream was unreachable
/// (`status_code: null`) or returned an error response (`status_code:
/// <code>`).
fn direct_dispatch_envelope(entry: crate::error::RequestEntry) -> NanogatewayError {
    let message = match entry.status_code {
        Some(code) => format!(
            "upstream `{provider}` returned HTTP {code}",
            provider = entry.provider,
        ),
        None => format!(
            "upstream `{provider}` request failed: {body}",
            provider = entry.provider,
            body = entry.response_body,
        ),
    };
    NanogatewayError::UpstreamEnvelope {
        status: http::StatusCode::SERVICE_UNAVAILABLE,
        message,
        requests: vec![entry],
    }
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
        assert_eq!(
            m.url_model.as_ref().map(|c| c.value),
            Some("gemini-2.0-flash")
        );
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
        assert_eq!(
            m.url_model.as_ref().map(|c| c.value),
            Some("gemini-2.0-flash")
        );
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
            assert_eq!(
                m.url_model.as_ref().map(|c| c.value),
                Some("m"),
                "url_model for {path}",
            );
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
            assert_eq!(
                m.url_model.as_ref().map(|c| c.value),
                Some(expected_model),
                "url_model for {path}",
            );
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
            SpecialRouteKind::GcpVertexV1ModelsRawPredictAnthropic,
            SpecialRouteKind::GcpVertexV1ModelsStreamRawPredictAnthropic,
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

    #[test]
    fn match_gateway_path_url_based_accepts_provider_model_token() {
        // The URL form `provider::model` contains `::` — the regex must
        // greedy-capture it as the model token while still terminating on
        // `:generateContent`.
        let m = match_gateway_path(
            "/v1/gateway/google/v1beta/models/google_ai_studio::gemini-2.0-flash:generateContent",
        )
        .expect("matches");
        assert_eq!(m.kind, SpecialRouteKind::GoogleV1betaModelsGenerateContent);
        assert_eq!(
            m.url_model.as_ref().map(|c| c.value),
            Some("google_ai_studio::gemini-2.0-flash"),
        );
    }

    #[test]
    fn match_gateway_path_url_based_token_with_colons_for_vertex() {
        let m = match_gateway_path(
            "/v1/gateway/gcp_vertex/v1/projects/p/locations/l/publishers/anthropic/models/gcp_vertex::claude-sonnet-4-5@20250929:generateContent",
        )
        .expect("matches");
        assert_eq!(m.kind, SpecialRouteKind::GcpVertexV1ModelsGenerateContent);
        assert_eq!(
            m.url_model.as_ref().map(|c| c.value),
            Some("gcp_vertex::claude-sonnet-4-5@20250929"),
        );
    }

    /// `match_gateway_path` must surface the capture's byte range for
    /// URL-based routes so the dispatcher can splice precisely. For
    /// body-based routes `url_model` is `None` (no URL capture).
    #[test]
    fn match_gateway_path_returns_capture_range_for_url_based_routes() {
        let path = "/v1/gateway/google/v1beta/models/gemini-2.0-flash:generateContent";
        let m = match_gateway_path(path).expect("matches");
        let capture = m
            .url_model
            .as_ref()
            .expect("URL-based route captures a model");
        assert_eq!(&path[capture.range.clone()], "gemini-2.0-flash");
        assert_eq!(capture.value, "gemini-2.0-flash");

        let body_path = "/v1/gateway/openai/v1/chat/completions";
        let body_m = match_gateway_path(body_path).expect("matches");
        assert!(body_m.url_model.is_none());
    }
}
