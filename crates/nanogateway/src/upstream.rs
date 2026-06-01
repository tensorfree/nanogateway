//! Single-attempt upstream send: the I/O core shared by `proxy_handler`,
//! `gateway_handler`, and the routing strategy executor.
//!
//! The caller is responsible for all pre-rate-limit pre-decision work:
//! provider lookup, special-route matching, workspace/model/region
//! allowlist checks, region resolution, hostname derivation, and body
//! rewriting. Once the caller has *resolved* the attempt — i.e. has a
//! concrete provider, a matched `special_routes` index, a credential, an
//! (optional) AWS region, a final hostname, a final path, the resolved
//! bare model name and authenticated identity for the rate-limit key, and
//! the request bytes ready to forward — it builds a [`ResolvedAttempt`]
//! and calls one of the entry points below.
//!
//! Two-phase API:
//! - [`send_attempt`] handles route-policy enforcement, dynamic-credential
//!   header validation, rate-limit pre-check, URL/header construction, AWS
//!   SigV4 signing, inner CLIENT span construction, request-body parsing
//!   for OTel, traceparent injection, and the outbound `.send()`. It
//!   returns an [`UpstreamAttempt`] carrying the upstream response + the
//!   span state and the rate-limit ticket needed to commit. Callers (the
//!   strategy executor) can peek [`UpstreamAttempt::status`] before
//!   deciding whether to commit or abandon (the latter advances the
//!   fallback walker on a retriable status).
//! - [`commit_attempt`] consumes an [`UpstreamAttempt`] and produces the
//!   axum `Response` (sets up the response-body tee + spawns the
//!   post-flight rate-limit / parse task).
//!
//! [`send_once`] is the legacy one-shot wrapper that composes phase 1 +
//! phase 2 and always commits whatever the upstream returned — used by
//! the existing `/v1/proxy/{provider}/...` surface, which has no
//! fallback semantics.
//!
//! Centralizing the route gate, dynamic-credential validation, *and* the
//! rate-limit pre-check here means every dispatch surface (and every leg
//! of a future fallback chain) goes through the same checks in the same
//! order — and a route-denied or dynamic-credential-rejected request can
//! no longer silently debit a `requests_per_X` bucket.

use axum::body::Body;
use axum::http::{HeaderMap, StatusCode};
use bytes::Bytes;
use futures_util::StreamExt;
use http::header::{CONTENT_TYPE, HeaderName};
use http::request::Parts;
use nanogateway_aws::{DeferredAwsField, ResolvedAwsCredential, sign_request};
use nanogateway_cache::CacheEntry;
use nanogateway_config::{
    CredentialResolution, DYNAMIC_HEADER_PREFIX, ProviderConfig, ResolvedCredentialKind,
    credential_header as resolve_credential_header,
};
use nanogateway_core::Target;
use nanogateway_otel::{
    CapturedBody, Fallible, ParseSide, ResponseParser, UNKNOWN_OPERATION, finish_parse_errors,
    has_request_parser, inject_traceparent, inner_span_name, is_content_suppressed_in,
    operation_name_for, parse_request_for, parse_server_address, parse_server_port,
    provider_name_for, report_fallible, report_fallible_redact_blobs, response_parser_for,
    streaming_response_parser_for, tee_stream, unmapped_span_name,
};
use nanogateway_rate_limiting::{Authenticated, ResponseTokenUsage};
use secrecy::ExposeSecret;
use std::sync::Arc;
use std::time::Duration;
use tracing::{Instrument, field};

use crate::cache::{self, CacheDecision};
use crate::error::{NanogatewayError, RequestEntry};
use crate::proxy::{AppState, ProviderCredential};
use crate::rate_limiting;

/// Maximum bytes the response-body tee buffers before it stops accumulating.
/// Gates both the inference-cache write path
/// (`captured.was_dropped()` skips the cache store) and the OTel parse path
/// — anything larger than this is just not recoverable downstream regardless
/// of how the operator's
/// `[observability.otlp.traces].response_body_cap_bytes` is set. The OTel
/// knob is applied inside [`record_captured_response`] on top of this and
/// can only tighten the bound, never relax it (a 32 MiB OTel cap won't
/// expand the tee buffer past 4 MiB; a 64-byte one will skip the OTel parse
/// for bodies > 64 B even though the cache may still accept them).
const RESPONSE_CAPTURE_BUFFER_BYTES: usize = 4 * 1024 * 1024;

/// Maximum bytes captured from an upstream response body when wrapping it
/// into a [`RequestEntry`] for the gateway error envelope. Most LLM error
/// bodies are <2 KiB JSON; 64 KiB leaves room for verbose tracebacks without
/// bloating the error payload or copying multi-MB success-shape responses
/// onto an error path.
const ENVELOPE_BODY_CAP_BYTES: usize = 64 * 1024;

/// Hard ceiling on how long [`drain_attempt_into_entry`] will wait while
/// reading the upstream response body. If we trip this, we emit the bytes
/// captured so far plus a `...[truncated: read timeout]` marker so callers
/// can tell the body was cut short. The companion size-based cap
/// ([`ENVELOPE_BODY_CAP_BYTES`]) appends `...[truncated: body cap]` for the
/// same reason.
const ENVELOPE_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Synthetic header name used solely as a cache-key discriminator for
/// per-tenant AWS credentials resolved from `nanogateway-dynamic-*`
/// headers. It carries the (non-secret) `access_key_id` into
/// `build_cache_key`'s hash so two tenants with different AKs don't
/// collide on one cache entry. Never sent on any request; lives only in
/// the cloned `HeaderMap` passed to the key builder. Chosen
/// `x-nanogateway-cache-disc-*` to make accidental real-traffic
/// collisions impossible (no upstream emits this) and to stay out of
/// every `*_strip` list and the cache-key denylist.
const CACHE_KEY_AWS_AK_DISCRIMINATOR: HeaderName =
    HeaderName::from_static("x-nanogateway-cache-disc-aws-ak");

/// One fully-resolved upstream attempt. The caller has already validated
/// the request, matched a special route, resolved credentials/region, and
/// computed the upstream hostname + path. [`send_once`] /
/// [`send_attempt`] take it from here.
///
/// Borrows from `state` (provider + credential) are passed alongside as
/// arguments to the entry points rather than stored here, so this struct
/// stays compact. The `'a` lifetime ties `provider_name` and `auth` to
/// the `state` borrow held by the caller across the `.await`.
pub struct ResolvedAttempt<'a> {
    /// Provider key in `state.config.providers`, used for span attributes
    /// (`gen_ai.provider.name`, unmapped span name) and as the `provider`
    /// dimension of the rate-limit key.
    pub provider_name: &'a str,
    /// Index into `provider.special_routes` for the matched route. `None`
    /// for the legacy `/v1/proxy/<provider>/...` fallback when the inbound
    /// path doesn't match any special route — that path still gets
    /// forwarded with the provider's default credential, but request/
    /// response parsing and the operation-name span attribute are skipped.
    pub matched_special_route_index: Option<usize>,
    /// AWS region resolved by the caller for AWS-credentialed providers.
    /// `None` for non-AWS credentials.
    pub aws_region: Option<String>,
    /// Final upstream hostname — already includes any AWS subdomain
    /// substitution.
    pub hostname: String,
    /// Final path + (optional `?query`) to forward upstream. Already
    /// reflects any body/URL rewriting the caller performed.
    pub downstream_path: String,
    /// Path without query string, used for the matched route's
    /// `check_model_in_url`. (AWS signing uses `downstream_path` as the
    /// canonical URI, so the query string participates in the signature.)
    pub path_for_route_check: String,
    /// Bare resolved model name for the rate-limit key. For the gateway
    /// surface this is the post-`parse_model_token` model (e.g. `gpt-5`,
    /// not `openai::gpt-5`); for the proxy surface this is the body/URL
    /// `model` field as the client sent it. `None` when no model is
    /// available (proxy catch-all routes that didn't match a special route);
    /// rate-limit rules with a `models.<m>` leaf will simply not fire.
    ///
    /// Owned (rather than borrowed) so the caller can extract the model
    /// from `parsed_body` and then hand `parsed_body` *itself* through
    /// without a borrow conflict — the body is mid-move when the attempt
    /// is assembled, so a `&str` here would be invalidated.
    pub model: Option<String>,
    /// Authenticated identity for the rate-limit key's workspace + api-key
    /// tiers. `None` for unauthenticated requests (only legal when
    /// `auth.required = false`); the rate-limit tree walker silently skips
    /// those tiers and only the `rules.global` subtree applies.
    pub auth: Option<Authenticated<'a>>,
    /// Request body bytes — already reflects any body rewriting the caller
    /// performed (e.g. the gateway surface's `model` field rewrite).
    pub body: Bytes,
    /// Pre-parsed body, when the caller has it. Skipped when the request
    /// body wasn't JSON.
    pub parsed_body: Option<serde_json::Value>,
    /// The translator + kinds resolved for this attempt, or `None` for
    /// the legacy `/v1/proxy/<provider>/...` fallback when the inbound
    /// path didn't match a special route (no translation applies). Today
    /// only `Identity` ever appears here; cross-schema translators land
    /// in a follow-up that lights up the response-side dispatch in
    /// [`commit_attempt`].
    pub translation: Option<nanogateway_translate::Translation>,
}

