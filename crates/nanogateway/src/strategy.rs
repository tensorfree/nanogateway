//! Strategy executor for `[routing]` entries.
//!
//! v1 scope (PR3): a routing entry whose top-level `strategy` is
//! `Strategy::Request` is resolved to a single upstream attempt via
//! [`crate::upstream::send_once`]. `Strategy::Fallback` returns 501 — PR4
//! wires the recursive walker + retries.
//!
//! Shared dispatch core. The gateway surface's `ModelRef::Direct` path and
//! the strategy executor both terminate in [`dispatch_resolved`], which
//! takes a fully-resolved `(provider, model, special_route)` triple plus
//! the inbound request and runs the same pre-send pipeline as
//! `proxy_handler` (workspace + model allowlist, body/URL rewrite, AWS
//! region resolution) before handing off to [`send_once`]. The
//! route-policy gate and the rate-limit pre-check both live *inside*
//! `send_once`, so every leg of a future fallback chain shares the same
//! checks in the same order.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::Extension;
use bytes::Bytes;
use http::HeaderMap;
use http::request::Parts;
use nanogateway_aws::region_from_sigv4_auth_header;
use nanogateway_config::{LiteralOrRegex, SpecialRouteKind, Strategy, is_allowed};
use tensorzero_auth::middleware::RequestApiKeyExtension;

use crate::error::NanogatewayError;
use crate::proxy::{AppState, ProviderCredential, UNAUTHENTICATED_WORKSPACE};
use crate::upstream::{ResolvedAttempt, send_once};

/// Inbound request context handed to the strategy executor. Bundles the
/// parts/body the executor needs to forward upstream plus the gateway-side
/// decisions already made by `gateway_handler` (matched schema kind, the
/// captured URL model-token byte range for URL-based schemas).
pub struct InboundContext {
    pub parts: Parts,
    pub body: Bytes,
    /// Pre-parsed body. The gateway parses the inbound body upfront and
    /// rejects non-JSON requests, so every dispatch path arrives with a
    /// `Value` (URL-based schemas still need it for OTel and downstream
    /// inspection even though they don't read `model` from the body).
    pub parsed_body: serde_json::Value,
    /// Schema kind matched by the gateway route table.
    pub kind: SpecialRouteKind,
    /// For URL-based schemas, the byte range the gateway-route regex
    /// captured for the model token within `parts.uri.path()`. `None` for
    /// body-based schemas. Used by [`rewrite_url_model_in_path`] to splice
    /// the resolved model into the exact captured segment (a `find`-based
    /// splice would silently mutate the wrong segment when the captured
    /// text also appears earlier in the URL).
    pub url_model_range: Option<std::ops::Range<usize>>,
    pub request_api_key: Option<Extension<RequestApiKeyExtension>>,
}

/// Execute a `[routing]` entry against an inbound gateway request. Looks up
/// the entry from `state.config.routing[entry_name]` and dispatches based on
/// its strategy shape. PR1 validates everything we look up here; runtime
/// `None`s indicate config drift.
///
/// Takes `state` by value but only as the terminal owner — the entry
/// borrows + leaf `&str`s stay live across the dispatch's `.await` because
/// the function holds `state` throughout.
pub async fn execute_routing_entry(
    state: Arc<AppState>,
    entry_name: &str,
    inbound: InboundContext,
) -> Result<axum::response::Response, NanogatewayError> {
    let Some(entry) = state.config.routing.get(entry_name) else {
        return Err(NanogatewayError::ResponseBuildFailed);
    };
    let entry_kind = entry.special_route;
    match &entry.strategy {
        Strategy::Request(req) => {
            let Some(provider) = state.config.providers.get(req.provider.as_str()) else {
                return Err(NanogatewayError::ResponseBuildFailed);
            };
            let wanted_name = req
                .special_route
                .as_deref()
                .unwrap_or_else(|| entry_kind.as_str());
            let Some(matched_special_route_index) = provider
                .special_routes
                .iter()
                .position(|sr| sr.effective_name() == wanted_name)
            else {
                return Err(NanogatewayError::ResponseBuildFailed);
            };
            if provider.special_routes[matched_special_route_index].kind() != entry_kind {
                return Err(NanogatewayError::RoutingEntrySchemaMismatch);
            }
            let dispatch = dispatch_resolved(
                &state,
                req.provider.as_str(),
                req.model.as_str(),
                matched_special_route_index,
                inbound,
            );
            // Per-entry total-deadline budget. Config validation already bounds
            // `entry.timeout_ms` by `gateway.global_outbound_http_timeout_ms`,
            // so this is a stricter ceiling than reqwest's client-level timeout
            // — not a duplicate of it. The dropped future cancels the in-flight
            // upstream request via reqwest's normal future-drop semantics; the
            // rate-limit `Ticket` on `send_once`'s stack drops without a
            // post-flight debit, same as any other inner abort.
            match entry.timeout_ms {
                Some(ms) => match tokio::time::timeout(Duration::from_millis(ms), dispatch).await {
                    Ok(res) => res,
                    Err(_) => Err(NanogatewayError::RoutingEntryTimeout {
                        entry: entry_name.to_owned(),
                        timeout_ms: ms,
                    }),
                },
                None => dispatch.await,
            }
        }
        Strategy::Fallback(_) => Err(NanogatewayError::NotImplemented(
            "`fallback` strategies are not yet implemented (PR4)",
        )),
    }
}

