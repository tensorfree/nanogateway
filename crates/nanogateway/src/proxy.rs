use axum::body::Body;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use bytes::Bytes;
use http::request::Parts;
use metrics::counter;
use nanogateway_aws::{ResolvedAwsCredential, region_from_sigv4_auth_header};
use nanogateway_config::{
    Config, Credential, CredentialError, CredentialKind, EnvSource, GatewayConfig, ProviderConfig,
    ResolvedCredentialKind, StdEnvSource, UserIdentifier, is_allowed,
};
use nanogateway_gcp::ResolvedGcpCredential;
use nanogateway_rate_limiting::{RateLimitManager, backend::valkey::ValkeyBackend};

use crate::rate_limiting;
use crate::upstream::{ResolvedAttempt, send_once};
use tensorzero_auth::middleware::RequestApiKeyExtension;
use tensorzero_http::{HttpClientError, TensorzeroHttpClient};

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

/// Workspace name attributed to requests that arrive without authentication
/// (i.e. when `auth.required = false`). Chosen to be distinct from any real
/// workspace operators are likely to provision, so allowlist/denylist rules
/// can target anonymous traffic explicitly.
pub const UNAUTHENTICATED_WORKSPACE: &str = "tensorzero::unauthenticated";

pub struct AppState {
    pub config: Config,
    pub resolved_credentials: HashMap<UserIdentifier, ResolvedProviderCredentials>,
    pub http_client: TensorzeroHttpClient,
    /// Rate-limit manager wired up at startup when `[rate_limiting] enabled = true`.
    /// `None` when rate limiting is disabled (the common dev/test path).
    pub rate_limit: Option<Arc<RateLimitManager<ValkeyBackend>>>,
}

/// A credential that has been resolved at startup: either a simple header-based
/// credential, an AWS SigV4 credential, or a GCP ADC-backed credential.
///
/// `Credential::fallback` chains are collapsed at startup — the chain is
/// walked once, and the first level that resolves successfully becomes this
/// flat `ProviderCredential`. There is no runtime retry across the chain.
pub enum ProviderCredential {
    Simple(ResolvedCredentialKind),
    Aws(ResolvedAwsCredential),
    Gcp(ResolvedGcpCredential),
}

pub struct ResolvedProviderCredentials {
    default: ProviderCredential,
    special_routes: Vec<Option<ProviderCredential>>,
}

impl ResolvedProviderCredentials {
    pub(crate) fn for_request(
        &self,
        matched_special_route_index: Option<usize>,
    ) -> &ProviderCredential {
        matched_special_route_index
            .and_then(|idx| self.special_routes.get(idx))
            .and_then(|credential| credential.as_ref())
            .unwrap_or(&self.default)
    }
}

/// Resolve a `Credential` chain at startup.
///
/// Validates the entire chain first (every level must be syntactically valid),
/// then walks the chain trying each level in order. Per-level resolution
/// dispatches on the `CredentialKind` to either the AWS, GCP, or simple
/// resolver. The first level that resolves successfully is returned; the rest
/// of the chain is discarded. If *every* level fails, all collected errors
/// bubble up.
async fn resolve_credential(
    credential: &Credential,
    env: &(impl EnvSource + Sync),
) -> Result<ProviderCredential, Vec<CredentialError>> {
    credential.validate().map_err(|e| vec![e])?;

    let mut errors: Vec<CredentialError> = Vec::new();
    let mut current: Option<&Credential> = Some(credential);
    let mut tried_fallback = false;

    while let Some(level) = current {
        match resolve_kind(&level.kind, env).await {
            Ok(resolved) => {
                if tried_fallback {
                    tracing::info!(
                        "primary credential failed to resolve; using fallback ({} prior error(s))",
                        errors.len(),
                    );
                }
                return Ok(resolved);
            }
            Err(errs) => {
                for err in &errs {
                    tracing::info!("skipping unresolvable credential: {err}");
                }
                errors.extend(errs);
            }
        }
        current = level.fallback.as_deref();
        tried_fallback = true;
    }

    Err(errors)
}