/// State carried between phase 1 ([`send_attempt`]) and phase 2
/// ([`commit_attempt`]) of a single upstream attempt. Holds the live
/// upstream response so the caller can either commit it (forward to the
/// client) or drop it (advance the fallback walker on a retriable
/// status). Also carries the rate-limit ticket acquired in phase 1 so
/// phase 2 can run the post-flight debit.
pub struct UpstreamAttempt {
    pub status: StatusCode,
    upstream_resp: tensorzero_http::TensorzeroResponseWrapper,
    inner_span: tracing::Span,
    resp_headers: HeaderMap,
    /// Owned `String` (not a borrow) so the attempt can live across the
    /// `.await` between phases — the original `ResolvedAttempt<'a>`
    /// borrow doesn't survive into here.
    provider_name: String,
    matched_special_route_index: Option<usize>,
    /// Rate-limit ticket acquired in phase 1's pre-check. Threaded
    /// through to the post-flight `post_consume` task in phase 2.
    rate_limit_ticket: Option<rate_limiting::TicketHandle>,
    /// §10.1 capture-content decision carried from phase 1 into phase 2 so
    /// the spawned parse task can gate `gen_ai.output.messages` recording
    /// without re-deriving it.
    suppress_content: bool,
    /// Cache state acquired in phase 1. `Eligible` when the lookup decided
    /// the response is cacheable and the request missed (so phase 2 should
    /// populate the cache on a clean 2XX); `NotCacheable` when caching was
    /// skipped, bypassed, or the lookup hit an error.
    cache_state: AttemptCacheState,
    /// Translation handle threaded from phase 1 so phase 2's
    /// [`commit_attempt`] can dispatch the response-side methods. `None`
    /// for the legacy `/v1/proxy/<provider>/...` fallback when no special
    /// route matched. Today only `Identity` ever appears here, and
    /// `commit_attempt` short-circuits Identity to today's hot path.
    translation: Option<nanogateway_translate::Translation>,
}

impl UpstreamAttempt {
    /// HTTP status the upstream returned.
    pub fn status(&self) -> StatusCode {
        self.status
    }
}

/// Cache state threaded from phase 1 into phase 2 of an upstream attempt.
/// Drives whether phase 2 populates the cache from the captured response
/// body:
/// - `Eligible`: route is in the cache allowlist and the request missed
///   the cache. Phase 2 writes the response body to Valkey if it's a
///   clean 2XX.
/// - `NotCacheable`: caching is off globally, the client opted out with
///   `nanogateway-disable-caching: 1`, the route isn't in the allowlist,
///   or the lookup errored. Phase 2 skips the write.
#[derive(Debug, Clone)]
pub enum AttemptCacheState {
    Eligible { key: String },
    NotCacheable,
}

/// Outcome of phase 1 ([`send_attempt`]).
///
/// A cache hit produces a fully-formed [`Response`](axum::response::Response)
/// inside [`SendOutcome::Cached`]; callers forward it directly without going
/// through `commit_attempt`. A miss / skip produces [`SendOutcome::Live`]
/// holding the live upstream response so phase 2 can stream it through.
///
/// `Live` is boxed to keep the enum compact: `UpstreamAttempt` carries the
/// upstream stream wrapper, an OTel span, and a cloned `HeaderMap`, while
/// the cached variant is a thin `axum::Response`. Without the box,
/// `clippy::large_enum_variant` trips on the size disparity.
pub enum SendOutcome {
    Live(Box<UpstreamAttempt>),
    Cached(axum::response::Response),
}

/// Failure modes of phase 1 ([`send_attempt`]).
#[derive(Debug)]
pub enum SendError {
    /// Network/connect/DNS/TLS error reaching the upstream. String is the
    /// formatted `reqwest::Error` for operator diagnostics. Callers map
    /// this to a retriable attempt error so the fallback walker can
    /// advance to the next target.
    Network(String),
    /// Internal failure that happened before we contacted the upstream
    /// (e.g. AWS signing failed, malformed credential header, rate-limit
    /// pre-check denied). Carries the typed [`NanogatewayError`] so the
    /// caller can render it via `IntoResponse` while preserving the
    /// status code and message.
    Internal(NanogatewayError),
}

impl From<NanogatewayError> for SendError {
    fn from(err: NanogatewayError) -> Self {
        SendError::Internal(err)
    }
}

/// Legacy one-shot wrapper: composes phase 1 + phase 2 and always commits
/// whatever the upstream returned. Used by `/v1/proxy/{provider}/...`.
///
/// Failure modes:
///   - Network/connect/DNS/TLS error reaching the upstream → 503
///     [`NanogatewayError::UpstreamEnvelope`] with a single
///     [`RequestEntry`] carrying `status_code: null` and the formatted
///     reqwest error in `response_body`. Same shape as the gateway
///     surface's direct-dispatch network-error path.
///   - Internal failure before the upstream send (route gate, rate-limit
///     pre-check, AWS signing, etc.) → the typed `NanogatewayError`
///     renders directly via `IntoResponse`.
///   - Upstream HTTP response of *any* status → passes through verbatim
///     via `commit_attempt` (proxy is a transparent passthrough).
pub async fn send_once(
    state: &Arc<AppState>,
    provider: &ProviderConfig,
    credentials: &[ProviderCredential],
    attempt: ResolvedAttempt<'_>,
    parts: &Parts,
) -> Result<axum::response::Response, NanogatewayError> {
    let provider_name = attempt.provider_name.to_owned();
    let outcome = send_attempt(state, provider, credentials, attempt, parts)
        .await
        .map_err(|e| match e {
            SendError::Network(msg) => NanogatewayError::UpstreamEnvelope {
                status: StatusCode::SERVICE_UNAVAILABLE,
                message: format!("upstream `{provider_name}` request failed: {msg}"),
                requests: vec![network_request_entry(&provider_name, &msg)],
            },
            SendError::Internal(err) => err,
        })?;
    match outcome {
        SendOutcome::Cached(response) => Ok(response),
        SendOutcome::Live(upstream) => commit_attempt(state, *upstream).await,
    }
}

/// Build a [`RequestEntry`] for an attempt that never received an upstream
/// response (network / DNS / TLS error). `status_code` is `None` so the
/// envelope serializes the field as JSON `null`; `response_body` carries
/// the formatted reqwest error message so operators can see the failure
/// mode.
pub fn network_request_entry(provider_name: &str, msg: &str) -> RequestEntry {
    RequestEntry {
        provider: provider_name.to_owned(),
        status_code: None,
        response_headers: Vec::new(),
        response_body: msg.to_owned(),
    }
}

/// Build a [`RequestEntry`] for a `Strategy::Request` leaf whose
/// `(kind_in, kind_out)` pair has no translator registered. The leaf
/// can't be served by this request, but a sibling leaf in the same
/// fallback might be — so the walker treats this as a wrappable
/// failure (advance to the next target) rather than a committed error,
/// and the entry surfaces in the 503 envelope so operators can see
/// which leaves were skipped and why.
///
/// `status_code` is `None` (no upstream was contacted), matching the
/// shape of [`network_request_entry`].
pub fn no_translator_request_entry(
    provider_name: &str,
    kind_in: nanogateway_config::SpecialRouteKind,
    kind_out: nanogateway_config::SpecialRouteKind,
) -> RequestEntry {
    RequestEntry {
        provider: provider_name.to_owned(),
        status_code: None,
        response_headers: Vec::new(),
        response_body: format!(
            "no translator from `{kind_in}` to `{kind_out}`",
            kind_in = kind_in.as_str(),
            kind_out = kind_out.as_str(),
        ),
    }
}

