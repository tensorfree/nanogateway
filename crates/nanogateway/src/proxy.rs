use axum::body::Body;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, StatusCode};
use bytes::Bytes;
use http::header::{CONTENT_TYPE, HeaderName};
use http::request::Parts;
use metrics::counter;
use nanogateway_aws::{ResolvedAwsCredential, region_from_sigv4_auth_header, sign_request};
use nanogateway_config::{
    Config, Credential, CredentialError, CredentialKind, EnvSource, GatewayConfig, ProviderConfig,
    ResolvedCredentialKind, SpecialRoute, StdEnvSource, UserIdentifier, is_allowed,
};
use nanogateway_gcp::ResolvedGcpCredential;
use nanogateway_otel::{
    CapturedBody, Fallible, ParseSide, ResponseParser, UNKNOWN_OPERATION, finish_parse_errors,
    has_request_parser, inject_traceparent, inner_span_name, is_content_suppressed,
    operation_name_for, parse_request_for, parse_server_address, parse_server_port,
    provider_name_for, report_fallible, report_fallible_redact_blobs, response_parser_for,
    streaming_response_parser_for, tee_stream, unmapped_span_name,
};
use nanogateway_rate_limiting::{
    RateLimitManager, ResponseTokenUsage, backend::valkey::ValkeyBackend,
};

use crate::rate_limiting;
use tensorzero_auth::middleware::RequestApiKeyExtension;
use tensorzero_http::{HttpClientError, TensorzeroHttpClient};