async fn resolve_kind(
    kind: &CredentialKind,
    env: &(impl EnvSource + Sync),
) -> Result<ProviderCredential, Vec<CredentialError>> {
    match kind {
        CredentialKind::None(n) => Ok(ProviderCredential::Simple(n.resolve())),
        CredentialKind::Bearer(b) => b
            .resolve(env)
            .map(ProviderCredential::Simple)
            .map_err(|e| vec![e]),
        CredentialKind::Header(h) => h
            .resolve(env)
            .map(ProviderCredential::Simple)
            .map_err(|e| vec![e]),
        CredentialKind::Aws(aws) => nanogateway_aws::resolve(aws, env)
            .await
            .map(ProviderCredential::Aws),
        CredentialKind::Gcp(gcp) => nanogateway_gcp::resolve(gcp, env)
            .await
            .map(ProviderCredential::Gcp),
    }
}

async fn resolve_provider_credentials(
    provider: &ProviderConfig,
    env: &(impl EnvSource + Sync),
) -> Result<ResolvedProviderCredentials, Vec<CredentialError>> {
    let mut errors = Vec::new();
    let mut default = None;

    match resolve_credential(&provider.credential, env).await {
        Ok(resolved) => default = Some(resolved),
        Err(errs) => errors.extend(errs),
    }

    let mut special_routes = Vec::with_capacity(provider.special_routes.len());
    for special_route in &provider.special_routes {
        match special_route.credential() {
            Some(credential) => match resolve_credential(credential, env).await {
                Ok(resolved) => special_routes.push(Some(resolved)),
                Err(errs) => {
                    errors.extend(errs);
                    special_routes.push(None);
                }
            },
            None => special_routes.push(None),
        }
    }

    if errors.is_empty()
        && let Some(default) = default
    {
        return Ok(ResolvedProviderCredentials {
            default,
            special_routes,
        });
    }

    Err(errors)
}

impl AppState {
    /// Creates a new app state, resolving all provider credentials eagerly.
    pub async fn new(
        mut config: Config,
        user_specified_providers: &HashSet<String>,
        rate_limit: Option<Arc<RateLimitManager<ValkeyBackend>>>,
    ) -> Result<Self, Vec<CredentialError>> {
        let mut errors = Vec::new();
        let mut resolved_credentials = HashMap::new();
        let mut providers_to_remove = Vec::new();
        let env = StdEnvSource;

        for (name, provider) in &config.providers {
            match resolve_provider_credentials(provider, &env).await {
                Ok(resolved) => {
                    resolved_credentials.insert(name.clone(), resolved);
                }
                Err(provider_errors) => {
                    if user_specified_providers.contains(name.as_str()) {
                        errors.extend(provider_errors);
                    } else {
                        for error in provider_errors {
                            tracing::info!("skipping builtin provider `{name}`: {}", error);
                        }
                        providers_to_remove.push(name.clone());
                    }
                }
            }
        }

        if !errors.is_empty() {
            return Err(errors);
        }

        for name in &providers_to_remove {
            config.providers.remove(name);
        }

        let http_client = build_http_client(&config.gateway)
            .map_err(|e| vec![CredentialError::Other(e.to_string())])?;

        Ok(Self {
            config,
            resolved_credentials,
            http_client,
            rate_limit,
        })
    }
}

/// Builds the outbound HTTP client used to forward requests to upstream
/// providers. Routes through `tensorzero-http` so we get its OTel trace
/// propagation and HTTP/2 connection pooling. Under the `e2e_tests`
/// feature, `tensorzero-http` will read `NANOGATEWAY_E2E_PROXY` to route
/// outbound traffic through the caching MITM proxy used in CI.
///
/// Timeouts come from `[gateway]`: `global_outbound_http_timeout_ms` bounds
/// the total request lifetime (30 min default), and the optional
/// `global_outbound_http_read_timeout_ms` bounds the time between successful
/// reads of the response body — useful for catching mid-stream SSE stalls
/// that wouldn't trip the total deadline.
pub fn build_http_client(gateway: &GatewayConfig) -> Result<TensorzeroHttpClient, HttpClientError> {
    let total_timeout =
        chrono::Duration::milliseconds(gateway.resolved_global_outbound_http_timeout_ms() as i64);
    let read_timeout = gateway
        .global_outbound_http_read_timeout_ms
        .map(|ms| chrono::Duration::milliseconds(ms as i64));
    TensorzeroHttpClient::new_with_proxy_env_var(
        total_timeout,
        read_timeout,
        "NANOGATEWAY_E2E_PROXY",
    )
}