/// Phase 1 — run the route-policy gate, the rate-limit pre-check, build
/// the outbound request, and send it. Returns an [`UpstreamAttempt`]
/// holding the (un-consumed) upstream response so the caller can peek
/// the status before deciding whether to commit the body to the client.
///
/// See module-level docs for the boundary between phase 1 and phase 2.
pub async fn send_attempt(
    state: &Arc<AppState>,
    provider: &ProviderConfig,
    credentials: &[ProviderCredential],
    attempt: ResolvedAttempt<'_>,
    parts: &Parts,
) -> Result<SendOutcome, SendError> {
    let ResolvedAttempt {
        provider_name,
        matched_special_route_index,
        aws_region,
        hostname,
        downstream_path,
        path_for_route_check,
        model,
        auth,
        body,
        parsed_body,
        translation,
    } = attempt;

    let headers = &parts.headers;

    // Route policy gate — enforced here at the upstream-send choke point so
    // every dispatch surface (`/v1/proxy/...`, `/v1/gateway/...`, future
    // routing-entry dispatch) goes through the same check. Callers that
    // assemble a `ResolvedAttempt` cannot bypass it; any new dispatch path
    // inherits this gate for free. Do NOT move this back into the per-surface
    // handlers — that's how the gateway-surface bypass slipped in.
    //
    // The gate runs *before* the cache lookup AND the rate-limit pre-check
    // below so a request that's policy-denied doesn't serve a cached
    // response (the operator may have flipped a denylist since the entry
    // was written) or debit any `requests_per_X` bucket — there is no
    // refund path on the `Ticket` once `pre_check` consumes it, so the
    // ordering here is load-bearing.
    provider
        .check_route(&parts.method, &path_for_route_check)
        .map_err(|denied| SendError::Internal(denied.into()))?;

    // Dynamic-credential validation — runs ahead of the cache lookup and
    // the rate-limit pre-check for the same load-bearing reason as the
    // route gate above: a request rejected for a missing/invalid
    // `nanogateway-dynamic-*` header (401/400) never reaches the upstream,
    // so it must not serve a cached response (operator may have just
    // rotated the credential expectation) nor debit any `requests_per_X`
    // bucket. Otherwise a client can spam malformed dynamic-credential
    // requests to exhaust per-tenant or per-provider request budgets while
    // no upstream call is ever made.
    //
    // Both `resolve_credential_header` (Simple) and `materialize_dynamic`
    // (AWS) are pure header inspections with no I/O, so moving them ahead
    // of cache/pre_check costs nothing. The resolved outcome is threaded
    // through to the credential-injection block below so the work happens
    // once. For Simple credentials we collapse the `CredentialResolution`
    // into the shape the injection block actually needs:
    // `Some((name, value))` to insert that header, or `None` to insert
    // nothing. Folding the already-validated enum down here means the
    // injection block doesn't have to re-match on dead variants
    // (`MissingDynamic`/`InvalidDynamic` already returned 401/400 below).
    // Each header-injecting (`Simple`) credential contributes one
    // `(name, value)` pair; multiple may be stacked and are all applied.
    // A `dynamic::` source whose inbound header is missing/invalid rejects
    // the whole request (401/400) — the first such failure wins.
    let mut simple_inject: Vec<(String, String)> = Vec::new();
    for credential in credentials {
        match credential {
            ProviderCredential::Simple(resolved) => {
                match resolve_credential_header(resolved, headers) {
                    CredentialResolution::Inject(name, value) => simple_inject.push((name, value)),
                    CredentialResolution::None => {}
                    CredentialResolution::MissingDynamic { header_name } => {
                        tracing::info!(
                            provider = %provider_name,
                            expected_header = %header_name,
                            "rejecting request: missing dynamic-credential header"
                        );
                        return Err(SendError::Internal(
                            NanogatewayError::MissingDynamicCredentialHeader { header_name },
                        ));
                    }
                    CredentialResolution::InvalidDynamic { header_name } => {
                        tracing::info!(
                            provider = %provider_name,
                            expected_header = %header_name,
                            "rejecting request: dynamic-credential header has non-ASCII value"
                        );
                        return Err(SendError::Internal(
                            NanogatewayError::InvalidDynamicCredentialHeader { header_name },
                        ));
                    }
                }
            }
            // The SDK credentials are materialized and applied in their own
            // blocks further down (AWS SigV4 signing and GCP ADC header prep),
            // not in this dynamic-header validation pass. They're matched
            // explicitly here — rather than skipped via a wildcard or
            // `let ... else { continue }` — so adding a new `ProviderCredential`
            // variant forces an explicit decision about how this pass treats it.
            ProviderCredential::Aws(_) | ProviderCredential::Gcp(_) => {}
        }
    }
    // SDK-exclusivity validation guarantees at most one `Aws` credential, and
    // never alongside any `Simple` entry above.
    let aws_credential = credentials.iter().find_map(|c| match c {
        ProviderCredential::Aws(aws) => Some(aws),
        _ => None,
    });
    let pre_resolved_aws: Option<ResolvedAwsCredential> = match aws_credential {
        Some(aws_credential) => match aws_credential.materialize_dynamic(headers) {
            Ok(maybe) => maybe,
            Err(nanogateway_aws::MaterializeError::MissingHeader { header_name }) => {
                tracing::info!(
                    provider = %provider_name,
                    expected_header = %header_name,
                    "rejecting request: missing dynamic AWS credential header"
                );
                return Err(SendError::Internal(
                    NanogatewayError::MissingDynamicCredentialHeader { header_name },
                ));
            }
            Err(nanogateway_aws::MaterializeError::InvalidHeaderValue { header_name }) => {
                tracing::info!(
                    provider = %provider_name,
                    expected_header = %header_name,
                    "rejecting request: dynamic AWS credential header has non-ASCII value"
                );
                return Err(SendError::Internal(
                    NanogatewayError::InvalidDynamicCredentialHeader { header_name },
                ));
            }
        },
        None => None,
    };

    let method = &parts.method;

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
        strip_auth_headers_for(credentials),
        FilterDirection::InboundToUpstream,
    );

    // ---- Inner CLIENT span (§8.2) -----------------------------------------
    // Built before credential injection — and before the cache lookup —
    // so a cache hit can record `nanogateway.cache.hit = true` on the
    // same span shape that misses use. The upstream `.send()` future
    // below is `.instrument(...)`-wrapped against this span, completing
    // the inbound→outbound trace chain on the miss path; on the hit
    // path no instrumented future runs but the span is still emitted.
    let gen_ai_provider_name =
        provider_name_for(provider_name, provider.otel_provider_name.as_deref());
    let (operation_name, url_extracted_model) = match matched_special_route_index {
        Some(idx) => {
            let route = &provider.special_routes[idx];
            let model = route.check_model_in_url(&path_for_route_check);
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
        nanogateway.otel.request_body_dropped = field::Empty,
        nanogateway.otel.client_disconnected = field::Empty,
        nanogateway.otel.response_stream_error = field::Empty,
        nanogateway.otel.content_suppressed = field::Empty,
        nanogateway.cache.hit = field::Empty,
        server.address = %server_address,
        server.port = server_port,
        http.request.method = %method,
        http.response.status_code = field::Empty,
        error.type = field::Empty,
        key.organization = field::Empty,
        key.workspace = field::Empty,
        key.public_id = field::Empty,
    );
    if let Some(model) = url_extracted_model {
        inner_span.record("gen_ai.request.model", model);
    }
    // Caller identity for authenticated requests. `auth` is `None` when
    // `auth.required = false` (BYO mode); we leave the fields empty in that
    // case so trace consumers can distinguish authenticated vs BYO traffic
    // via `has(key.public_id)`.
    if let Some(auth) = auth.as_ref() {
        inner_span.record("key.organization", auth.organization);
        inner_span.record("key.workspace", auth.workspace);
        inner_span.record("key.public_id", auth.api_key_public_id);
    }

    // ---- Request-body parsing (§6, §13) -----------------------------------
    // Run when a parser exists for the matched route AND the body parsed
    // upstream into a `Value`. Recorded onto the span before the cache
    // lookup so cache hits and misses emit the same request-side
    // attributes (`gen_ai.request.model`, sampling params, etc.). Sampling
    // parameters and `gen_ai.request.model` (body-extracted) always land
    // on the span; content fields (`gen_ai.input.messages`,
    // `gen_ai.system_instructions`, `gen_ai.tool.definitions`) gate on
    // `suppress_content` (computed at the top of this function), which folds
    // together `[observability.otlp.traces].capture_content = false` (global
    // opt-out) and the §10.1 per-request `nanogateway-otel-capture-content:
    // false` marker on `parts.extensions`. The global is one-way (it can
    // only suppress, never re-enable), so the OR matches the spec.
    let suppress_content =
        !state.observability.capture_content || is_content_suppressed_in(&parts.extensions);

    if suppress_content {
        inner_span.record("nanogateway.otel.content_suppressed", true);
    }
    // Per-attribute serialized-size cap. Read off the raw TOML field on
    // `AppState.config` (serde defaults it to
    // `nanogateway_config::DEFAULT_MAX_ATTRIBUTE_BYTES`, 4 MiB) and
    // threaded through every `report_fallible` /
    // `report_fallible_redact_blobs` call so the cap is configurable
    // without a process-global.
    let max_attribute_bytes = state.config.observability.otlp.traces.max_attribute_bytes;
    // Skip request-side parsing entirely when the body exceeds the configured
    // cap — bigger than the cap means the operator told us not to spend CPU
    // (and span attribute budget) parsing it. Set
    // `nanogateway.otel.request_body_dropped` so trace consumers can
    // distinguish "no parser for this route" from "body was too big to
    // record". Body forwarding to the upstream is unaffected; the
    // `DefaultBodyLimit` layer is what bounds inbound size.
    let request_body_over_cap = body.len() > state.observability.request_body_cap_bytes;
    if request_body_over_cap {
        inner_span.record("nanogateway.otel.request_body_dropped", true);
    }
    if !request_body_over_cap
        && let Some(idx) = matched_special_route_index
        && let Some(parsed) = parsed_body.as_ref()
    {
        let route = &provider.special_routes[idx];
        if has_request_parser(route) {
            let loose = parse_request_for(route, parts, parsed);
            record_request_parts(&inner_span, &loose, suppress_content, max_attribute_bytes);
        }
    }

    // ---- Cache lookup (pre-rate-limit, pre-credential-injection) ---------
    // The cache key hashes the *filtered* outbound headers + URL + body.
    // We compute it before credential injection so cache hits avoid the
    // AWS signing roundtrip entirely (SigV4 emits a per-request
    // `authorization` over a per-request timestamp, which would defeat
    // hit rate if it entered the key).
    //
    // Tenant identity must still enter the key for `dynamic::` sources.
    // `filter_proxy_headers` strips `nanogateway-dynamic-*` on the way to
    // `upstream_headers`, so without compensation two callers using
    // different dynamic secrets but the same request payload would
    // collide on one cache entry and read each other's response. We
    // compensate by re-inserting the resolved credential identity into a
    // clone of `upstream_headers` used *only* for key building:
    //
    // - `simple_inject` carries the post-resolution `(name, value)` the
    //   credential-injection block below will insert. Adding it here
    //   mirrors what the post-injection header map would look like
    //   without doing the actual injection yet. For env/file Simple
    //   sources the value is operator-wide (all callers share the same
    //   constant, no key-rate change); for `dynamic::` sources the value
    //   varies per tenant, which is exactly the discriminator we need.
    // - `pre_resolved_aws` is `Some` only for `Deferred` AWS credentials
    //   that just materialized from `nanogateway-dynamic-*` headers. We
    //   contribute the (non-secret) `access_key_id` under a synthetic
    //   header — different tenants get different AKs and thus different
    //   keys. Static/Sdk AWS credentials are operator-wide so
    //   `pre_resolved_aws` is `None` and nothing is added.
    //
    // In BYO-key mode the caller's inbound `authorization` /
    // `x-api-key` / `x-goog-api-key` / `api-key` already passes through
    // `filter_proxy_headers` into `upstream_headers` and into the key,
    // so BYO tenants stay separated without any extra work here.
    // SigV4-specific headers (`x-amz-date` and friends) are on the
    // cache-key denylist so the key stays stable across the timestamps
    // a signer would otherwise inject.
    let cache_kind = matched_special_route_index.map(|idx| provider.special_routes[idx].kind());
    // `build_key` runs only after `lookup`'s cheap eligibility checks pass.
    // In the default cache-off deployment this avoids hashing the request
    // body and sorting headers on every request — work that would otherwise
    // be wasted when the decision is `Skip`.
    let cache_decision = cache::lookup(state.cache.as_ref(), cache_kind, &parts.headers, || {
        let mut key_headers = upstream_headers.clone();
        for (header_name, header_value) in &simple_inject {
            if let Ok(name) = HeaderName::from_bytes(header_name.as_bytes())
                && let Ok(value) = header_value.parse()
            {
                key_headers.insert(name, value);
            }
        }
        // `pre_resolved_aws` is `Some` only when `materialize_dynamic`
        // walked at least one `Dynamic` field; the result is an
        // `Explicit` with every field already `Static`. We pull AK
        // (non-secret half) out of its `SecretString` wrapper and use
        // it as the tenant discriminator.
        if let Some(ResolvedAwsCredential::Explicit {
            access_key_id: DeferredAwsField::Static(ak),
            ..
        }) = pre_resolved_aws.as_ref()
            && let Ok(value) = ak.expose_secret().parse()
        {
            key_headers.insert(CACHE_KEY_AWS_AK_DISCRIMINATOR, value);
        }
        cache::build_key(method, &upstream_url, &key_headers, &body)
    })
    .await;

    // Cache hit: short-circuit *before* rate-limit pre-check and *before*
    // any credential / signing work. A hit doesn't burn upstream tokens, so
    // it can't debit `requests_per_X` or `tokens_per_X` buckets.
    if let CacheDecision::Hit(entry) = cache_decision {
        inner_span.record("nanogateway.cache.hit", true);
        // Cast to i64 — without it `u16` lands as a string attribute, not numeric.
        inner_span.record("http.response.status_code", entry.status as i64);
        return Ok(SendOutcome::Cached(cache::response_from_hit(entry)));
    }

    let cache_state = match cache_decision {
        CacheDecision::Miss {
            key,
            should_store: true,
        } => AttemptCacheState::Eligible { key },
        CacheDecision::Miss {
            should_store: false,
            ..
        }
        | CacheDecision::Error
        | CacheDecision::Skip => AttemptCacheState::NotCacheable,
        // `Hit` is handled by the `if let` above; the matcher is
        // exhaustive so a new `CacheDecision` variant would force a
        // compile error here. Falling back to `NotCacheable` keeps the
        // workspace's `panic`/`unreachable` lints happy.
        CacheDecision::Hit(_) => AttemptCacheState::NotCacheable,
    };

    // Rate-limit pre-check — atomic consume across every matching
    // `requests_per_X` bucket plus a balance check on every matching
    // `tokens_per_X` bucket. On failure the request short-circuits with
    // 429/503; on success the returned ticket flows through to the
    // post-flight `post_consume` task in `commit_attempt` (or, when
    // there's no parser, to the standalone debit task that fires
    // `post_consume(None)` to emit the no-usage skip metric).
    //
    // Centralizing this here (rather than in each handler) means each
    // leg of a future fallback/routing chain naturally gets its own
    // pre-check when the strategy executor calls `send_attempt` per
    // attempt. Each kind of request constructs its own `Target` here so
    // future kinds (MCP tools, embeddings) drop in without re-plumbing
    // `pre_check`'s signature.
    let rate_limit_target = Target::Llm {
        provider: provider_name.to_owned(),
        model: model.clone(),
    };
    let rate_limit_ticket =
        rate_limiting::pre_check(state.rate_limit.clone(), auth, &rate_limit_target)
            .await
            .map_err(NanogatewayError::from)?;

    // Inject credentials (insert overrides any matching downstream header).
    // The dynamic-header validation for Simple and AWS credentials already ran
    // *before* `pre_check` above, so missing/invalid dynamic headers can no
    // longer reach this block — `simple_inject` holds the already-validated
    // `(name, value)` pairs to insert (empty for a credential-less or
    // `type = "none"` provider), and `pre_resolved_aws` carries the
    // materialized `Static` credential for `Deferred` AWS configs (or `None`
    // for `Static`/`Sdk` configs that need no materialization).
    //
    // SDK-exclusivity validation guarantees the AWS and GCP arms are mutually
    // exclusive with each other and with any `simple_inject` entries, so the
    // order in which the three are applied is immaterial.
    for (header_name, header_value) in &simple_inject {
        upstream_headers.insert(
            HeaderName::from_bytes(header_name.as_bytes())
                .map_err(|_| NanogatewayError::InvalidUpstreamHeader)?,
            header_value
                .parse()
                .map_err(|_| NanogatewayError::InvalidUpstreamHeader)?,
        );
    }
    if let Some(aws_credential) = aws_credential {
        // `pre_resolved_aws` is `Some` only when the underlying credential was
        // `Deferred` and was successfully materialized ahead of pre_check. For
        // `Static`/`Sdk` it's `None` and we use the borrowed reference directly.
        let aws_credential = pre_resolved_aws.as_ref().unwrap_or(aws_credential);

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
                    .map_err(|_| NanogatewayError::InvalidUpstreamHeader)?,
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
            NanogatewayError::AwsRegionUnresolved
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
            NanogatewayError::AwsSigningFailed
        })?;

        for (header_name, header_value) in &signed.headers {
            upstream_headers.insert(
                HeaderName::from_bytes(header_name.as_bytes())
                    .map_err(|_| NanogatewayError::InvalidUpstreamHeader)?,
                header_value
                    .parse()
                    .map_err(|_| NanogatewayError::InvalidUpstreamHeader)?,
            );
        }
    }
    if let Some(gcp_credential) = credentials.iter().find_map(|c| match c {
        ProviderCredential::Gcp(gcp) => Some(gcp),
        _ => None,
    }) {
        let headers = nanogateway_gcp::prepare_headers(gcp_credential)
            .await
            .map_err(|e| {
                tracing::error!("GCP auth failed: {e}");
                NanogatewayError::GcpAuthFailed
            })?;
        for (header_name, header_value) in &headers {
            upstream_headers.insert(
                HeaderName::from_bytes(header_name.as_bytes())
                    .map_err(|_| NanogatewayError::InvalidUpstreamHeader)?,
                header_value
                    .parse()
                    .map_err(|_| NanogatewayError::InvalidUpstreamHeader)?,
            );
        }
    }

    // Inject this span's OTel context as the outbound `traceparent`. When
    // OTel is disabled the propagator is unregistered and this is a no-op
    // (§9). When enabled, the upstream provider — if also OTel-instrumented —
    // sees nanogateway as its parent.
    inject_traceparent(&inner_span, &mut upstream_headers);

    // Outbound safety net: belt-and-suspenders check that no TensorZero
    // gateway key (`sk-t0-…`) is about to be forwarded in a sensitive auth
    // header. The auth middleware should have rejected an inbound request
    // with a gateway key in `Authorization` (when authed via the side
    // header), and `strip_auth_headers_for` should have removed any inbound
    // copy when injecting a configured credential. If a key gets here
    // anyway, something is broken — refuse the request loudly rather than
    // leak the key upstream.
    reject_outbound_gateway_key_leak(&upstream_headers)?;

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
            SendError::Network(e.to_string())
        })?;

    let status = upstream_resp.status();
    // Cast to i64 — without it `u16` lands as a string attribute, not numeric.
    inner_span.record("http.response.status_code", status.as_u16() as i64);
    if status.is_server_error() {
        inner_span.record("otel.status_code", "ERROR");
        inner_span.record("error.type", status.as_str());
    }
    let resp_headers = upstream_resp.headers().clone();

    Ok(SendOutcome::Live(Box::new(UpstreamAttempt {
        status,
        upstream_resp,
        inner_span,
        resp_headers,
        provider_name: provider_name.to_owned(),
        matched_special_route_index,
        rate_limit_ticket,
        suppress_content,
        cache_state,
        translation,
    })))
}