/// Shared post-resolution dispatch: runs the pre-send pipeline (allowlists,
/// body/URL rewrite, AWS region resolution), builds a [`ResolvedAttempt`],
/// and hands off to [`send_once`]. The route-policy gate and the
/// rate-limit pre-check both live inside `send_once`.
///
/// Callers must have already picked the provider + model + matched special
/// route index. The `kind` in `inbound` must agree with the matched route's
/// kind.
///
/// Takes `state` by reference so the caller's borrows into `state` stay
/// valid across the dispatch.
pub async fn dispatch_resolved(
    state: &Arc<AppState>,
    provider_name: &str,
    model: &str,
    matched_special_route_index: usize,
    inbound: InboundContext,
) -> Result<axum::response::Response, NanogatewayError> {
    let InboundContext {
        parts,
        body,
        parsed_body,
        kind: _,
        url_model_range,
        request_api_key,
    } = inbound;

    let Some(provider) = state.config.providers.get(provider_name) else {
        return Err(NanogatewayError::ResponseBuildFailed);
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

    // Model allowlist against the *resolved* model.
    if !is_allowed(
        model,
        provider.model_allowlist.as_deref(),
        provider.model_denylist.as_deref(),
    ) {
        return Err(NanogatewayError::ModelNotAllowed {
            model: model.to_owned(),
        });
    }

    // Body vs URL rewrite. The gateway parses the inbound body upfront so
    // `parsed_body` is always present. URL-based schemas forward the body
    // verbatim; body-based schemas rewrite the JSON `model` field.
    let url_based = url_model_range.is_some();
    let (rewritten_body, rewritten_parsed) = if url_based {
        (body, parsed_body)
    } else {
        rewrite_body_model(parsed_body, model)?
    };

    // Credential / region / hostname.
    // NOTE: in the future we will substantially generalize AWS credential handling
    // and this should get refactored
    let credential = state
        .resolved_credentials
        .get(provider_name)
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
    // - Regex routes (URL-based schemas): the regex doesn't yield a literal
    //   path, so fall back to strip-and-substitute against the gateway URL.
    //   This assumes the provider's URL pattern shares the canonical shape
    //   of the gateway route (true for all built-in URL-based routes).
    let upstream_path = match provider.special_routes[matched_special_route_index].route() {
        LiteralOrRegex::Literal(path) => path.clone(),
        LiteralOrRegex::Regex(_) => {
            // Splice the resolved model into the captured byte range of the
            // *original* path first, then strip the gateway prefix. The
            // range came from the gateway-route regex, so it indexes into
            // `parts.uri.path()`.
            let original = parts.uri.path();
            let rewritten_original = match url_model_range.clone() {
                Some(range) => match rewrite_url_model_in_path(original, range, model) {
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
        provider_name,
        matched_special_route_index: Some(matched_special_route_index),
        aws_region,
        hostname,
        downstream_path,
        path_for_route_check: upstream_path,
        model: Some(model.to_owned()),
        auth: rl_auth,
        body: rewritten_body,
        parsed_body: Some(rewritten_parsed),
    };
    send_once(state, provider, credential, attempt, parts).await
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
    let mut out = String::with_capacity(path.len() - (range.end - range.start) + resolved.len());
    out.push_str(&path[..range.start]);
    out.push_str(resolved);
    out.push_str(&path[range.end..]);
    Some(out)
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