/// Split a proxy path of the form `/v1/proxy/{provider}/{...}` into
/// `(provider, "/{...}")`. The `/v1/proxy/` prefix is the public namespace
/// for the gateway's proxying surface; everything outside it is either
/// the admin listener's territory or a 404.
fn parse_provider_from_path(path: &str) -> Option<(&str, &str)> {
    let trimmed = path.strip_prefix("/v1/proxy/")?;
    let (provider, rest) = match trimmed.find('/') {
        Some(idx) => (&trimmed[..idx], &trimmed[idx..]),
        None => (trimmed, "/"),
    };
    if provider.is_empty() {
        return None;
    }
    Some((provider, rest))
}

/// The single Axum handler for all requests. Proxies to the upstream provider
/// identified by the first path segment.
///
/// The `request_api_key` extractor is `Option`-wrapped because the auth
/// middleware only inserts `RequestApiKeyExtension` when `auth.required =
/// true`. When auth is disabled the extension is absent and the request is
/// treated as belonging to [`UNAUTHENTICATED_WORKSPACE`] for the workspace
/// allowlist/denylist check.
pub async fn proxy_handler(
    State(state): State<Arc<AppState>>,
    request_api_key: Option<Extension<RequestApiKeyExtension>>,
    parts: Parts,
    body: Bytes,
) -> Result<axum::response::Response, StatusCode> {
    counter!("nanogateway_request_total").increment(1);

    let uri = &parts.uri;
    let headers = &parts.headers;

    // Parse provider from path.
    let Some((provider_name, path_without_provider)) = parse_provider_from_path(uri.path()) else {
        return Ok(error_response(
            StatusCode::BAD_REQUEST,
            "missing provider name in path\n",
        ));
    };

    // `get_key_value` instead of `get`: the key's `&str` is borrowed from
    // `state.config.providers`, which outlives the `parts` move into
    // `send_once` below. Re-binding `provider_name` to that key lets us
    // thread the name into `ResolvedAttempt` without re-allocating.
    let Some((provider_name_key, provider)) = state.config.providers.get_key_value(provider_name)
    else {
        return Ok(error_response(
            StatusCode::NOT_FOUND,
            &format!("unknown provider: {provider_name}\n"),
        ));
    };
    let provider_name = provider_name_key.as_str();

    // Check route allowlist/denylist.
    if !is_allowed(
        path_without_provider,
        provider.route_allowlist.as_deref(),
        provider.route_denylist.as_deref(),
    ) {
        return Ok(error_response(
            StatusCode::FORBIDDEN,
            &format!("route not allowed: {path_without_provider}\n"),
        ));
    }

    // Workspace allowlist/denylist. When the request carried an authenticated
    // key, check against that key's workspace. When auth is disabled and the
    // extension is absent, attribute the request to UNAUTHENTICATED_WORKSPACE
    // so operators can gate anonymous traffic with the same lists.
    let workspace = request_api_key
        .as_ref()
        .map(|Extension(ext)| ext.key_info.workspace.as_str())
        .unwrap_or(UNAUTHENTICATED_WORKSPACE);
    if !is_allowed(
        workspace,
        provider.workspace_allowlist.as_deref(),
        provider.workspace_denylist.as_deref(),
    ) {
        return Ok(error_response(
            StatusCode::FORBIDDEN,
            &format!("workspace not allowed: {workspace}\n"),
        ));
    }

    // Match special routes.
    let matched_special_route_index = provider
        .special_routes
        .iter()
        .position(|sr| sr.route().matches(path_without_provider));

    // Parse the request body once, up front, so downstream consumers
    // (model extraction, OTel request-side parsing, etc.) share a single
    // `serde_json::Value`. Empty bodies (e.g. GETs) yield `None`; a
    // non-empty body that isn't valid JSON is a hard 400 — the gateway only
    // proxies JSON LLM APIs, and we want the failure to surface here rather
    // than as a confusing downstream error.
    let parsed_body: Option<serde_json::Value> = if body.is_empty() {
        None
    } else {
        match serde_json::from_slice(&body) {
            Ok(v) => Some(v),
            Err(_) => {
                return Ok(error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid JSON body\n",
                ));
            }
        }
    };

    let needs_model_for_allowlist =
        provider.model_allowlist.is_some() || provider.model_denylist.is_some();

    let extracted_model: Option<&str> = if let Some(idx) = matched_special_route_index {
        let sr = &provider.special_routes[idx];
        if sr.must_check_model_in_url() {
            sr.check_model_in_url(path_without_provider)
        } else if let Some(parsed) = parsed_body.as_ref() {
            parsed.get("model").and_then(|v| v.as_str())
        } else {
            None
        }
    } else {
        None
    };

    // Check model allowlist/denylist using the already-extracted value.
    if needs_model_for_allowlist && let Some(idx) = matched_special_route_index {
        let special_route = &provider.special_routes[idx];

        if special_route.must_check_model_in_url() {
            match extracted_model {
                Some(model)
                    if !is_allowed(
                        model,
                        provider.model_allowlist.as_deref(),
                        provider.model_denylist.as_deref(),
                    ) =>
                {
                    return Ok(error_response(
                        StatusCode::FORBIDDEN,
                        &format!("model not allowed: {model}\n"),
                    ));
                }
                None => {
                    return Ok(error_response(
                        StatusCode::FORBIDDEN,
                        "model not allowed: unable to extract model from URL\n",
                    ));
                }
                Some(_) => {}
            }
        }

        if special_route.must_check_model_in_body() {
            let Some(model) = extracted_model else {
                return Ok(error_response(
                    StatusCode::BAD_REQUEST,
                    "missing `model` field in request body\n",
                ));
            };

            if !is_allowed(
                model,
                provider.model_allowlist.as_deref(),
                provider.model_denylist.as_deref(),
            ) {
                return Ok(error_response(
                    StatusCode::FORBIDDEN,
                    &format!("model not allowed: {model}\n"),
                ));
            }
        }
    }

    // Resolve the credential for this request (may be a special-route override).
    let credential = state
        .resolved_credentials
        .get(provider_name)
        .map(|creds| creds.for_request(matched_special_route_index));

    // For AWS credentials, derive the upstream region from up to three
    // sources, in precedence order:
    //   1. A named regex capture group in the matched `special_route`'s URL
    //      pattern (`region_capture_group`).
    //   2. The inbound SigV4 `Authorization` header's credential scope.
    //   3. The provider's configured `default_region` (fallback).
    //
    // If both (1) and (2) produce a region they must match. The default region
    // is used only when neither (1) nor (2) yields one. If none of the three
    // produce a region, AWS providers cannot proceed.
    let route_region: Option<&str> = matched_special_route_index.and_then(|idx| {
        let sr = &provider.special_routes[idx];
        sr.region_capture_group()
            .and_then(|name| sr.route().capture_named(path_without_provider, name))
    });

    let aws_region: Option<String> = match credential {
        Some(ProviderCredential::Aws(_)) => {
            let header_region: Option<String> = headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| region_from_sigv4_auth_header(v).ok());

            match (route_region, header_region) {
                (Some(r), Some(h)) if r != h => {
                    return Ok(error_response(
                        StatusCode::BAD_REQUEST,
                        &format!(
                            "AWS region mismatch: URL says '{r}', SigV4 `Authorization` header says '{h}'\n",
                        ),
                    ));
                }
                (Some(r), _) => Some(r.to_owned()),
                (None, Some(h)) => Some(h),
                (None, None) => match provider.default_region.as_deref() {
                    Some(r) => Some(r.to_owned()),
                    None => {
                        return Ok(error_response(
                            StatusCode::BAD_REQUEST,
                            "AWS providers require a SigV4 `Authorization: AWS4-HMAC-SHA256 ...` header on the inbound request, a `region_capture_group` URL match, or a `default_region` on the provider\n",
                        ));
                    }
                },
            }
        }
        _ => None,
    };

    // Region allowlist/denylist. Only applies for AWS credentials, where the
    // region was derived above from the URL capture and/or SigV4 header.
    if let Some(region) = aws_region.as_deref()
        && !is_allowed(
            region,
            provider.region_allowlist.as_deref(),
            provider.region_denylist.as_deref(),
        )
    {
        return Ok(error_response(
            StatusCode::FORBIDDEN,
            &format!("region not allowed: {region}\n"),
        ));
    }

    // ---- Rate limiting (pre-check) ----------------------------------------
    // Walk the configured tree for this (workspace, api_key, provider, model)
    // and run an atomic consume across every `requests_per_X` bucket /
    // balance check against every `tokens_per_X` bucket. On failure we
    // short-circuit with 429 / 503; on success we keep the ticket so the
    // response-parse task can debit actual token usage post-flight.
    //
    // `auth` is `None` for unauthenticated requests (only legal when
    // `auth.required = false`); the rate-limit tree walker silently skips
    // the workspace and api-key tiers in that case, so only
    // `rate_limiting.rules.global` (and its provider/model children) applies.
    let rl_auth = request_api_key
        .as_ref()
        .map(|ext| nanogateway_rate_limiting::Authenticated {
            workspace: ext.key_info.workspace.as_str(),
            api_key_public_id: ext.key_info.public_id.as_str(),
        });
    let rate_limit_ticket = match rate_limiting::pre_check(
        state.rate_limit.clone(),
        rl_auth,
        provider_name,
        extracted_model,
    )
    .await
    {
        Ok(ticket) => ticket,
        Err(e) => return Ok(rate_limiting::error_response(&e)),
    };

    // For AWS credentials, derive the full hostname from the credential's
    // service_subdomain and the per-request region resolved above. This must
    // happen per-request because special routes can override the credential
    // and the region comes from the URL/SigV4 header rather than the credential.
    let hostname = match (credential, aws_region.as_deref()) {
        (Some(ProviderCredential::Aws(aws_cred)), Some(region)) => format!(
            "{}.{}.{}",
            aws_cred.service_subdomain(),
            region,
            provider.hostname,
        ),
        _ => provider.hostname.clone(),
    };

    let downstream_path = match uri.query() {
        Some(qs) => format!("{path_without_provider}?{qs}"),
        None => path_without_provider.to_owned(),
    };

    // Hand off to the shared upstream-send core. From here on, all of the
    // outbound URL/header construction, AWS signing, OTel inner-span work,
    // upstream `.send()`, response-body tee, and post-flight rate-limit debit
    // live in `crate::upstream::send_once`. `provider` and `credential` are
    // passed through so `send_once` doesn't have to re-look them up.
    let attempt = ResolvedAttempt {
        provider_name,
        matched_special_route_index,
        aws_region,
        hostname,
        downstream_path,
        path_for_route_check: path_without_provider.to_owned(),
        body,
        parsed_body,
    };
    send_once(
        &state,
        provider,
        credential,
        attempt,
        parts,
        rate_limit_ticket,
    )
    .await
}