/// Phase 2 — given an [`UpstreamAttempt`], set up the response-body tee +
/// spawn the post-flight rate-limit / parse task and return the axum
/// `Response` to forward to the client.
///
/// Re-looks up `provider` by name from `state.config.providers`. This
/// can only fail if the provider vanished between phase 1 and phase 2,
/// which can't actually happen because `AppState` is built once at
/// startup and never mutated — but we degrade to a 500 rather than
/// panic.
pub async fn commit_attempt(
    state: &Arc<AppState>,
    attempt: UpstreamAttempt,
) -> Result<axum::response::Response, NanogatewayError> {
    let UpstreamAttempt {
        status,
        upstream_resp,
        inner_span,
        resp_headers,
        provider_name,
        matched_special_route_index,
        rate_limit_ticket,
        suppress_content,
        cache_state,
        translation,
    } = attempt;

    // Translator response-side dispatch.
    //
    // The current registry only registers Identity, so any translator
    // present here returns `true` from `is_identity()` and the hot path
    // below runs unchanged. The non-Identity branch is a SAFETY NET —
    // unreachable today, but returning 501 keeps the gateway up if a
    // future PR lands a real translator in
    // `nanogateway_translate::resolve` without finishing the response-side
    // dispatch here.
    //
    // Whichever PR adds the first non-Identity translator must REPLACE
    // this `return` with the real response-side dispatch:
    //
    //   1. Sniff `resp_headers` Content-Type using the same logic as the
    //      OTel parser dispatch below (`text/event-stream` plus the
    //      explicit streaming-route variants for Vertex
    //      `streamGenerateContent` and Bedrock `converse-stream`).
    //   2. For JSON: buffer `upstream_resp` to bytes, call
    //      `translator.translate_json_response(&ctx, status, &resp_headers, &bytes)`,
    //      build the axum response from the returned
    //      `TranslatedJsonResponse`.
    //   3. For SSE: build `translator.streaming_response_transducer(...)`
    //      and pipe `upstream_resp.bytes_stream()` through its
    //      `feed`/`finish` into the existing tee + client-side response.
    //   4. Move the tee (§7 below): cache-store and OTel parse need to
    //      see the *upstream* (`kind_out`) bytes, so they happen *before*
    //      translation. A follow-up will introduce a
    //      `SendOutcome::CachedUpstream` variant for the same reason —
    //      cache hits and misses must share one translation path.
    if let Some(translation) = &translation
        && !translation.translator.is_identity()
    {
        return Err(NanogatewayError::TranslatorNotImplemented {
            kind_in: translation.kind_in,
            kind_out: translation.kind_out,
        });
    }

    let Some(provider) = state.config.providers.get(provider_name.as_str()) else {
        return Err(NanogatewayError::ResponseBuildFailed);
    };

    // ---- Response-body tee (§7) -------------------------------------------
    // Wrap the upstream stream so each chunk forwards to the client AND
    // accumulates into a buffer (capped per
    // `[observability.otlp.traces].response_body_cap_bytes`, default 4 MiB).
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
    // Routes where the route variant is the authoritative streaming
    // signal (the Content-Type sniff alone would misclassify them):
    //
    // - Vertex / AI Studio `:streamGenerateContent` — ships as either
    //   SSE (`text/event-stream`, with `?alt=sse`) or a JSON array
    //   (`application/json`, the default). The JSON-array variant
    //   would otherwise route through the non-streaming parser.
    // - AWS Bedrock `converse-stream` — ships as binary frames
    //   (`application/vnd.amazon.eventstream`), not SSE. The
    //   Content-Type sniff for `text/event-stream` never matches.
    let is_explicit_streaming_route = matches!(
        matched_route,
        Some(
            nanogateway_config::SpecialRoute::GcpVertexV1ModelsStreamGenerateContent { .. }
                | nanogateway_config::SpecialRoute::GoogleV1betaModelsStreamGenerateContent { .. }
                | nanogateway_config::SpecialRoute::AwsBedrockConverseStream { .. }
        )
    );
    let response_parser = matched_route.and_then(|route| {
        if is_event_stream || is_explicit_streaming_route {
            streaming_response_parser_for(route)
        } else {
            response_parser_for(route)
        }
    });

    // Tee the response body whenever EITHER the OTel parser will consume it
    // OR the inference cache wants to capture it for later replay. The
    // existing `record_captured_response` path stays unchanged; the spawned
    // task additionally `store`s the captured bytes into the cache when the
    // response is 2XX-clean and the request entered `commit_attempt` with
    // `cache_state = Eligible`.
    let cache_key_for_store = match &cache_state {
        AttemptCacheState::Eligible { key } => Some(key.clone()),
        AttemptCacheState::NotCacheable => None,
    };
    let cache_runtime = state.cache.clone();
    let cached_resp_headers = resp_headers.clone();
    let needs_tee = response_parser.is_some() || cache_key_for_store.is_some();
    // Resolve the per-attribute cap up front so we can move it into the
    // spawned parse-and-record task without holding a reference to
    // `state` (which would extend its borrow across the `tokio::spawn`).
    // serde defaults the TOML field to
    // `nanogateway_config::DEFAULT_MAX_ATTRIBUTE_BYTES` (4 MiB).
    let max_attribute_bytes = state.config.observability.otlp.traces.max_attribute_bytes;

    let response_body = if needs_tee {
        let (forwarded, captured_rx) = tee_stream(resp_body, RESPONSE_CAPTURE_BUFFER_BYTES);
        // Snapshot the OTel response cap before the spawn captures
        // everything else by move — the spawned task can't reach back
        // through `state` once `commit_attempt` returns.
        let otel_response_body_cap_bytes = state.observability.response_body_cap_bytes;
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
                    // Cache write happens *before* `record_captured_response`
                    // moves `captured`. The cache gates on the tee
                    // buffer cap only — the operator-configurable OTel
                    // cap is a telemetry knob, not a cacheability one,
                    // so a 64-byte OTel cap doesn't disable the cache
                    // for a 1 KiB response. Streaming SSE works here too
                    // — `tee_stream` accumulates every chunk and we
                    // replay the same bytes on a hit, which the client
                    // can re-stream verbatim.
                    if let Some(key) = cache_key_for_store
                        && status.is_success()
                        && !captured.was_dropped()
                        && !captured.client_disconnected()
                        && captured.upstream_error().is_none()
                    {
                        let entry = CacheEntry {
                            status: status.as_u16(),
                            headers: cache_entry_headers(&cached_resp_headers),
                            body: captured.bytes().to_vec(),
                        };
                        cache::store(cache_runtime.clone(), key, entry).await;
                    }
                    let usage = record_captured_response(
                        &parse_span,
                        captured,
                        response_parser,
                        suppress_content,
                        max_attribute_bytes,
                        otel_response_body_cap_bytes,
                    );
                    rate_limiting::post_consume(rate_limit_ticket, usage).await;
                }
                // Sender dropped without firing is unreachable —
                // TeeStream::Drop fires unconditionally. If it
                // happens, leave the span as-is.
            }
            .instrument(inner_span.clone()),
        );
        Body::from_stream(forwarded)
    } else {
        // No response parser AND not cacheable → we can't extract token
        // usage and we won't populate the cache. Surface any
        // tokens_per_X reservation via `post_consume`'s skipped-no-usage
        // metric + warn (a no-op when the ticket has no token borrows,
        // so requests-only rules stay silent). Without this the ticket
        // falls out of scope and the bucket is never debited.
        tokio::spawn(
            async move {
                rate_limiting::post_consume(rate_limit_ticket, None).await;
            }
            .instrument(inner_span.clone()),
        );
        Body::from_stream(resp_body)
    };

    let filtered_resp_headers =
        filter_proxy_headers(&resp_headers, &[], FilterDirection::UpstreamToClient);
    let mut response = axum::response::Response::builder().status(status);
    for (name, value) in &filtered_resp_headers {
        response = response.header(name, value);
    }
    response
        .body(response_body)
        .map_err(|_| NanogatewayError::ResponseBuildFailed)
}

