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
//! `gateway_handler` axum entrypoint. The actual upstream send is delegated
//! to `crate::upstream::send_once` once we've resolved provider/model and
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
//! - Routing-entry resolution → 501 (PR3).

use std::sync::{Arc, LazyLock};

use axum::extract::{Extension, State};
use bytes::Bytes;
use http::HeaderMap;
use http::request::Parts;
use metrics::counter;
use nanogateway_aws::region_from_sigv4_auth_header;
use nanogateway_config::{LiteralOrRegex, SpecialRouteKind, is_allowed};
use regex::Regex;
use tensorzero_auth::middleware::RequestApiKeyExtension;

use crate::error::NanogatewayError;
use crate::proxy::{AppState, ProviderCredential, UNAUTHENTICATED_WORKSPACE};
use crate::upstream::{ResolvedAttempt, send_once};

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

/// Strip the `/v1/gateway/<schema>/` prefix from an inbound path, yielding
/// the upstream path the provider expects (e.g.
/// `/v1/gateway/openai/v1/chat/completions` → `/v1/chat/completions`).
/// Returns `None` if the path doesn't start with `/v1/gateway/<something>/`.
fn strip_gateway_prefix(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/v1/gateway/")?;
    let slash_idx = rest.find('/')?;
    Some(rest[slash_idx..].to_owned())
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

/// Rewrite the `model` field in a parsed JSON body to `resolved` and
/// re-serialize. Returns the new bytes and the (now-mutated) `Value` so
/// `send_once` can reuse it for OTel request parsing without reparsing.
fn rewrite_body_model(
    mut parsed: serde_json::Value,
    resolved: &str,
) -> Result<(Bytes, serde_json::Value), NanogatewayError> {
    if let Some(slot) = parsed.get_mut("model") {
        *slot = serde_json::Value::String(resolved.to_owned());
    } else {
        return Err(NanogatewayError::MissingModelInBody);
    }
    let bytes = serde_json::to_vec(&parsed).map_err(|_| NanogatewayError::ResponseBuildFailed)?;
    Ok((Bytes::from(bytes), parsed))
}

/// Derive the AWS region for a gateway-surface dispatch. Two sources, in
/// precedence order:
///   1. The inbound SigV4 `Authorization` header's credential scope.
///   2. The provider's configured `default_region` (fallback).
///
/// Gateway URLs don't carry region — proxy paths can match a
/// `region_capture_group` regex but gateway schemas are URL-shape-stable —
/// so unlike `proxy_handler` there's no third (URL-capture) source. Returns
/// 400 if neither source yields a region.
fn resolve_gateway_aws_region(
    headers: &HeaderMap,
    default_region: Option<&str>,
) -> Result<String, NanogatewayError> {
    let header_region = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| region_from_sigv4_auth_header(v).ok());
    header_region
        .or_else(|| default_region.map(str::to_owned))
        .ok_or(NanogatewayError::AwsRegionMissing)
}

/// Splice `resolved` into `path` at the byte `range` of the URL-captured
/// model token, returning the new path. Used to substitute the captured
/// model token (e.g. `openai::gpt-5`) with the resolved provider model
/// (e.g. `gpt-5`) for URL-based gateway schemas.
///
/// `range` must be the exact byte range the route regex captured from
/// the inbound path (i.e. `Match::range()` of capture group 1). Searching
/// for the captured string with `path.find(token)` looks correct but
/// silently mutates the *first* textual occurrence — which would be the
/// wrong segment whenever the same text appears earlier in the URL
/// (e.g. a Vertex project/location whose name happens to match the model).
/// Returns `None` if the range is out of bounds or doesn't fall on a UTF-8
/// boundary (neither can happen with a real `regex::Match`, but the guard
/// keeps misuse from panicking).
fn rewrite_url_model_in_path(
    path: &str,
    range: std::ops::Range<usize>,
    resolved: &str,
) -> Option<String> {
    if range.start > range.end || range.end > path.len() {
        return None;
    }
    if !path.is_char_boundary(range.start) || !path.is_char_boundary(range.end) {
        return None;
    }
    let mut out = path.to_owned();
    out.replace_range(range, resolved);
    Some(out)
}