use secrecy::ExposeSecret;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use tracing::{Instrument, field};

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
    fn for_request(&self, matched_special_route_index: Option<usize>) -> &ProviderCredential {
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

fn credential_header(kind: &ResolvedCredentialKind) -> Option<(String, String)> {
    match kind {
        ResolvedCredentialKind::Header { value, header } => {
            Some((header.clone(), value.expose_secret().to_string()))
        }
        ResolvedCredentialKind::None => None,
    }
}

/// The set of inbound auth headers to strip before forwarding upstream.
///
/// Returns the full [`SENSITIVE_AUTH_HEADERS`] set in the default case —
/// credential injection happens after the strip and uses `insert()`, so any
/// inbound copy of an injected header would have been overwritten anyway.
///
/// BYO-key carve-out: when `auth.required = false` AND the provider has no
/// credential, returns an empty slice so the client's own auth headers pass
/// through (local LLMs, OpenRouter-style BYO key, etc.).
fn strip_auth_headers_for(
    auth_required: bool,
    credential: Option<&ProviderCredential>,
) -> &'static [&'static str] {
    let no_credential = matches!(
        credential,
        None | Some(ProviderCredential::Simple(ResolvedCredentialKind::None))
    );
    if !auth_required && no_credential {
        &[]
    } else {
        SENSITIVE_AUTH_HEADERS
    }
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

/// Derive `server.port` for the inner CLIENT span: the explicit port if the
/// hostname carries one (e.g. `localhost:3000`, `[::1]:8080`), else the
/// scheme default. Bracketed-IPv6 parsing is delegated to
/// [`parse_server_port`] so that `[::1]:8080` yields `8080` rather than
/// falling back to the scheme default.
fn port_for(scheme: &str, hostname: &str) -> u16 {
    parse_server_port(hostname).unwrap_or(if scheme == "https" { 443 } else { 80 })
}

/// Drain the tee's captured body onto the inner CLIENT span. Records the
/// disconnect / over-cap markers regardless of parsing outcome; runs the
/// supplied parser when present; gates content writes on the §10.1
/// capture-content opt-out marker.
fn record_captured_response(
    span: &tracing::Span,
    captured: CapturedBody,
    parser: Option<ResponseParser>,
) -> Option<ResponseTokenUsage> {
    // Record both lifecycle markers up front: over-cap and client-
    // disconnect aren't mutually exclusive (the tee can hit cap *and* be
    // dropped before end-of-stream), so the disconnect signal must
    // survive even when we skip the parse path due to body_dropped.
    if captured.was_dropped() {
        span.record("nanogateway.otel.body_dropped", true);
    }
    if captured.client_disconnected() {
        span.record("nanogateway.otel.client_disconnected", true);
    }
    // Upstream surfaced `Poll::Ready(Some(Err(_)))` mid-stream — the
    // client saw a truncated response, but the response status had
    // already been written. Flip the inner CLIENT span to ERROR and
    // stash the formatted error message for trace consumers. We still
    // run the parser below: bytes captured before the error may form a
    // complete provider response (e.g. a full SSE final-chunk arrived
    // just before the connection died).
    if let Some(err) = captured.upstream_error() {
        span.record("otel.status_code", "ERROR");
        span.record("error.type", "upstream_response_stream_failed");
        span.record("nanogateway.otel.response_stream_error", err);
    }

    if captured.was_dropped() {
        // Don't attempt to parse — buffer is empty by design.
        return None;
    }

    let parser = parser?;
    let bytes = captured.bytes();
    if bytes.is_empty() {
        return None;
    }

    let loose = parser(bytes);
    record_response_parts(span, &loose);
    let usage = loose.value.usage();
    let input = token_count(usage.input.as_ref())?;
    let output = token_count(usage.output.as_ref())?;
    let total_tokens = match (input, output) {
        (Some(i), Some(o)) => i.saturating_add(o),
        (Some(v), None) | (None, Some(v)) => v,
        (None, None) => return None,
    };
    Some(ResponseTokenUsage { total_tokens })
}

/// Resolve a token-count field to a `u64`. Three outcomes:
/// - `Some(Some(n))`: present and valid.
/// - `Some(None)`: absent (field not reported by the provider).
/// - `None`: Fallible parse error or non-representable value (e.g. negative
///   count); the caller should abort token-usage reporting entirely rather
///   than silently undercount.
fn token_count(field: Option<&Fallible<i64>>) -> Option<Option<u64>> {
    match field {
        None => Some(None),
        Some(f) => Some(Some(u64::try_from(*f.as_ok()?).ok()?)),
    }
}

/// Drain a parsed `Loose<ResponseParts>` onto the inner CLIENT span. Non-
/// content fields land unconditionally; content fields gate on §10.1.
fn record_response_parts(
    span: &tracing::Span,
    loose: &nanogateway_otel::Loose<nanogateway_otel::ResponseParts>,
) {
    // `gen_ai.response.model` and `gen_ai.usage.input_tokens` are present on
    // every variant — pull them through the common accessors so we don't
    // repeat the calls inside each arm. `output_tokens` and the prompt-cache
    // fields (`cache_creation.input_tokens`, `cache_read.input_tokens`) are
    // chat-only (embeddings has no generation phase, no prompt cache) and
    // emitted in that arm.
    report_fallible(span, "gen_ai.response.model", loose.value.response_model());
    let usage = loose.value.usage();
    report_fallible(span, "gen_ai.usage.input_tokens", &usage.input);

    let any_value_set = match &loose.value {
        nanogateway_otel::ResponseParts::ChatCompletion(parts) => {
            report_fallible(span, "gen_ai.response.id", &parts.response_id);
            report_fallible(
                span,
                "gen_ai.response.finish_reasons",
                &parts.finish_reasons,
            );
            report_fallible(span, "gen_ai.usage.output_tokens", &parts.usage.output);
            report_fallible(
                span,
                "gen_ai.usage.cache_read.input_tokens",
                &parts.usage.cache_read,
            );
            report_fallible(
                span,
                "gen_ai.usage.cache_creation.input_tokens",
                &parts.usage.cache_creation,
            );
            report_fallible(
                span,
                "gen_ai.usage.reasoning.output_tokens",
                &parts.usage.reasoning,
            );

            // Content field — gated on the §10.1 opt-out marker. Blob
            // payloads are redacted (see request-side comment).
            if !is_content_suppressed() {
                report_fallible_redact_blobs(span, "gen_ai.output.messages", &parts.messages);
            }

            parts.response_id.is_some()
                || parts.response_model.is_some()
                || parts.messages.is_some()
                || parts.finish_reasons.is_some()
                || !parts.usage.is_empty()
        }
        nanogateway_otel::ResponseParts::Embeddings(parts) => {
            parts.response_model.is_some() || !parts.usage.is_empty()
        }
    };

    // Parse-error summary (§13). Held in `response_parse_*` fields so the
    // async response-side write can't overwrite the request-side signal
    // recorded earlier in the request handler.
    if !loose.errors.is_empty() {
        let status = if any_value_set { "partial" } else { "failed" };
        span.record("nanogateway.otel.response_parse_status", status);
        let mut kinds: Vec<&'static str> = loose.errors.iter().map(|e| e.kind.as_str()).collect();
        kinds.sort_unstable();
        kinds.dedup();
        if let Ok(s) = serde_json::to_string(&kinds) {
            span.record("nanogateway.otel.response_parse_error_kind", s.as_str());
        }
    }

    // Structured payload with lazily-attached field names. Emitted last so
    // any field-name updates from the per-field recorders above land in
    // each error's `Arc<Mutex<...>>` slot before serialization.
    finish_parse_errors(span, &loose.errors, ParseSide::Response);
}

/// Drain a parsed `Loose<RequestParts>` onto the inner CLIENT span:
/// sampling/model/format fields land unconditionally; content fields
/// (`gen_ai.input.messages`, `gen_ai.system_instructions`,
/// `gen_ai.tool.definitions`) are gated on the §10.1 capture-content
/// opt-out marker. Parse failures get summarized in
/// `nanogateway.otel.request_parse_status` /
/// `nanogateway.otel.request_parse_error_kind`, and a structured payload
/// with lazily-attached field names lands in
/// `nanogateway.otel.request_parse_errors`.
fn record_request_parts(
    span: &tracing::Span,
    loose: &nanogateway_otel::Loose<nanogateway_otel::RequestParts>,
) {
    // `gen_ai.request.model` is present on every variant — record it through
    // the common accessor so we don't have to repeat the call inside each arm.
    // Body-extracted model wins over the URL-extracted model recorded earlier:
    // for OpenAI/Anthropic the model is in the body, never in the URL.
    report_fallible(span, "gen_ai.request.model", loose.value.model());

    let any_value_set = match &loose.value {
        nanogateway_otel::RequestParts::ChatCompletion(parts) => {
            // Header-sourced conversation id (Anthropic's
            // `X-Claude-Code-Session-Id`). `Fallible` because the header
            // value can fail UTF-8 conversion.
            report_fallible(span, "gen_ai.conversation.id", &parts.conversation_id);
            report_fallible(
                span,
                "gen_ai.request.temperature",
                &parts.sampling.temperature,
            );
            report_fallible(span, "gen_ai.request.top_p", &parts.sampling.top_p);
            report_fallible(span, "gen_ai.request.top_k", &parts.sampling.top_k);
            report_fallible(
                span,
                "gen_ai.request.max_tokens",
                &parts.sampling.max_tokens,
            );
            report_fallible(
                span,
                "gen_ai.request.frequency_penalty",
                &parts.sampling.frequency_penalty,
            );
            report_fallible(
                span,
                "gen_ai.request.presence_penalty",
                &parts.sampling.presence_penalty,
            );
            report_fallible(span, "gen_ai.request.stream", &parts.stream);
            report_fallible(span, "gen_ai.request.seed", &parts.seed);
            // OTel attribute values can be string arrays — JSON-encode for now;
            // PR 12's e2e harness will assert the shape arrives intact.
            report_fallible(span, "gen_ai.request.stop_sequences", &parts.stop_sequences);
            report_fallible(span, "gen_ai.request.choice.count", &parts.choice_count);
            report_fallible(span, "gen_ai.output.type", &parts.output_type);

            // Content fields — gated on the §10.1 opt-out marker.
            // Blob payloads (base64 image / audio / video) are stripped
            // from `gen_ai.input.messages` / `gen_ai.system_instructions`
            // before recording so multimodal inputs don't bloat (or leak
            // raw bytes into) the OTel export. See `redact_blob_content`.
            if !is_content_suppressed() {
                report_fallible_redact_blobs(span, "gen_ai.input.messages", &parts.messages);
                report_fallible_redact_blobs(
                    span,
                    "gen_ai.system_instructions",
                    &parts.system_instructions,
                );
                report_fallible(span, "gen_ai.tool.definitions", &parts.tool_definitions);
            }

            parts.model.is_some()
                || parts.messages.is_some()
                || parts.system_instructions.is_some()
                || parts.tool_definitions.is_some()
                || !parts.sampling.is_empty()
                || parts.stream.is_some()
                || parts.seed.is_some()
                || parts.stop_sequences.is_some()
                || parts.choice_count.is_some()
                || parts.output_type.is_some()
                || parts.conversation_id.is_some()
        }
        nanogateway_otel::RequestParts::Embeddings(parts) => {
            report_fallible(
                span,
                "gen_ai.request.encoding_formats",
                &parts.encoding_formats,
            );
            parts.model.is_some() || parts.encoding_formats.is_some()
        }
    };

    // Parse-error summary attributes (§13).
    if !loose.errors.is_empty() {
        let status = if any_value_set { "partial" } else { "failed" };
        span.record("nanogateway.otel.request_parse_status", status);
        // Bounded-cardinality kind set, deduplicated.
        let mut kinds: Vec<&'static str> = loose.errors.iter().map(|e| e.kind.as_str()).collect();
        kinds.sort_unstable();
        kinds.dedup();
        if let Ok(s) = serde_json::to_string(&kinds) {
            span.record("nanogateway.otel.request_parse_error_kind", s.as_str());
        }
    }

    // Structured payload with lazily-attached field names. Emitted last so
    // any field-name updates from the per-field recorders above land in
    // each error's `Arc<Mutex<...>>` slot before serialization.
    finish_parse_errors(span, &loose.errors, ParseSide::Request);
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

    let method = &parts.method;
    let uri = &parts.uri;
    let headers = &parts.headers;

    // Parse provider from path.
    let Some((provider_name, path_without_provider)) = parse_provider_from_path(uri.path()) else {
        return Ok(error_response(
            StatusCode::BAD_REQUEST,
            "missing provider name in path\n",
        ));
    };

    let Some(provider) = state.config.providers.get(provider_name) else {
        return Ok(error_response(
            StatusCode::NOT_FOUND,
            &format!("unknown provider: {provider_name}\n"),
        ));
    };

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

    // Build upstream URL.
    let downstream_path = match uri.query() {
        Some(qs) => format!("{path_without_provider}?{qs}"),
        None => path_without_provider.to_owned(),
    };
    let scheme = if provider.use_tls { "https" } else { "http" };
    let upstream_url = format!("{scheme}://{hostname}{downstream_path}");

    // Build upstream headers: start with downstream headers (filtered), then override
    // with credential headers. Using a HeaderMap ensures insert() replaces, not appends.
    //
    // We intentionally do NOT insert a `host` header — `filter_proxy_headers` strips it,
    // and reqwest derives `Host` (HTTP/1.1) or `:authority` (HTTP/2) from the request URL.
    // Setting `host` explicitly conflicts with `:authority` over HTTP/2 and some upstreams
    // (notably Google's) respond with PROTOCOL_ERROR.
    let mut upstream_headers = filter_proxy_headers(
        headers,
        strip_auth_headers_for(state.config.auth.required, credential),
    );

    // Inject credential (insert overrides any matching downstream header).
    match credential {
        Some(ProviderCredential::Simple(resolved)) => {
            if let Some((header_name, header_value)) = credential_header(resolved) {
                upstream_headers.insert(
                    HeaderName::from_bytes(header_name.as_bytes())
                        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
                    header_value
                        .parse()
                        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
                );
            }
        }
        Some(ProviderCredential::Aws(aws_credential)) => {
            let content_type = headers
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("application/octet-stream")
                .to_owned();

            // Ensure the content-type used for signing is also on the upstream request.
            // If the client omitted it, the fallback must be inserted so the
            // signature and the actual request agree.
            if !upstream_headers.contains_key("content-type") {
                upstream_headers.insert(
                    CONTENT_TYPE,
                    content_type
                        .parse()
                        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
                );
            }

            let signing_headers: Vec<(String, String)> = vec![
                ("host".to_owned(), hostname.clone()),
                ("content-type".to_owned(), content_type),
            ];

            // When we have an AWS credential, we either set `aws_region` or bail out before
            // getting here.
            let region = aws_region.as_deref().ok_or_else(|| {
                tracing::error!("aws_region was not set - this should never happen");
                StatusCode::INTERNAL_SERVER_ERROR
            })?;
            let signed = sign_request(
                aws_credential,
                region,
                method.as_str(),
                &downstream_path,
                &signing_headers,
                &body,
            )
            .await
            .map_err(|e| {
                tracing::error!("AWS signing failed: {e}");
                StatusCode::INTERNAL_SERVER_ERROR
            })?;

            for (header_name, header_value) in &signed.headers {
                upstream_headers.insert(
                    HeaderName::from_bytes(header_name.as_bytes())
                        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
                    header_value
                        .parse()
                        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
                );
            }
        }
        Some(ProviderCredential::Gcp(gcp_credential)) => {
            let headers = nanogateway_gcp::prepare_headers(gcp_credential)
                .await
                .map_err(|e| {
                    tracing::error!("GCP auth failed: {e}");
                    StatusCode::INTERNAL_SERVER_ERROR
                })?;
            for (header_name, header_value) in &headers {
                upstream_headers.insert(
                    HeaderName::from_bytes(header_name.as_bytes())
                        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
                    header_value
                        .parse()
                        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
                );
            }
        }
        None => {}
    }

    // ---- Inner CLIENT span (§8.2) -----------------------------------------
    // Built after credentials are resolved so config errors don't leak into
    // the inference-span timeline. Wraps the upstream `.send()` future via
    // `.instrument(...)` so the OTel context the propagator injects is this
    // span's, completing the inbound→outbound trace chain (§9).
    let gen_ai_provider_name =
        provider_name_for(provider_name, provider.otel_provider_name.as_deref());
    let (operation_name, url_extracted_model) = match matched_special_route_index {
        Some(idx) => {
            let route = &provider.special_routes[idx];
            let model = route.check_model_in_url(path_without_provider);
            (operation_name_for(route), model)
        }
        None => (UNKNOWN_OPERATION, None),
    };
    let span_name = if matched_special_route_index.is_some() {
        inner_span_name(operation_name, url_extracted_model)
    } else {
        unmapped_span_name(method.as_str(), provider_name)
    };
    // `server.address` strips an optional port from the (potentially
    // AWS-rewritten) hostname; `server.port` derives from the URL or the
    // scheme default. Both helpers honor bracketed IPv6 literals so a
    // `[::1]:8080` upstream records `server.address = "::1"` /
    // `server.port = 8080` rather than corrupted values.
    let server_address = parse_server_address(&hostname);
    let server_port = port_for(scheme, &hostname);

    let inner_span = tracing::info_span!(
        target: "nanogateway",
        "inference",
        otel.kind = "client",
        otel.name = %span_name,
        otel.status_code = field::Empty,
        gen_ai.provider.name = %gen_ai_provider_name,
        gen_ai.operation.name = %operation_name,
        gen_ai.conversation.id = field::Empty,
        gen_ai.request.model = field::Empty,
        gen_ai.request.stream = field::Empty,
        gen_ai.request.seed = field::Empty,
        gen_ai.request.temperature = field::Empty,
        gen_ai.request.top_p = field::Empty,
        gen_ai.request.top_k = field::Empty,
        gen_ai.request.max_tokens = field::Empty,
        gen_ai.request.frequency_penalty = field::Empty,
        gen_ai.request.presence_penalty = field::Empty,
        gen_ai.request.stop_sequences = field::Empty,
        gen_ai.request.encoding_formats = field::Empty,
        gen_ai.request.choice.count = field::Empty,
        gen_ai.output.type = field::Empty,
        gen_ai.input.messages = field::Empty,
        gen_ai.system_instructions = field::Empty,
        gen_ai.tool.definitions = field::Empty,
        gen_ai.output.messages = field::Empty,
        gen_ai.response.id = field::Empty,
        gen_ai.response.model = field::Empty,
        gen_ai.response.finish_reasons = field::Empty,
        gen_ai.usage.input_tokens = field::Empty,
        gen_ai.usage.output_tokens = field::Empty,
        gen_ai.usage.cache_creation.input_tokens = field::Empty,
        gen_ai.usage.cache_read.input_tokens = field::Empty,
        gen_ai.usage.reasoning.output_tokens = field::Empty,
        nanogateway.otel.request_parse_status = field::Empty,
        nanogateway.otel.request_parse_error_kind = field::Empty,
        nanogateway.otel.request_parse_errors = field::Empty,
        nanogateway.otel.response_parse_status = field::Empty,
        nanogateway.otel.response_parse_error_kind = field::Empty,
        nanogateway.otel.response_parse_errors = field::Empty,
        nanogateway.otel.body_dropped = field::Empty,
        nanogateway.otel.client_disconnected = field::Empty,
        nanogateway.otel.response_stream_error = field::Empty,
        server.address = %server_address,
        server.port = server_port,
        http.request.method = %method,
        http.response.status_code = field::Empty,
        error.type = field::Empty,
    );
    if let Some(model) = url_extracted_model {
        inner_span.record("gen_ai.request.model", model);
    }

    // ---- Request-body parsing (§6, §13) -----------------------------------
    // Run when a parser exists for the matched route AND the body parsed
    // upstream into a `Value`. Sampling parameters and
    // `gen_ai.request.model` (body-extracted) always land on the span;
    // content fields (`gen_ai.input.messages`, `gen_ai.system_instructions`,
    // `gen_ai.tool.definitions`) gate on the §10.1 capture-content opt-out
    // marker the middleware may have attached.
    if let Some(idx) = matched_special_route_index
        && let Some(parsed) = parsed_body.as_ref()
    {
        let route = &provider.special_routes[idx];
        if has_request_parser(route) {
            let loose = parse_request_for(route, &parts, parsed);
            record_request_parts(&inner_span, &loose);
        }
    }

    // Inject this span's OTel context as the outbound `traceparent`. When
    // OTel is disabled the propagator is unregistered and this is a no-op
    // (§9). When enabled, the upstream provider — if also OTel-instrumented —
    // sees nanogateway as its parent.
    inject_traceparent(&inner_span, &mut upstream_headers);

    let upstream_req = state
        .http_client
        .request(method.clone(), &upstream_url)
        .headers(upstream_headers);

    let send_span = inner_span.clone();
    let upstream_resp = upstream_req
        .body(body)
        .send()
        .instrument(send_span)
        .await
        .map_err(|e| {
            inner_span.record("otel.status_code", "ERROR");
            inner_span.record("error.type", "upstream_request_failed");
            tracing::error!("upstream request failed: {e}");
            StatusCode::BAD_GATEWAY
        })?;

    let status = upstream_resp.status();
    inner_span.record("http.response.status_code", status.as_u16());
    if status.is_server_error() {
        inner_span.record("otel.status_code", "ERROR");
        inner_span.record("error.type", status.as_str());
    }
    let resp_headers = upstream_resp.headers().clone();

    // ---- Response-body tee (§7) -------------------------------------------
    // Wrap the upstream stream so each chunk forwards to the client AND
    // accumulates into a buffer (capped per `[telemetry].response_body_cap_bytes`,
    // default 4 MiB; for v1 we use a hard-coded constant — the resolved
    // value will plumb through in a follow-up).
    //
    // Skip the tee entirely when there is no parser to consume the
    // captured body — copying every chunk and spawning a task only to
    // early-return is avoidable overhead on unsupported routes.
    let resp_body = upstream_resp.bytes_stream();
    // Pick streaming vs non-streaming parser based on response Content-Type.
    // OpenAI streams as `text/event-stream`; everything else is JSON. Per
    // RFC 7231 §3.1.1.1 the type/subtype tokens are case-insensitive, and a
    // valid value may carry parameters (e.g. `text/event-stream; charset=utf-8`)
    // — strip those before comparing.
    let is_event_stream = resp_headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| {
            let media_type = s.split(';').next().unwrap_or("").trim();
            media_type.eq_ignore_ascii_case("text/event-stream")
        });
    let matched_route = matched_special_route_index.map(|idx| &provider.special_routes[idx]);
    // Vertex/AI Studio `:streamGenerateContent` ships its body as either
    // SSE (`text/event-stream`, with `?alt=sse`) or a JSON array
    // (`application/json`, the default). The route variant is the
    // authoritative streaming signal for these — Content-Type alone
    // misclassifies the JSON-array variant as non-streaming.
    let is_explicit_streaming_route = matches!(
        matched_route,
        Some(
            SpecialRoute::GcpVertexV1ModelsStreamGenerateContent { .. }
                | SpecialRoute::GoogleV1betaModelsStreamGenerateContent { .. }
        )
    );
    let response_parser = matched_route.and_then(|route| {
        if is_event_stream || is_explicit_streaming_route {
            streaming_response_parser_for(route)
        } else {
            response_parser_for(route)
        }
    });

    let response_body = match response_parser {
        Some(parser) => {
            let (forwarded, captured_rx) = tee_stream(resp_body, RESPONSE_BODY_CAP_BYTES);
            // Spawn the parse-and-record task. Holds a clone of
            // `inner_span` so it can record on the span after the request
            // handler has returned; `Instrument` propagates the OTel
            // Context (and therefore the `InFlightOtelOnlySpan` token
            // from §11.3) so graceful shutdown waits for this task to
            // drain before flushing the exporter.
            let parse_span = inner_span.clone();
            tokio::spawn(
                async move {
                    if let Ok(captured) = captured_rx.await {
                        let usage = record_captured_response(&parse_span, captured, Some(parser));
                        rate_limiting::post_consume(rate_limit_ticket, usage).await;
                    }
                    // Sender dropped without firing is unreachable —
                    // TeeStream::Drop fires unconditionally. If it
                    // happens, leave the span as-is.
                }
                .instrument(inner_span.clone()),
            );
            Body::from_stream(forwarded)
        }
        None => {
            // No response parser → we can't extract token usage. Surface
            // any tokens_per_X reservation via `post_consume`'s skipped-no-
            // usage metric + warn (a no-op when the ticket has no token
            // borrows, so requests-only rules stay silent). Without this
            // the ticket falls out of scope and the bucket is never
            // debited.
            tokio::spawn(
                async move {
                    rate_limiting::post_consume(rate_limit_ticket, None).await;
                }
                .instrument(inner_span.clone()),
            );
            Body::from_stream(resp_body)
        }
    };

    let filtered_resp_headers = filter_proxy_headers(&resp_headers, &[]);
    let mut response = axum::response::Response::builder().status(status);
    for (name, value) in &filtered_resp_headers {
        response = response.header(name, value);
    }
    response
        .body(response_body)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

/// Hard-coded for v1; the resolved `[telemetry].response_body_cap_bytes`
/// value will plumb through `AppState` in a follow-up. Matches §10's
/// default of 4 MiB.
const RESPONSE_BODY_CAP_BYTES: usize = 4 * 1024 * 1024;

/// Headers that a proxy must not forward (RFC 7230 §6.1 hop-by-hop headers,
/// plus `host` and `content-length` which the proxy sets itself).
///
/// Sensitive auth headers (e.g. `authorization`, `x-api-key`) are handled
/// separately via `strip_auth_headers` — see [`filter_proxy_headers`] and
/// [`SENSITIVE_AUTH_HEADERS`].
const PROXY_SKIP_HEADERS: &[&str] = &[
    "host",
    "content-length",
    // RFC 7230 §6.1 hop-by-hop headers
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// Auth-bearing headers used by mainstream LLM providers. By default these are
/// stripped from inbound requests before forwarding upstream — operators
/// configure the upstream credential out-of-band, so any inbound copy is at
/// best redundant and at worst a leak (the client's nanogateway key, an
/// unrelated tool's token, or another provider's secret reaching this
/// provider's logs).
///
/// Credential injection runs after the strip and uses `HeaderMap::insert()`,
/// so any of these the configured credential supplies gets re-inserted with
/// the gateway's own value. BYO-key mode (`auth.required = false` with a
/// `none` credential) opts out entirely — see [`strip_auth_headers_for`].
///
/// Names are lowercase to match `HeaderName::as_str()`.
const SENSITIVE_AUTH_HEADERS: &[&str] = &[
    "authorization",  // OpenAI, OpenRouter, AWS SigV4, GCP
    "x-api-key",      // Anthropic
    "x-goog-api-key", // Google AI Studio / Gemini
    "api-key",        // Azure OpenAI
];

/// Filters headers for proxying: removes hop-by-hop headers (RFC 7230 §6.1),
/// `host`, `content-length`, and any headers listed in the `Connection` header.
///
/// `strip_auth_headers` lists header names (lowercase) to additionally remove —
/// typically [`SENSITIVE_AUTH_HEADERS`], or empty in BYO-key mode.
/// See [`strip_auth_headers_for`].
fn filter_proxy_headers(headers: &HeaderMap, strip_auth_headers: &[&str]) -> HeaderMap {
    // The `Connection` header may list additional per-connection headers to strip.
    let connection_headers: Vec<String> = headers
        .get_all("connection")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();

    let mut filtered = HeaderMap::new();
    for (name, value) in headers {
        let name_str = name.as_str();
        let skip = PROXY_SKIP_HEADERS.contains(&name_str)
            || strip_auth_headers
                .iter()
                .any(|h| h.eq_ignore_ascii_case(name_str))
            || connection_headers.iter().any(|h| h == name_str);
        if !skip && let Ok(n) = HeaderName::from_bytes(name_str.as_bytes()) {
            filtered.append(n, value.clone());
        }
    }
    filtered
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

    fn header_map(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (k, v) in pairs {
            map.append(
                axum::http::HeaderName::from_bytes(k.as_bytes()).expect("valid header name"),
                v.parse().expect("valid header value"),
            );
        }
        map
    }

    #[test]
    fn test_filter_proxy_headers_keeps_normal_headers() {
        let headers = header_map(&[
            ("content-type", "application/json"),
            ("accept", "*/*"),
            ("x-custom", "value"),
        ]);
        let filtered = filter_proxy_headers(&headers, SENSITIVE_AUTH_HEADERS);
        assert_eq!(filtered.get("content-type").unwrap(), "application/json");
        assert_eq!(filtered.get("accept").unwrap(), "*/*");
        assert_eq!(filtered.get("x-custom").unwrap(), "value");
    }

    #[test]
    fn test_filter_proxy_headers_strips_hop_by_hop() {
        let headers = header_map(&[
            ("content-type", "application/json"),
            ("connection", "keep-alive"),
            ("keep-alive", "timeout=5"),
            ("transfer-encoding", "chunked"),
            ("te", "trailers"),
            ("trailer", "Expires"),
            ("upgrade", "websocket"),
            ("proxy-authenticate", "Basic"),
            ("proxy-authorization", "Basic abc"),
        ]);
        let filtered = filter_proxy_headers(&headers, SENSITIVE_AUTH_HEADERS);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered.get("content-type").unwrap(), "application/json");
    }

    #[test]
    fn test_filter_proxy_headers_strips_all_sensitive_auth_headers() {
        // With the full strip set (the default once auth is required or any
        // credential is configured), every sensitive auth header in the
        // inbound request is removed so it cannot leak upstream.
        let headers = header_map(&[
            ("authorization", "Bearer sk-t0-secret"),
            ("x-api-key", "sk-anthropic-secret"),
            ("x-goog-api-key", "AIzaSy-google-secret"),
            ("api-key", "azure-secret"),
            ("content-type", "application/json"),
        ]);
        let filtered = filter_proxy_headers(&headers, SENSITIVE_AUTH_HEADERS);
        assert!(filtered.get("authorization").is_none());
        assert!(filtered.get("x-api-key").is_none());
        assert!(filtered.get("x-goog-api-key").is_none());
        assert!(filtered.get("api-key").is_none());
        assert_eq!(filtered.get("content-type").unwrap(), "application/json");
    }

    #[test]
    fn test_filter_proxy_headers_strip_set_is_case_insensitive() {
        // Inbound header casing is normalized by HeaderMap, but the strip set
        // entries themselves should match case-insensitively too.
        let headers = header_map(&[
            ("X-API-KEY", "leak-me-not"),
            ("Authorization", "Bearer leak-me-not"),
        ]);
        let filtered = filter_proxy_headers(&headers, &["AUTHORIZATION", "x-API-key"]);
        assert!(filtered.get("authorization").is_none());
        assert!(filtered.get("x-api-key").is_none());
    }

    #[test]
    fn test_filter_proxy_headers_passes_auth_headers_when_strip_set_empty() {
        // With an empty strip set (BYO-key mode), every sensitive auth header
        // is forwarded as-is.
        let headers = header_map(&[
            ("authorization", "Bearer client-key"),
            ("x-api-key", "client-anthropic-key"),
            ("content-type", "application/json"),
        ]);
        let filtered = filter_proxy_headers(&headers, &[]);
        assert_eq!(filtered.get("authorization").unwrap(), "Bearer client-key");
        assert_eq!(filtered.get("x-api-key").unwrap(), "client-anthropic-key");
        assert_eq!(filtered.get("content-type").unwrap(), "application/json");
    }

    #[test]
    fn test_filter_proxy_headers_strips_host_and_content_length() {
        let headers = header_map(&[
            ("host", "example.com"),
            ("content-length", "42"),
            ("accept", "*/*"),
        ]);
        let filtered = filter_proxy_headers(&headers, SENSITIVE_AUTH_HEADERS);
        assert!(filtered.get("host").is_none());
        assert!(filtered.get("content-length").is_none());
        assert_eq!(filtered.get("accept").unwrap(), "*/*");
    }

    #[test]
    fn test_filter_proxy_headers_strips_connection_listed_headers() {
        let headers = header_map(&[
            ("connection", "close, x-custom-hop"),
            ("x-custom-hop", "secret"),
            ("x-other", "keep"),
        ]);
        let filtered = filter_proxy_headers(&headers, SENSITIVE_AUTH_HEADERS);
        assert!(filtered.get("connection").is_none());
        assert!(filtered.get("x-custom-hop").is_none());
        assert_eq!(filtered.get("x-other").unwrap(), "keep");
    }

    #[test]
    fn test_filter_proxy_headers_preserves_multi_valued_headers() {
        let headers = header_map(&[
            ("set-cookie", "a=1"),
            ("set-cookie", "b=2"),
            ("set-cookie", "c=3"),
            ("x-single", "only-one"),
        ]);
        let filtered = filter_proxy_headers(&headers, SENSITIVE_AUTH_HEADERS);
        let cookies: Vec<&str> = filtered
            .get_all("set-cookie")
            .iter()
            .map(|v| v.to_str().expect("valid"))
            .collect();
        assert_eq!(cookies, vec!["a=1", "b=2", "c=3"]);
        assert_eq!(filtered.get("x-single").unwrap(), "only-one");
    }

    #[test]
    fn test_filter_proxy_headers_strips_multiple_connection_headers() {
        let headers = header_map(&[
            ("connection", "close"),
            ("connection", "x-custom-hop"),
            ("x-custom-hop", "secret"),
            ("x-other", "keep"),
        ]);
        let filtered = filter_proxy_headers(&headers, SENSITIVE_AUTH_HEADERS);
        assert!(filtered.get("connection").is_none());
        assert!(filtered.get("x-custom-hop").is_none());
        assert_eq!(filtered.get("x-other").unwrap(), "keep");
    }

    #[test]
    fn test_filter_proxy_headers_empty() {
        let headers = HeaderMap::new();
        let filtered = filter_proxy_headers(&headers, SENSITIVE_AUTH_HEADERS);
        assert!(filtered.is_empty());
    }

    #[test]
    fn test_strip_auth_headers_for_byo_key_mode() {
        // auth.required = false + no credential → forward everything.
        assert!(strip_auth_headers_for(false, None).is_empty());
        let none_cred = ProviderCredential::Simple(ResolvedCredentialKind::None);
        assert!(strip_auth_headers_for(false, Some(&none_cred)).is_empty());
    }

    #[test]
    fn test_strip_auth_headers_for_strips_all_when_auth_required() {
        // With auth required, every sensitive header is stripped — even ones
        // a `header` credential will re-insert (the strip-then-insert order
        // makes the carve-out unnecessary).
        use secrecy::SecretString;
        let cred = ProviderCredential::Simple(ResolvedCredentialKind::Header {
            value: SecretString::from("secret"),
            header: "X-API-Key".to_owned(),
        });
        assert_eq!(strip_auth_headers_for(true, None), SENSITIVE_AUTH_HEADERS);
        assert_eq!(
            strip_auth_headers_for(true, Some(&cred)),
            SENSITIVE_AUTH_HEADERS
        );
    }

    #[test]
    fn test_parse_provider_from_path_no_slash() {
        assert!(parse_provider_from_path("v1/proxy/openai").is_none());
    }
}