/// Filter and serialize the upstream response headers into the
/// `Vec<(String, Vec<u8>)>` shape that [`CacheEntry`] uses. Strips
/// hop-by-hop headers and any header whose value would not round-trip
/// through the cache safely (multi-byte / non-UTF8 values are preserved
/// as bytes).
fn cache_entry_headers(headers: &HeaderMap) -> Vec<(String, Vec<u8>)> {
    let filtered = filter_proxy_headers(headers, &[], FilterDirection::UpstreamToClient);
    let mut out = Vec::with_capacity(filtered.len());
    for (name, value) in &filtered {
        out.push((name.as_str().to_owned(), value.as_bytes().to_vec()));
    }
    out
}

/// Derive `server.port` for the inner CLIENT span: the explicit port if the
/// hostname carries one (e.g. `localhost:3000`, `[::1]:8080`), else the
/// scheme default. Bracketed-IPv6 parsing is delegated to
/// [`parse_server_port`] so that `[::1]:8080` yields `8080` rather than
/// falling back to the scheme default.
fn port_for(scheme: &str, hostname: &str) -> u16 {
    parse_server_port(hostname).unwrap_or(if scheme == "https" { 443 } else { 80 })
}

/// Drain an [`UpstreamAttempt`] into a [`RequestEntry`] for inclusion in
/// the gateway's upstream-failure envelope. Buffers up to
/// [`ENVELOPE_BODY_CAP_BYTES`] of the response body under a hard
/// [`ENVELOPE_DRAIN_TIMEOUT`] ceiling (truncation appends a marker so
/// callers can tell the body was cut), filters sensitive headers, and
/// spawns the post-flight rate-limit settler so the per-request bucket
/// debit isn't lost just because we didn't commit the response to the
/// client.
///
/// Wired up by PRs 4–6; PR 3 adds the helper so callers can pull it in
/// without further infrastructure churn.
pub async fn drain_attempt_into_entry(
    _state: &Arc<AppState>,
    attempt: UpstreamAttempt,
) -> RequestEntry {
    let UpstreamAttempt {
        status,
        upstream_resp,
        inner_span,
        resp_headers,
        provider_name,
        matched_special_route_index: _,
        rate_limit_ticket,
        // The envelope path doesn't run the parse-and-record machinery
        // (no response parser is invoked on the captured body here), so
        // there's nothing to gate on `suppress_content` — drop it.
        suppress_content: _,
        // Non-2xx upstream responses don't get cached, so we can drop
        // the cache state here — even if it was `Eligible`, the
        // commit-time gate would have refused the write.
        cache_state: _,
        // The envelope path drains the upstream bytes directly into a
        // `RequestEntry` for the `UpstreamEnvelope` error variant — no
        // translation runs on non-2xx upstreams, so drop the handle.
        translation: _,
    } = attempt;

    let response_headers = response_headers_for_envelope(&resp_headers);

    let mut stream = upstream_resp.bytes_stream();
    let mut buf: Vec<u8> = Vec::new();
    let drain = async {
        let mut capped = false;
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(bytes) => {
                    let remaining = ENVELOPE_BODY_CAP_BYTES.saturating_sub(buf.len());
                    if remaining == 0 {
                        capped = true;
                        break;
                    }
                    let take = bytes.len().min(remaining);
                    buf.extend_from_slice(&bytes[..take]);
                    if buf.len() >= ENVELOPE_BODY_CAP_BYTES {
                        capped = true;
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        capped
    };
    let (timed_out, capped) = match tokio::time::timeout(ENVELOPE_DRAIN_TIMEOUT, drain).await {
        Ok(capped) => (false, capped),
        Err(_) => (true, false),
    };
    let mut response_body = String::from_utf8_lossy(&buf).into_owned();
    if timed_out {
        response_body.push_str("...[truncated: read timeout]");
    } else if capped {
        response_body.push_str("...[truncated: body cap]");
    }

    // Settle the rate-limit ticket. Mirrors `commit_attempt`'s no-parser
    // branch: the per-request bucket debit is already done in phase 1's
    // `pre_check`; this step emits the skipped-no-usage metric so the
    // bucket state is consistent across success/failure paths.
    tokio::spawn(
        async move {
            rate_limiting::post_consume(rate_limit_ticket, None).await;
        }
        .instrument(inner_span.clone()),
    );

    RequestEntry {
        provider: provider_name,
        status_code: Some(status.as_u16()),
        response_headers,
        response_body,
    }
}

/// Lower-cased header names whose values are dropped before embedding the
/// upstream response headers into an [`UpstreamEnvelope`]. Cookies can
/// carry session secrets if a misconfigured upstream forwards them; the
/// envelope is logged on the error path, so dropping them here is the
/// safest default.
const ENVELOPE_HEADER_REDACT: &[&str] = &["set-cookie", "set-cookie2"];

/// Convert an upstream `HeaderMap` into the `Vec<(name, value)>` shape the
/// envelope serializes. Drops the redact set; renders non-ASCII header
/// values as the empty string (lossy `to_str().unwrap_or("")`).
fn response_headers_for_envelope(headers: &HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .filter(|(name, _)| {
            let n = name.as_str();
            !ENVELOPE_HEADER_REDACT
                .iter()
                .any(|skip| skip.eq_ignore_ascii_case(n))
        })
        .map(|(name, value)| {
            (
                name.as_str().to_owned(),
                value.to_str().unwrap_or("").to_owned(),
            )
        })
        .collect()
}

/// Drain the tee's captured body onto the inner CLIENT span. Records the
/// disconnect / over-cap markers regardless of parsing outcome; runs the
/// supplied parser when present; gates content writes on `suppress_content`
/// (the §10.1 capture-content decision the dispatch handler resolved from
/// the gateway-wide default + inbound header, threaded through
/// `UpstreamAttempt`).
///
/// `max_attribute_bytes` is the per-attribute serialized-size cap resolved
/// from `[observability.otlp.traces].max_attribute_bytes` and threaded in
/// from `commit_attempt`.
///
/// `otel_response_body_cap_bytes` is the OTel-side cap from
/// `[observability.otlp.traces].response_body_cap_bytes`; a captured body
/// longer than this is treated equivalently to the tee buffer overflowing
/// — `nanogateway.otel.body_dropped` lands on the span and the parse is
/// skipped. The tee buffer's own cap
/// ([`RESPONSE_CAPTURE_BUFFER_BYTES`]) is the hard ceiling that always
/// dominates this one.
fn record_captured_response(
    span: &tracing::Span,
    captured: CapturedBody,
    parser: Option<ResponseParser>,
    suppress_content: bool,
    max_attribute_bytes: usize,
    otel_response_body_cap_bytes: usize,
) -> Option<ResponseTokenUsage> {
    // The OTel cap is an upper bound on what we'll *parse* — the tee may
    // have happily buffered the whole response for the cache to use, but
    // if it's over the operator's OTel budget we drop the parse and tag
    // the span the same way as a true tee overflow.
    let otel_body_dropped =
        captured.was_dropped() || captured.bytes().len() > otel_response_body_cap_bytes;
    // Record both lifecycle markers up front: over-cap and client-
    // disconnect aren't mutually exclusive (the tee can hit cap *and* be
    // dropped before end-of-stream), so the disconnect signal must
    // survive even when we skip the parse path due to body_dropped.
    if otel_body_dropped {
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

    if otel_body_dropped {
        // Don't attempt to parse — buffer is empty (tee cap) or over
        // the OTel cap (we deliberately skipped accumulating).
        return None;
    }

    let parser = parser?;
    let bytes = captured.bytes();
    if bytes.is_empty() {
        return None;
    }

    let loose = parser(bytes);
    record_response_parts(span, &loose, suppress_content, max_attribute_bytes);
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
/// content fields land unconditionally; content fields gate on
/// `suppress_content` (§10.1). `max_attribute_bytes` caps the serialized
/// per-attribute size — see
/// [`nanogateway_otel::report::report_fallible`].
fn record_response_parts(
    span: &tracing::Span,
    loose: &nanogateway_otel::Loose<nanogateway_otel::ResponseParts>,
    suppress_content: bool,
    max_attribute_bytes: usize,
) {
    // `gen_ai.response.model` and `gen_ai.usage.input_tokens` are present on
    // every variant — pull them through the common accessors so we don't
    // repeat the calls inside each arm. `output_tokens` and the prompt-cache
    // fields (`cache_creation.input_tokens`, `cache_read.input_tokens`) are
    // chat-only (embeddings has no generation phase, no prompt cache) and
    // emitted in that arm.
    report_fallible(
        span,
        "gen_ai.response.model",
        loose.value.response_model(),
        max_attribute_bytes,
    );
    let usage = loose.value.usage();
    report_fallible(
        span,
        "gen_ai.usage.input_tokens",
        &usage.input,
        max_attribute_bytes,
    );

    let any_value_set = match &loose.value {
        nanogateway_otel::ResponseParts::ChatCompletion(parts) => {
            report_fallible(
                span,
                "gen_ai.response.id",
                &parts.response_id,
                max_attribute_bytes,
            );
            report_fallible(
                span,
                "gen_ai.response.finish_reasons",
                &parts.finish_reasons,
                max_attribute_bytes,
            );
            report_fallible(
                span,
                "gen_ai.usage.output_tokens",
                &parts.usage.output,
                max_attribute_bytes,
            );
            report_fallible(
                span,
                "gen_ai.usage.cache_read.input_tokens",
                &parts.usage.cache_read,
                max_attribute_bytes,
            );
            report_fallible(
                span,
                "gen_ai.usage.cache_creation.input_tokens",
                &parts.usage.cache_creation,
                max_attribute_bytes,
            );
            report_fallible(
                span,
                "gen_ai.usage.reasoning.output_tokens",
                &parts.usage.reasoning,
                max_attribute_bytes,
            );

            // Content field — gated on the §10.1 opt-out decision. Blob
            // payloads are redacted (see request-side comment).
            if !suppress_content {
                report_fallible_redact_blobs(
                    span,
                    "gen_ai.output.messages",
                    &parts.messages,
                    max_attribute_bytes,
                );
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
/// `gen_ai.tool.definitions`) are gated on `suppress_content` (§10.1
/// capture-content opt-out, sourced from the request's extensions). Parse
/// failures get summarized in `nanogateway.otel.request_parse_status` /
/// `nanogateway.otel.request_parse_error_kind`, and a structured payload
/// with lazily-attached field names lands in
/// `nanogateway.otel.request_parse_errors`.
fn record_request_parts(
    span: &tracing::Span,
    loose: &nanogateway_otel::Loose<nanogateway_otel::RequestParts>,
    suppress_content: bool,
    max_attribute_bytes: usize,
) {
    // `gen_ai.request.model` is present on every variant — record it through
    // the common accessor so we don't have to repeat the call inside each arm.
    // Body-extracted model wins over the URL-extracted model recorded earlier:
    // for OpenAI/Anthropic the model is in the body, never in the URL.
    report_fallible(
        span,
        "gen_ai.request.model",
        loose.value.model(),
        max_attribute_bytes,
    );

    let any_value_set = match &loose.value {
        nanogateway_otel::RequestParts::ChatCompletion(parts) => {
            // Header-sourced conversation id (Anthropic's
            // `X-Claude-Code-Session-Id`). `Fallible` because the header
            // value can fail UTF-8 conversion.
            report_fallible(
                span,
                "gen_ai.conversation.id",
                &parts.conversation_id,
                max_attribute_bytes,
            );
            report_fallible(
                span,
                "gen_ai.request.temperature",
                &parts.sampling.temperature,
                max_attribute_bytes,
            );
            report_fallible(
                span,
                "gen_ai.request.top_p",
                &parts.sampling.top_p,
                max_attribute_bytes,
            );
            report_fallible(
                span,
                "gen_ai.request.top_k",
                &parts.sampling.top_k,
                max_attribute_bytes,
            );
            report_fallible(
                span,
                "gen_ai.request.max_tokens",
                &parts.sampling.max_tokens,
                max_attribute_bytes,
            );
            report_fallible(
                span,
                "gen_ai.request.frequency_penalty",
                &parts.sampling.frequency_penalty,
                max_attribute_bytes,
            );
            report_fallible(
                span,
                "gen_ai.request.presence_penalty",
                &parts.sampling.presence_penalty,
                max_attribute_bytes,
            );
            report_fallible(
                span,
                "gen_ai.request.stream",
                &parts.stream,
                max_attribute_bytes,
            );
            report_fallible(
                span,
                "gen_ai.request.seed",
                &parts.seed,
                max_attribute_bytes,
            );
            // OTel attribute values can be string arrays — JSON-encode for now;
            // PR 12's e2e harness will assert the shape arrives intact.
            report_fallible(
                span,
                "gen_ai.request.stop_sequences",
                &parts.stop_sequences,
                max_attribute_bytes,
            );
            report_fallible(
                span,
                "gen_ai.request.choice.count",
                &parts.choice_count,
                max_attribute_bytes,
            );
            report_fallible(
                span,
                "gen_ai.output.type",
                &parts.output_type,
                max_attribute_bytes,
            );

            // Content fields — gated on the §10.1 opt-out decision.
            // Blob payloads (base64 image / audio / video) are stripped
            // from `gen_ai.input.messages` / `gen_ai.system_instructions`
            // before recording so multimodal inputs don't bloat (or leak
            // raw bytes into) the OTel export. See `redact_blob_content`.
            if !suppress_content {
                report_fallible_redact_blobs(
                    span,
                    "gen_ai.input.messages",
                    &parts.messages,
                    max_attribute_bytes,
                );
                report_fallible_redact_blobs(
                    span,
                    "gen_ai.system_instructions",
                    &parts.system_instructions,
                    max_attribute_bytes,
                );
                report_fallible(
                    span,
                    "gen_ai.tool.definitions",
                    &parts.tool_definitions,
                    max_attribute_bytes,
                );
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
                max_attribute_bytes,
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

// `credential_header` lives in `nanogateway-config::credential` next to
// the types it operates on (`ResolvedCredentialKind`, `CredentialResolution`).
// Re-exported here under a clearer call-site alias.

/// The set of inbound auth headers to strip before forwarding upstream.
///
/// Returns the full [`SENSITIVE_AUTH_HEADERS`] set when the gateway has a
/// real credential to inject: the inbound copy would be overwritten by the
/// injection anyway, and stripping first ensures a legacy gateway bearer
/// (`Authorization: Bearer sk-t0-…`) can't slip past credential injection
/// when the configured credential targets a different header (e.g.
/// `x-api-key`).
///
/// BYO-key carve-out: when the provider injects no credential at all —
/// empty set, or every entry a `type = "none"` no-op — returns an empty
/// slice so the client's own auth headers pass through. This is what
/// makes BYO mode work (local LLMs, OpenRouter-style BYO key, OAuth
/// pass-through) regardless of `auth.required`.
///
/// The decision does not depend on `auth.required`: the gateway-issued
/// bearer (if any) reaches this function via the request headers but is
/// authenticated and consumed by the auth middleware upstream of this
/// strip; the only role this function plays in leak protection is keeping
/// gateway-injected credentials from being shadowed by inbound copies.
/// The `sk-t0-` outbound safety net in [`reject_outbound_gateway_key_leak`]
/// is the load-bearing defense against accidentally forwarding a gateway
/// key in a BYO pass-through.
pub(crate) fn strip_auth_headers_for(
    credentials: &[ProviderCredential],
) -> &'static [&'static str] {
    let no_credential = credentials
        .iter()
        .all(|c| matches!(c, ProviderCredential::Simple(ResolvedCredentialKind::None)));
    if no_credential {
        &[]
    } else {
        SENSITIVE_AUTH_HEADERS
    }
}

/// Outbound safety net: refuse to forward an outbound request whose
/// sensitive auth headers carry a TensorZero gateway key (`sk-t0-…`).
///
/// Belt-and-suspenders for the inbound foot-gun check in
/// `tensorzero-auth` middleware: if a `sk-t0-` value ever reaches the
/// final outbound `HeaderMap`, it means either (a) middleware was bypassed,
/// (b) the strip/inject logic is wrong, or (c) we shipped a new sensitive
/// header without wiring it through. All three are bugs worth surfacing
/// loudly rather than letting the gateway key leak to the upstream.
///
/// Iterates `get_all` for each sensitive header rather than `get`: in BYO
/// pass-through mode `filter_proxy_headers` preserves duplicate inbound
/// values via `append`, so a client could send (say) two `x-api-key`
/// values where only the second is `sk-t0-…`. `get` would inspect only
/// the first and miss the leak; `get_all` covers every value.
pub(crate) fn reject_outbound_gateway_key_leak(
    headers: &HeaderMap,
) -> Result<(), NanogatewayError> {
    for header in SENSITIVE_AUTH_HEADERS {
        for value in headers.get_all(*header) {
            let Ok(value_str) = value.to_str() else {
                continue;
            };
            let bearer = value_str.strip_prefix("Bearer ").unwrap_or(value_str);
            if bearer.starts_with(tensorzero_auth::key::KEY_PREFIX) {
                tracing::error!(
                    header = %header,
                    "outbound request would have carried a TensorZero gateway key in a sensitive \
                     auth header; refusing to forward. This indicates a bug in the auth middleware \
                     or strip logic — the inbound check in `tensorzero-auth` should have rejected \
                     this request, and `strip_auth_headers_for` should have removed the header \
                     when injecting a configured credential."
                );
                return Err(NanogatewayError::GatewayKeyLeak {
                    header: (*header).to_owned(),
                });
            }
        }
    }
    Ok(())
}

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
    // Inbound-only gateway control header (see `crate::cache::DISABLE_HEADER`).
    // Stripped here so a bypass request never advertises the gateway's
    // control-plane intent to the provider; some upstreams reject unknown
    // headers.
    "nanogateway-disable-caching",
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
pub(crate) const SENSITIVE_AUTH_HEADERS: &[&str] = &[
    "authorization",  // OpenAI, OpenRouter, AWS SigV4, GCP
    "x-api-key",      // Anthropic
    "x-goog-api-key", // Google AI Studio / Gemini
    "api-key",        // Azure OpenAI
];

/// Filter direction: request (inbound → upstream) or response (upstream →
/// client). Only the request direction strips `nanogateway-dynamic-*`
/// headers — upstreams don't emit that prefix, but filtering it on the
/// response path would silently drop any legitimate upstream header that
/// happens to share the prefix.
#[derive(Copy, Clone, Eq, PartialEq)]
pub(crate) enum FilterDirection {
    InboundToUpstream,
    UpstreamToClient,
}

/// Filters headers for proxying: removes hop-by-hop headers (RFC 7230 §6.1),
/// `host`, `content-length`, and any headers listed in the `Connection` header.
///
/// `strip_auth_headers` lists header names (lowercase) to additionally remove —
/// typically [`SENSITIVE_AUTH_HEADERS`], or empty in BYO-key mode.
/// See [`strip_auth_headers_for`].
///
/// `direction` scopes the `nanogateway-dynamic-*` strip to the inbound→upstream
/// direction so client-supplied dynamic-credential headers never leak to
/// upstream, while legitimate upstream response headers sharing the prefix
/// aren't dropped on the return path.
pub(crate) fn filter_proxy_headers(
    headers: &HeaderMap,
    strip_auth_headers: &[&str],
    direction: FilterDirection,
) -> HeaderMap {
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
        // `nanogateway-dynamic-*` headers carry per-request secrets *to*
        // the gateway and must never leak *through* on the request path.
        // `HeaderName::as_str()` is always lowercase per the `http` crate
        // invariant, so a plain `starts_with` is sufficient.
        let is_dynamic_credential = direction == FilterDirection::InboundToUpstream
            && name_str.starts_with(DYNAMIC_HEADER_PREFIX);
        let skip = PROXY_SKIP_HEADERS.contains(&name_str)
            || strip_auth_headers
                .iter()
                .any(|h| h.eq_ignore_ascii_case(name_str))
            || connection_headers.iter().any(|h| h == name_str)
            || is_dynamic_credential;
        if !skip && let Ok(n) = HeaderName::from_bytes(name_str.as_bytes()) {
            filtered.append(n, value.clone());
        }
    }
    filtered
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;
    use secrecy::SecretString;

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
        let filtered = filter_proxy_headers(
            &headers,
            SENSITIVE_AUTH_HEADERS,
            FilterDirection::InboundToUpstream,
        );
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
        let filtered = filter_proxy_headers(
            &headers,
            SENSITIVE_AUTH_HEADERS,
            FilterDirection::InboundToUpstream,
        );
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered.get("content-type").unwrap(), "application/json");
    }

    #[test]
    fn test_filter_proxy_headers_strips_all_sensitive_auth_headers() {
        let headers = header_map(&[
            ("authorization", "Bearer sk-t0-secret"),
            ("x-api-key", "sk-anthropic-secret"),
            ("x-goog-api-key", "AIzaSy-google-secret"),
            ("api-key", "azure-secret"),
            ("content-type", "application/json"),
        ]);
        let filtered = filter_proxy_headers(
            &headers,
            SENSITIVE_AUTH_HEADERS,
            FilterDirection::InboundToUpstream,
        );
        assert!(filtered.get("authorization").is_none());
        assert!(filtered.get("x-api-key").is_none());
        assert!(filtered.get("x-goog-api-key").is_none());
        assert!(filtered.get("api-key").is_none());
        assert_eq!(filtered.get("content-type").unwrap(), "application/json");
    }

    #[test]
    fn test_filter_proxy_headers_strip_set_is_case_insensitive() {
        let headers = header_map(&[
            ("X-API-KEY", "leak-me-not"),
            ("Authorization", "Bearer leak-me-not"),
        ]);
        let filtered = filter_proxy_headers(
            &headers,
            &["AUTHORIZATION", "x-API-key"],
            FilterDirection::InboundToUpstream,
        );
        assert!(filtered.get("authorization").is_none());
        assert!(filtered.get("x-api-key").is_none());
    }

    #[test]
    fn test_filter_proxy_headers_passes_auth_headers_when_strip_set_empty() {
        let headers = header_map(&[
            ("authorization", "Bearer client-key"),
            ("x-api-key", "client-anthropic-key"),
            ("content-type", "application/json"),
        ]);
        let filtered = filter_proxy_headers(&headers, &[], FilterDirection::InboundToUpstream);
        assert_eq!(filtered.get("authorization").unwrap(), "Bearer client-key");
        assert_eq!(filtered.get("x-api-key").unwrap(), "client-anthropic-key");
        assert_eq!(filtered.get("content-type").unwrap(), "application/json");
    }

    #[test]
    fn test_filter_proxy_headers_strips_cache_bypass_header() {
        let headers = header_map(&[
            ("nanogateway-disable-caching", "1"),
            ("content-type", "application/json"),
        ]);
        let filtered = filter_proxy_headers(
            &headers,
            SENSITIVE_AUTH_HEADERS,
            FilterDirection::InboundToUpstream,
        );
        // Inbound-only control header must not leak to the upstream provider.
        assert!(filtered.get("nanogateway-disable-caching").is_none());
        assert_eq!(filtered.get("content-type").unwrap(), "application/json");
    }

    #[test]
    fn test_filter_proxy_headers_strips_host_and_content_length() {
        let headers = header_map(&[
            ("host", "example.com"),
            ("content-length", "42"),
            ("accept", "*/*"),
        ]);
        let filtered = filter_proxy_headers(
            &headers,
            SENSITIVE_AUTH_HEADERS,
            FilterDirection::InboundToUpstream,
        );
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
        let filtered = filter_proxy_headers(
            &headers,
            SENSITIVE_AUTH_HEADERS,
            FilterDirection::InboundToUpstream,
        );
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
        let filtered = filter_proxy_headers(
            &headers,
            SENSITIVE_AUTH_HEADERS,
            FilterDirection::InboundToUpstream,
        );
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
        let filtered = filter_proxy_headers(
            &headers,
            SENSITIVE_AUTH_HEADERS,
            FilterDirection::InboundToUpstream,
        );
        assert!(filtered.get("connection").is_none());
        assert!(filtered.get("x-custom-hop").is_none());
        assert_eq!(filtered.get("x-other").unwrap(), "keep");
    }

    #[test]
    fn test_filter_proxy_headers_empty() {
        let headers = HeaderMap::new();
        let filtered = filter_proxy_headers(
            &headers,
            SENSITIVE_AUTH_HEADERS,
            FilterDirection::InboundToUpstream,
        );
        assert!(filtered.is_empty());
    }

    #[test]
    fn response_headers_for_envelope_drops_set_cookie_variants() {
        let headers = header_map(&[
            ("set-cookie", "session=abc; Path=/"),
            ("Set-Cookie", "tracker=xyz"),
            ("set-cookie2", "legacy=foo"),
            ("retry-after", "30"),
            ("content-type", "application/json"),
        ]);
        let pairs = response_headers_for_envelope(&headers);
        let names: Vec<&str> = pairs.iter().map(|(n, _)| n.as_str()).collect();
        assert!(
            !names.iter().any(|n| n.eq_ignore_ascii_case("set-cookie")),
            "set-cookie must be dropped",
        );
        assert!(
            !names.iter().any(|n| n.eq_ignore_ascii_case("set-cookie2")),
            "set-cookie2 must be dropped",
        );
        assert!(
            names.iter().any(|n| n.eq_ignore_ascii_case("retry-after")),
            "retry-after must pass through",
        );
        assert!(
            names.iter().any(|n| n.eq_ignore_ascii_case("content-type")),
            "content-type must pass through",
        );
    }

    #[test]
    fn response_headers_for_envelope_preserves_multi_valued_headers() {
        // Upstreams sometimes send the same header multiple times. The
        // envelope shape is an array of [name, value] pairs precisely so
        // multi-value headers (e.g. `via`, `vary`) survive without
        // collapsing into a single comma-joined value.
        let headers = header_map(&[
            ("via", "1.1 cache-a"),
            ("via", "1.1 cache-b"),
            ("x-trace", "deadbeef"),
        ]);
        let pairs = response_headers_for_envelope(&headers);
        let via_values: Vec<&str> = pairs
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case("via"))
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(via_values, vec!["1.1 cache-a", "1.1 cache-b"]);
    }

    #[test]
    fn network_request_entry_builds_null_status_envelope() {
        let entry = network_request_entry("openai", "dns lookup failed");
        assert_eq!(entry.provider, "openai");
        assert!(entry.status_code.is_none());
        assert!(entry.response_headers.is_empty());
        assert_eq!(entry.response_body, "dns lookup failed");
    }

    /// BYO carve-out: no credentials means the client's auth headers must
    /// pass through (local LLMs, OpenRouter-style BYO, OAuth pass-through).
    /// Holds regardless of `auth.required` — the strip decision depends on
    /// what the gateway will inject, not on how the caller authenticated.
    #[test]
    fn test_strip_auth_headers_for_byo_key_mode() {
        assert!(strip_auth_headers_for(&[]).is_empty());
        let none_creds = [ProviderCredential::Simple(ResolvedCredentialKind::None)];
        assert!(strip_auth_headers_for(&none_creds).is_empty());
    }

    /// A real credential forces the strip — the gateway will inject and we
    /// don't want inbound copies to shadow or duplicate it.
    #[test]
    fn test_strip_auth_headers_for_strips_when_credential_configured() {
        let creds = [ProviderCredential::Simple(ResolvedCredentialKind::Header {
            value: SecretString::from("secret"),
            header: "X-API-Key".to_owned(),
        })];
        assert_eq!(strip_auth_headers_for(&creds), SENSITIVE_AUTH_HEADERS);
    }

    /// BYO carve-out only applies when *every* entry is a no-op; a single
    /// real credential in the set forces the full strip.
    #[test]
    fn test_strip_auth_headers_for_strips_when_any_real_credential() {
        let creds = [
            ProviderCredential::Simple(ResolvedCredentialKind::None),
            ProviderCredential::Simple(ResolvedCredentialKind::Header {
                value: SecretString::from("secret"),
                header: "X-API-Key".to_owned(),
            }),
        ];
        assert_eq!(strip_auth_headers_for(&creds), SENSITIVE_AUTH_HEADERS);
    }

    /// Outbound safety net: a `sk-t0-…` value reaching the final outbound
    /// headers (in any `SENSITIVE_AUTH_HEADERS` slot) is refused. Covers
    /// both `Bearer`-prefixed (`Authorization`) and raw (`x-api-key`) forms.
    #[test]
    fn test_reject_outbound_gateway_key_leak_catches_bearer_form() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            HeaderValue::from_static(
                "Bearer sk-t0-123456789012-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            ),
        );
        let err = reject_outbound_gateway_key_leak(&headers).expect_err("should refuse to forward");
        assert!(matches!(err, NanogatewayError::GatewayKeyLeak { .. }));
    }

    #[test]
    fn test_reject_outbound_gateway_key_leak_catches_raw_form_in_x_api_key() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-api-key",
            HeaderValue::from_static(
                "sk-t0-123456789012-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            ),
        );
        let err = reject_outbound_gateway_key_leak(&headers).expect_err("should refuse to forward");
        assert!(matches!(err, NanogatewayError::GatewayKeyLeak { .. }));
    }

    #[test]
    fn test_reject_outbound_gateway_key_leak_allows_non_gateway_values() {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", HeaderValue::from_static("Bearer sk-other"));
        headers.insert("x-api-key", HeaderValue::from_static("sk-anthropic-key"));
        headers.insert("x-goog-api-key", HeaderValue::from_static("AIzaSy-real"));
        reject_outbound_gateway_key_leak(&headers).expect("non-gateway values must pass");
    }

    /// Empty header map and non-sensitive headers must not trip the check.
    #[test]
    fn test_reject_outbound_gateway_key_leak_ignores_unrelated_headers() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-custom",
            HeaderValue::from_static(
                "sk-t0-123456789012-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            ),
        );
        reject_outbound_gateway_key_leak(&headers).expect("unrelated header must not trip");
        reject_outbound_gateway_key_leak(&HeaderMap::new()).expect("empty map must pass");
    }

    /// Regression: in BYO pass-through mode `filter_proxy_headers`
    /// preserves duplicate sensitive-header values via `append`, so the
    /// safety net must inspect *every* value in a slot — not just the
    /// first one `get` would return. A benign first value followed by a
    /// gateway key would otherwise slip past the check.
    #[test]
    fn test_reject_outbound_gateway_key_leak_inspects_all_values_per_header() {
        let mut headers = HeaderMap::new();
        // First value is benign upstream credential; second carries the
        // gateway key. `get` would only see the first.
        headers.append("x-api-key", HeaderValue::from_static("real-anthropic-key"));
        headers.append(
            "x-api-key",
            HeaderValue::from_static(
                "sk-t0-123456789012-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            ),
        );
        let err = reject_outbound_gateway_key_leak(&headers).expect_err("should refuse to forward");
        assert!(matches!(err, NanogatewayError::GatewayKeyLeak { .. }));

        // Same shape for `Authorization`-with-Bearer.
        let mut headers = HeaderMap::new();
        headers.append(
            "authorization",
            HeaderValue::from_static("Bearer real-oauth-token"),
        );
        headers.append(
            "authorization",
            HeaderValue::from_static(
                "Bearer sk-t0-123456789012-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            ),
        );
        let err = reject_outbound_gateway_key_leak(&headers).expect_err("should refuse to forward");
        assert!(matches!(err, NanogatewayError::GatewayKeyLeak { .. }));
    }
}