/// Axum handler for `/v1/gateway/<schema>/...`.
///
/// v1 dispatch scope:
/// - `provider::model` against a body-based, non-AWS provider: end-to-end
///   through [`send_once`].
/// - URL-based schemas (Google, Vertex, Bedrock) or AWS-credentialed
///   providers: 501 (deferred).
/// - Routing entries: 501 (PR3).
pub async fn gateway_handler(
    State(state): State<Arc<AppState>>,
    request_api_key: Option<Extension<RequestApiKeyExtension>>,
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

    match parsed_ref {
        ModelRef::Direct { provider, model } => {
            // Hoist the fields we need out of `gateway_match` so we can move
            // `parts` and `body` into `dispatch_direct` without the borrow
            // checker tripping on `gateway_match`'s lifetime against `parts.uri`.
            let kind = gateway_match.kind;
            let url_model_range = gateway_match.url_model.as_ref().map(|c| c.range.clone());
            dispatch_direct(
                state,
                request_api_key,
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
            let Some(entry) = state.config.routing.get(name) else {
                return Err(NanogatewayError::UnknownRoutingEntry(name.to_owned()));
            };
            if entry.special_route != gateway_match.kind {
                return Err(NanogatewayError::RoutingEntrySchemaMismatch);
            }
            Err(NanogatewayError::NotImplemented(
                "routing-entry dispatch via `/v1/gateway/...` is not yet implemented (PR3)",
            ))
        }
    }
}

/// `ModelRef::Direct` path: validate provider+model, run the same pre-send
/// gates `proxy_handler` does (workspace/model allowlist, rate-limit), then
/// hand off to [`send_once`].
#[expect(
    clippy::too_many_arguments,
    reason = "Threads inbound context + parsed gateway state into a single dispatch step; splitting would just pass tuples."
)]
async fn dispatch_direct(
    state: Arc<AppState>,
    request_api_key: Option<Extension<RequestApiKeyExtension>>,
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
    // Workspace allowlist.
    let workspace = request_api_key
        .as_ref()
        .map(|Extension(ext)| ext.key_info.workspace.as_str())
        .unwrap_or(UNAUTHENTICATED_WORKSPACE);
    if !is_allowed(
        workspace,
        provider.workspace_allowlist.as_deref(),
        provider.workspace_denylist.as_deref(),
    ) {
        return Err(NanogatewayError::WorkspaceNotAllowed {
            workspace: workspace.to_owned(),
        });
    }

    // Model allowlist (against the *resolved* model, not the gateway token).
    if !is_allowed(
        &model,
        provider.model_allowlist.as_deref(),
        provider.model_denylist.as_deref(),
    ) {
        return Err(NanogatewayError::ModelNotAllowed { model });
    }

    // Two rewrite paths:
    //   - Body-based (OpenAI, Anthropic): rewrite the JSON body's `model`
    //     field; the upstream URL path is the gateway path with the
    //     `/v1/gateway/<schema>/` prefix stripped.
    //   - URL-based (Google, Vertex): rewrite the model token in the URL
    //     path; the body forwards verbatim (the schemas don't carry
    //     `model` in the body).
    let url_based = url_model_range.is_some();
    let (rewritten_body, rewritten_parsed) = if url_based {
        (body, parsed_body)
    } else {
        rewrite_body_model(parsed_body, &model)?
    };

    // Resolve credential / region / hostname. For AWS-credentialed providers
    // the region must come from the inbound SigV4 `Authorization` header
    // (the gateway URL doesn't carry region the way provider-proxy paths can),
    // and the upstream hostname is built from the credential's
    // `service_subdomain` + region + parent hostname.
    // NOTE: in the future we will substantially generalize AWS credential handling
    // and this should get refactored
    let credential = state
        .resolved_credentials
        .get(provider_name.as_str())
        .map(|creds| creds.for_request(Some(matched_special_route_index)));
    let (aws_region, hostname) = match credential {
        Some(ProviderCredential::Aws(aws_cred)) => {
            let region =
                resolve_gateway_aws_region(&parts.headers, provider.default_region.as_deref())?;
            if !is_allowed(
                &region,
                provider.region_allowlist.as_deref(),
                provider.region_denylist.as_deref(),
            ) {
                return Err(NanogatewayError::RegionNotAllowed { region });
            }
            let hostname = format!(
                "{}.{}.{}",
                aws_cred.service_subdomain(),
                region,
                provider.hostname,
            );
            (Some(region), hostname)
        }
        _ => (None, provider.hostname.clone()),
    };

    // Auth identity for the rate-limit key (the pre-check itself runs
    // inside `send_once`, after the route gate).
    let rl_auth = request_api_key
        .as_ref()
        .map(|ext| nanogateway_rate_limiting::Authenticated {
            workspace: ext.key_info.workspace.as_str(),
            api_key_public_id: ext.key_info.public_id.as_str(),
        });
    // Derive the upstream path from the *matched* `special_route`'s
    // configured `route`, not from blindly stripping `/v1/gateway/<schema>/`.
    // Stripping ignores provider-specific path overrides — e.g. the built-in
    // `google_ai_studio` `openai_v1_chat_completions` route lives at
    // `/v1beta/openai/chat/completions`, so a request like
    // `POST /v1/gateway/openai/v1/chat/completions` with
    // `model = "google_ai_studio::..."` must reach the configured literal,
    // not the canonical schema path.
    //
    // - Literal routes (body-based schemas, plus any provider override):
    //   use the literal directly.
    // - Regex routes (URL-based schemas only — `validate_special_routes`
    //   rejects regex routes on body-based schemas, so `url_model_range`
    //   is always `Some` here in practice): the regex doesn't yield a
    //   literal path, so fall back to strip-and-substitute against the
    //   gateway URL. This assumes the provider's URL pattern shares the
    //   canonical shape of the gateway route (true for all built-in
    //   URL-based routes).
    let upstream_path = match provider.special_routes[matched_special_route_index].route() {
        LiteralOrRegex::Literal(path) => path.clone(),
        LiteralOrRegex::Regex(_) => {
            // Splice the resolved model into the captured byte range of the
            // *original* path first, then strip the gateway prefix. The
            // range came from the gateway-route regex, so it indexes into
            // `parts.uri.path()`.
            let original = parts.uri.path();
            let rewritten_original = match url_model_range.clone() {
                Some(range) => match rewrite_url_model_in_path(original, range, &model) {
                    Some(p) => p,
                    None => {
                        return Err(NanogatewayError::ResponseBuildFailed);
                    }
                },
                None => original.to_owned(),
            };
            match strip_gateway_prefix(&rewritten_original) {
                Some(p) => p,
                None => {
                    return Err(NanogatewayError::ResponseBuildFailed);
                }
            }
        }
    };
    let downstream_path = match parts.uri.query() {
        Some(qs) => format!("{upstream_path}?{qs}"),
        None => upstream_path.clone(),
    };

    let attempt = ResolvedAttempt {
        provider_name: provider_name.as_str(),
        matched_special_route_index: Some(matched_special_route_index),
        aws_region,
        hostname,
        downstream_path,
        path_for_route_check: upstream_path,
        model: Some(model),
        auth: rl_auth,
        body: rewritten_body,
        parsed_body: Some(rewritten_parsed),
    };
    send_once(&state, provider, credential, attempt, parts).await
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
    fn strip_gateway_prefix_body_based() {
        assert_eq!(
            strip_gateway_prefix("/v1/gateway/openai/v1/chat/completions").as_deref(),
            Some("/v1/chat/completions"),
        );
        assert_eq!(
            strip_gateway_prefix("/v1/gateway/anthropic/v1/messages").as_deref(),
            Some("/v1/messages"),
        );
    }

    #[test]
    fn strip_gateway_prefix_url_based() {
        assert_eq!(
            strip_gateway_prefix("/v1/gateway/google/v1beta/models/X:generateContent").as_deref(),
            Some("/v1beta/models/X:generateContent"),
        );
        assert_eq!(
            strip_gateway_prefix(
                "/v1/gateway/gcp_vertex/v1/projects/p/locations/l/publishers/g/models/X:generateContent"
            )
            .as_deref(),
            Some("/v1/projects/p/locations/l/publishers/g/models/X:generateContent"),
        );
    }

    #[test]
    fn strip_gateway_prefix_rejects_non_gateway() {
        assert!(strip_gateway_prefix("/v1/proxy/openai/v1/chat/completions").is_none());
        assert!(strip_gateway_prefix("/").is_none());
        assert!(strip_gateway_prefix("/v1/gateway/openai").is_none()); // no trailing path
    }

    #[test]
    fn rewrite_body_model_replaces_existing_field() {
        let parsed: serde_json::Value =
            serde_json::from_str(r#"{"model": "openai::gpt-5", "messages": []}"#).unwrap();
        let (bytes, new_parsed) = rewrite_body_model(parsed, "gpt-5-mini").expect("rewrites");
        assert_eq!(new_parsed["model"].as_str(), Some("gpt-5-mini"));
        let roundtrip: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(roundtrip["model"].as_str(), Some("gpt-5-mini"));
        // Untouched fields survive.
        assert_eq!(roundtrip["messages"], serde_json::json!([]));
    }

    #[test]
    fn rewrite_body_model_rejects_missing_field() {
        let parsed: serde_json::Value = serde_json::from_str(r#"{"messages": []}"#).unwrap();
        let err = rewrite_body_model(parsed, "gpt-5-mini").unwrap_err();
        assert!(matches!(err, NanogatewayError::MissingModelInBody));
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

    #[test]
    fn rewrite_url_model_replaces_provider_model_token() {
        // Inbound path with the captured token at a known byte range →
        // splice in the resolved model.
        let path = "/v1beta/models/openai::gpt-5:generateContent";
        let start = path
            .find("openai::gpt-5")
            .expect("token present in fixture");
        let range = start..start + "openai::gpt-5".len();
        let out = rewrite_url_model_in_path(path, range, "gpt-5-mini").expect("rewrites");
        assert_eq!(out, "/v1beta/models/gpt-5-mini:generateContent");
    }

    #[test]
    fn rewrite_url_model_preserves_path_around_token() {
        let path = "/v1/projects/p/locations/l/publishers/google/models/X:generateContent";
        let start = path.rfind('X').expect("token present in fixture");
        let range = start..start + 1;
        let out = rewrite_url_model_in_path(path, range, "gemini-2.0-flash").expect("rewrites");
        assert_eq!(
            out,
            "/v1/projects/p/locations/l/publishers/google/models/gemini-2.0-flash:generateContent",
        );
    }

    #[test]
    fn rewrite_url_model_returns_none_when_range_out_of_bounds() {
        let path = "/v1beta/models/foo:generateContent";
        assert!(rewrite_url_model_in_path(path, 0..path.len() + 1, "baz").is_none());
        // `start > end` — constructed via the struct literal so clippy's
        // `reversed_empty_ranges` lint doesn't flag the test intent.
        let reversed = std::ops::Range { start: 5, end: 3 };
        assert!(rewrite_url_model_in_path(path, reversed, "baz").is_none());
    }

    /// Regression test for the prior `path.find(token)`-based splice: when
    /// the captured model text *also* appears earlier in the URL (e.g. a
    /// Vertex `projects/<name>` segment whose name collides with the
    /// resolved model token), `find` would mutate the *first* occurrence
    /// and ship a malformed URL upstream. The range-based splice must
    /// only touch the captured segment.
    #[test]
    fn rewrite_url_model_uses_exact_capture_range_when_token_text_appears_earlier() {
        // The captured model token (`gcp_vertex::gemini-2.0-flash`) also
        // appears as the project name. The regex's capture range points
        // at the *second* occurrence (after `/models/`).
        let path = "/v1/gateway/gcp_vertex/v1/projects/gcp_vertex::gemini-2.0-flash/locations/l/publishers/google/models/gcp_vertex::gemini-2.0-flash:generateContent";
        let m = match_gateway_path(path).expect("matches");
        let capture = m
            .url_model
            .as_ref()
            .expect("URL-based route captures a model");
        assert_eq!(
            capture.value, "gcp_vertex::gemini-2.0-flash",
            "regex captures the model segment",
        );

        let out = rewrite_url_model_in_path(path, capture.range.clone(), "gemini-2.0-flash")
            .expect("rewrites");
        // Only the `/models/...` segment was rewritten — the project name
        // stayed put. A `find`-based splice would mutate the project
        // segment instead and ship an invalid URL.
        assert_eq!(
            out,
            "/v1/gateway/gcp_vertex/v1/projects/gcp_vertex::gemini-2.0-flash/locations/l/publishers/google/models/gemini-2.0-flash:generateContent",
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

    #[test]
    fn resolve_gateway_aws_region_extracts_from_sigv4_header() {
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::AUTHORIZATION,
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20240101/us-east-1/bedrock/aws4_request, \
             SignedHeaders=host;x-amz-date, Signature=deadbeef"
                .parse()
                .unwrap(),
        );
        let region = resolve_gateway_aws_region(&headers, None).expect("parses");
        assert_eq!(region, "us-east-1");
    }

    /// SigV4 header beats `default_region` when both are present — clients
    /// that bother to sign deserve to land in the region they signed for.
    #[test]
    fn resolve_gateway_aws_region_header_wins_over_default() {
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::AUTHORIZATION,
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20240101/us-east-1/bedrock/aws4_request, \
             SignedHeaders=host;x-amz-date, Signature=deadbeef"
                .parse()
                .unwrap(),
        );
        let region = resolve_gateway_aws_region(&headers, Some("us-west-2")).expect("parses");
        assert_eq!(region, "us-east-1");
    }

    /// `default_region` fills in when no SigV4 header is present — operators
    /// who want the gateway to talk to Bedrock without forcing clients to
    /// sign should be able to configure it.
    #[test]
    fn resolve_gateway_aws_region_falls_back_to_default_region() {
        let headers = HeaderMap::new();
        let region = resolve_gateway_aws_region(&headers, Some("us-west-2")).expect("parses");
        assert_eq!(region, "us-west-2");
    }

    /// `default_region` also fills in when the header is present but not
    /// SigV4 — a `Bearer` token (or anything else) on an AWS-credentialed
    /// provider falls through to the default instead of 400ing.
    #[test]
    fn resolve_gateway_aws_region_falls_back_when_header_is_non_sigv4() {
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::AUTHORIZATION,
            "Bearer sk-foo".parse().unwrap(),
        );
        let region = resolve_gateway_aws_region(&headers, Some("us-west-2")).expect("parses");
        assert_eq!(region, "us-west-2");
    }

    #[test]
    fn resolve_gateway_aws_region_rejects_missing_authorization() {
        let headers = HeaderMap::new();
        let err = resolve_gateway_aws_region(&headers, None).unwrap_err();
        assert!(matches!(err, NanogatewayError::AwsRegionMissing));
    }

    #[test]
    fn resolve_gateway_aws_region_rejects_non_sigv4_authorization() {
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::AUTHORIZATION,
            "Bearer sk-foo".parse().unwrap(),
        );
        let err = resolve_gateway_aws_region(&headers, None).unwrap_err();
        assert!(matches!(err, NanogatewayError::AwsRegionMissing));
    }

    proptest::proptest! {
        /// `match_gateway_path` → `rewrite_url_model_in_path` round-trip
        /// against a Vertex-shape URL: for any segments the generator
        /// produces (drawn from a tiny alphabet so cross-segment
        /// collisions happen often), the splice mutates only the captured
        /// model segment. Bytes before/after the capture stay
        /// byte-identical to the input, and the rewritten URL re-parses
        /// to the same kind with the replacement as its captured model.
        ///
        /// Vertex picked because its 4-segment template (`project`,
        /// `location`, `publisher`, `model`) is the surface most prone to
        /// the `find(token)` bug — any of the leading segments can
        /// collide textually with the model token. Google AI Studio and
        /// Bedrock have at most one leading segment each, so they're
        /// strict subsets of this coverage.
        #[test]
        fn rewrite_url_model_only_touches_capture_for_vertex(
            // Tiny alphabet maximizes textual collisions across segments.
            // `[a-c0-9]` excludes `/` (would break path matching) and `:`
            // (would race the anchored `:generateContent` suffix).
            project in "[a-c0-9]{1,8}",
            location in "[a-c0-9]{1,8}",
            publisher in "[a-c0-9]{1,8}",
            model in "[a-c0-9]{1,8}",
            replacement in "[a-c0-9]{1,8}",
        ) {
            let path = format!(
                "/v1/gateway/gcp_vertex/v1/projects/{project}/locations/{location}/publishers/{publisher}/models/{model}:generateContent",
            );
            let m = match_gateway_path(&path)
                .expect("generated path always matches the Vertex gateway route");
            proptest::prop_assert_eq!(m.kind, SpecialRouteKind::GcpVertexV1ModelsGenerateContent);
            let capture = m
                .url_model
                .as_ref()
                .expect("URL-based route always carries a capture");
            // The capture lands on the model segment specifically — not
            // an earlier collision with project/location/publisher.
            proptest::prop_assert_eq!(capture.value, &model);
            proptest::prop_assert_eq!(&path[capture.range.clone()], &model);

            let out = rewrite_url_model_in_path(&path, capture.range.clone(), &replacement)
                .expect("range from `match_gateway_path` is always in bounds + on char boundary");

            // Prefix bytes are byte-identical to the input.
            proptest::prop_assert_eq!(&out[..capture.range.start], &path[..capture.range.start]);
            // The replacement sits at the capture's start.
            let suffix_start = capture.range.start + replacement.len();
            proptest::prop_assert_eq!(&out[capture.range.start..suffix_start], &replacement);
            // Suffix bytes are byte-identical to the input's post-capture tail.
            proptest::prop_assert_eq!(&out[suffix_start..], &path[capture.range.end..]);
            // Length math.
            proptest::prop_assert_eq!(
                out.len(),
                path.len() - (capture.range.end - capture.range.start) + replacement.len(),
            );
            // The rewritten URL still parses to the same kind, and its
            // capture is the replacement (i.e. we didn't accidentally
            // shift the segment boundaries).
            let m2 = match_gateway_path(&out)
                .expect("rewritten path still matches the Vertex gateway route");
            proptest::prop_assert_eq!(m2.kind, m.kind);
            proptest::prop_assert_eq!(
                m2.url_model.as_ref().map(|c| c.value),
                Some(replacement.as_str()),
            );
        }
    }
}