fn error_response(status: StatusCode, message: &str) -> axum::response::Response {
    axum::response::Response::builder()
        .status(status)
        .body(Body::from(message.to_owned()))
        .unwrap_or_else(|_| {
            // This can only fail if the status code itself is invalid,
            // which can't happen since we just used it above.
            let mut resp = axum::response::Response::new(Body::empty());
            *resp.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
            resp
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_provider_from_path() {
        let (name, rest) =
            parse_provider_from_path("/v1/proxy/openai/v1/chat/completions").expect("valid");
        assert_eq!(name, "openai");
        assert_eq!(rest, "/v1/chat/completions");
    }

    #[test]
    fn test_parse_provider_from_path_no_trailing() {
        let (name, rest) = parse_provider_from_path("/v1/proxy/openai").expect("valid");
        assert_eq!(name, "openai");
        assert_eq!(rest, "/");
    }

    #[test]
    fn test_parse_provider_from_path_empty() {
        assert!(parse_provider_from_path("/v1/proxy/").is_none());
    }

    #[test]
    fn test_parse_provider_from_path_missing_prefix() {
        // Paths outside `/v1/proxy/...` are not routed to this handler by
        // the router, but the parser still rejects them defensively.
        assert!(parse_provider_from_path("/openai/v1/chat/completions").is_none());
        assert!(parse_provider_from_path("/").is_none());
        assert!(parse_provider_from_path("").is_none());
    }

    #[test]
    fn test_parse_provider_from_path_no_slash() {
        assert!(parse_provider_from_path("v1/proxy/openai").is_none());
    }
}
