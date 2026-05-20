//! Strategy executor for `[routing]` entries.
//!
//! [`execute_routing_entry`] walks the strategy tree: a `Strategy::Request`
//! leaf runs one attempt through [`dispatch_resolved`]; a
//! `Strategy::Fallback` tries each target in order, accumulating retriable
//! errors and short-circuiting on the first committed response. When every
//! target ended in a *network* error (no upstream response at all), the
//! walker returns an aggregate 502 listing each attempt's
//! `{provider, model, kind, detail}`.
//!
//! Retriable classification covers network/connect/DNS/TLS failures
//! visible to `send_attempt` (phase 1) AND upstream HTTP 5xx / 429
//! returned before the response body has been committed to the client.
//! The two-phase upstream API exposes the status code on
//! [`UpstreamAttempt`] so the walker can decide whether to commit
//! ([`commit_attempt`]) or advance to the next target. To avoid hiding
//! the real upstream signal, a retriable status only becomes
//! `AttemptOutcome::Retriable` when there is a sibling target left to
//! try; the last (or only) target in a chain commits its upstream
//! response as-is so the client sees the actual status, headers, and
//! body. See `has_alternative` on [`dispatch_resolved`].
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

use axum::http::StatusCode;
use axum::response::IntoResponse;
use bytes::Bytes;
use http::HeaderMap;
use http::request::Parts;
use nanogateway_aws::region_from_sigv4_auth_header;
use nanogateway_config::{LiteralOrRegex, SpecialRouteKind, Strategy, is_allowed};
use tensorzero_auth::middleware::RequestApiKeyExtension;

use crate::error::{NanogatewayError, RequestEntry};
use crate::proxy::{AppState, ProviderCredential, UNAUTHENTICATED_WORKSPACE};
use crate::upstream::{
    ResolvedAttempt, SendError, commit_attempt, drain_attempt_into_entry, network_request_entry,
    send_attempt,
};

/// Inbound request context handed to the strategy executor. Bundles the
/// request data the executor needs to forward upstream plus the gateway-side
/// decisions already made by `gateway_handler` (matched schema kind, the
/// captured URL model-token byte range for URL-based schemas).
///
/// Passed by reference through the strategy walker so the fallback loop
/// can hand the same context to each child without cloning. The leaf
/// (`dispatch_resolved`) clones only the fields it needs to hand off to
/// `send_attempt` (the body bytes — Arc-backed and cheap — and, when the
/// schema requires a `model` rewrite, the parsed JSON body).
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
    /// captured for the model token within `uri.path()`. `None` for
    /// body-based schemas. Used by [`rewrite_url_model_in_path`] to splice
    /// the resolved model into the exact captured segment.
    pub url_model_range: Option<std::ops::Range<usize>>,
}

/// Outcome of a single upstream attempt.
///
/// - `Committed` — an HTTP response ready to forward to the client. This
///   covers normal responses (2xx/3xx/4xx), pre-send error responses, and
///   — when the caller said `has_alternative = false` — retriable upstream
///   statuses (5xx/429) that get committed as-is so the client sees the
///   real upstream signal instead of a synthetic 502.
/// - `Retriable` — a failure the fallback walker can advance past. Always
///   includes network/connect/DNS/TLS errors; also includes upstream
///   5xx/429 *only* when the caller said `has_alternative = true` (i.e.
///   there's a sibling target to try next).
/// - `Wrapped` — a `RequestEntry` ready to be embedded in an
///   `UpstreamEnvelope`. Produced when the caller asked for
///   `wrap_failures = true` (PR 4: gateway direct dispatch). Both
///   network errors and non-2xx upstream responses funnel into this
///   variant on the wrap path; PR 5 will collapse `Retriable` into
///   `Wrapped` once routing entries adopt the same envelope.
pub enum AttemptOutcome {
    Committed(axum::response::Response),
    Retriable(AttemptError),
    Wrapped(RequestEntry),
}

/// A retriable failure recorded against a single attempt. Carried in the
/// aggregate error response when all targets in a fallback chain fail.
#[derive(Debug, Clone)]
pub struct AttemptError {
    pub provider: String,
    pub model: String,
    pub kind: AttemptErrorKind,
}

#[derive(Debug, Clone)]
pub enum AttemptErrorKind {
    /// Network/connect/DNS/TLS error reaching the upstream.
    Network(String),
    /// Upstream returned a retriable HTTP status (5xx or 429) before the
    /// response body was committed to the client. Wraps the raw status.
    UpstreamStatus(u16),
}

impl AttemptErrorKind {
    fn as_short_label(&self) -> &'static str {
        match self {
            AttemptErrorKind::Network(_) => "network_error",
            AttemptErrorKind::UpstreamStatus(_) => "upstream_status",
        }
    }

    fn detail(&self) -> String {
        match self {
            AttemptErrorKind::Network(msg) => msg.clone(),
            AttemptErrorKind::UpstreamStatus(s) => format!("upstream returned HTTP {s}"),
        }
    }
}

/// Returns true if an upstream HTTP status should advance the fallback
/// walker. 5xx + 429 are clearly-retriable; everything else (2xx/3xx/4xx
/// other than 429) commits the response to the client.
fn is_retriable_status(status: StatusCode) -> bool {
    status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS
}

/// Build the per-leaf exponential backoff for `Strategy::Request` retries.
/// Starts at 1s, factor 2.0, with the un-jittered step capped at
/// `req.max_delay_s`. Iterator length is bounded at `req.retries` (so
/// `.next()` returns `None` after exactly that many sleeps).
///
/// Note on jitter: backon's `with_jitter` adds a random `[0, step]` to the
/// current step, so actual delays land in `[step, 2 * step]`. With a
/// `max_delay_s` cap on `step`, real sleeps can be up to `2 * max_delay_s`.
/// That's fine for our use — `max_delay_s` is an order-of-magnitude knob,
/// not a precise ceiling.
fn build_retry_backoff(retries: usize, max_delay_s: f32) -> backon::ExponentialBackoff {
    backon::BackoffBuilder::build(
        backon::ExponentialBuilder::default()
            .with_min_delay(Duration::from_secs(1))
            .with_max_delay(Duration::from_secs_f32(max_delay_s.max(0.0)))
            .with_factor(2.0)
            .with_jitter()
            .with_max_times(retries),
    )
}

/// Build the aggregate JSON response returned when every target in a
/// fallback chain fails. Status is 502 (Bad Gateway) — all failures here
/// are clearly-retriable, so they all map to "upstream unavailable".
///
/// Only the walker uses this. Single-attempt callers (direct dispatch,
/// top-level `Strategy::Request`) preserve the upstream signal: a
/// retriable status commits the real upstream response, and a network
/// error surfaces as `NanogatewayError::UpstreamRequestFailed`.
fn aggregate_error_response(errors: Vec<AttemptError>) -> axum::response::Response {
    let body = serde_json::json!({
        "error": {
            "message": "all routing-entry targets failed",
            "attempts": errors.iter().map(|e| serde_json::json!({
                "provider": e.provider,
                "model": e.model,
                "kind": e.kind.as_short_label(),
                "detail": e.kind.detail(),
            })).collect::<Vec<_>>(),
        }
    });
    let bytes = serde_json::to_vec(&body).unwrap_or_default();
    axum::response::Response::builder()
        .status(StatusCode::BAD_GATEWAY)
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(axum::body::Body::from(bytes))
        .unwrap_or_else(|_| {
            let mut resp = axum::response::Response::new(axum::body::Body::empty());
            *resp.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
            resp
        })
}

/// Execute a `[routing]` entry against an inbound gateway request. Looks up
/// the entry from `state.config.routing[entry_name]` and walks its strategy
/// tree. PR1 validates everything we look up here; runtime `None`s
/// indicate config drift.
pub async fn execute_routing_entry(
    state: Arc<AppState>,
    entry_name: &str,
    inbound: &InboundContext,
) -> Result<axum::response::Response, NanogatewayError> {
    let Some(entry) = state.config.routing.get(entry_name) else {
        return Err(NanogatewayError::ResponseBuildFailed);
    };
    let entry_kind = entry.special_route;
    // Per-entry total-deadline budget bounding the full strategy walk
    // (every attempt, including future retries/fallbacks). Config validation
    // already caps `entry.timeout_ms` at `gateway.global_outbound_http_timeout_ms`,
    // so this is a stricter ceiling than reqwest's client-level timeout, not
    // a duplicate of it. Dropping the walker cancels in-flight upstream
    // requests via reqwest's future-drop semantics; rate-limit `Ticket`s on
    // `send_once`'s stack drop without a post-flight debit, same as any
    // other inner abort.
    // Top-level walk: there's no further routing entry to advance to, so
    // the outermost has_alternative is `false`. The fallback walker
    // computes per-child has_alternative from this plus the position
    // within the immediate fallback.
    let walk = execute_strategy(&state, &entry.strategy, entry_kind, inbound, false);
    let outcome = match entry.timeout_ms {
        Some(ms) => match tokio::time::timeout(Duration::from_millis(ms), walk).await {
            Ok(o) => o,
            Err(_) => {
                return Err(NanogatewayError::RoutingEntryTimeout {
                    entry: entry_name.to_owned(),
                    timeout_ms: ms,
                });
            }
        },
        None => walk.await,
    };
    Ok(match outcome {
        WalkOutcome::Committed(r) => r,
        WalkOutcome::AllRetriable(errors) => aggregate_error_response(errors),
    })
}

/// Walker result: either a committed response (success or terminal error
/// surfaced by an upstream) or a flat list of every retriable attempt the
/// walker tried and lost.
enum WalkOutcome {
    Committed(axum::response::Response),
    AllRetriable(Vec<AttemptError>),
}

/// Recursive strategy walker. `Strategy::Request` runs one attempt;
/// `Strategy::Fallback` tries each target in order, collecting retriable
/// errors and short-circuiting on the first committed response.
///
/// `has_alternative` says whether *this* strategy's failure would advance
/// to a sibling target in the enclosing walk. The `Fallback` arm computes
/// each child's effective flag as `(i < last_idx) || has_alternative`: a
/// non-last child always has a sibling to fall through to, and the last
/// child inherits the parent's flag. A `false` flag at the leaf means
/// retriable upstream statuses (5xx/429) get committed instead of
/// converted to `Retriable`, so the client sees the real upstream signal.
///
/// Returns a boxed future so the recursive `Fallback` case type-checks
/// without infinite size.
fn execute_strategy<'a>(
    state: &'a Arc<AppState>,
    strategy: &'a Strategy,
    entry_kind: SpecialRouteKind,
    inbound: &'a InboundContext,
    has_alternative: bool,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = WalkOutcome> + Send + 'a>> {
    Box::pin(async move {
        match strategy {
            Strategy::Request(req) => {
                execute_request_leaf(state, entry_kind, req, inbound, has_alternative).await
            }
            Strategy::Fallback(fb) => {
                let mut errors: Vec<AttemptError> = Vec::new();
                let last_idx = fb.targets.len().saturating_sub(1);
                for (i, child) in fb.targets.iter().enumerate() {
                    let child_has_alternative = i < last_idx || has_alternative;
                    match execute_strategy(state, child, entry_kind, inbound, child_has_alternative)
                        .await
                    {
                        WalkOutcome::Committed(resp) => return WalkOutcome::Committed(resp),
                        WalkOutcome::AllRetriable(child_errors) => errors.extend(child_errors),
                    }
                }
                WalkOutcome::AllRetriable(errors)
            }
        }
    })
}

/// Run a single `Strategy::Request` leaf: validate provider + special-route
/// lookup, then call `dispatch_resolved` in a retry loop driven by
/// `req.retries` / `req.max_delay_s`. Drift-detection branches return
/// `Committed` with a 500 — those aren't retriable since they indicate a
/// config-shape problem that would recur on retry.
async fn execute_request_leaf(
    state: &Arc<AppState>,
    entry_kind: SpecialRouteKind,
    req: &nanogateway_config::RequestStrategy,
    inbound: &InboundContext,
    has_alternative: bool,
) -> WalkOutcome {
    let Some(provider) = state.config.providers.get(req.provider.as_str()) else {
        return WalkOutcome::Committed(NanogatewayError::ResponseBuildFailed.into_response());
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
        return WalkOutcome::Committed(NanogatewayError::ResponseBuildFailed.into_response());
    };
    if provider.special_routes[matched_special_route_index].kind() != entry_kind {
        return WalkOutcome::Committed(
            NanogatewayError::RoutingEntrySchemaMismatch.into_response(),
        );
    }

    // Retry loop. `req.retries` is the number of *retries* (not total
    // attempts) — total = 1 initial + `retries` retries. Backoff resets per
    // `Request` leaf; sibling fallback targets each get their own.
    //
    // `has_alternative` on each attempt: every non-final attempt has a
    // retry waiting, so a retriable upstream status (5xx/429) must surface
    // as `Retriable` to drive the loop forward. The final attempt inherits
    // the caller's `has_alternative` — when there's no sibling fallback
    // target left either, that final attempt commits the real upstream
    // response instead of synthesizing a 502.
    //
    // `inbound` is passed by reference; `dispatch_resolved` clones the
    // fields it actually forwards (`Bytes` is Arc-backed, `parsed_body` is
    // cheap to shallow-clone), so the retry loop doesn't pay for an
    // outer-level clone per attempt.
    let total_attempts = req.retries.saturating_add(1);
    let mut backoff = build_retry_backoff(req.retries, req.max_delay_s);
    // Every retriable attempt is recorded in walker order so the aggregate
    // 502 payload reflects all failed attempts, not just the last one.
    let mut errors: Vec<AttemptError> = Vec::with_capacity(total_attempts);
    let mut attempt_idx: usize = 0;
    loop {
        let is_last_attempt = attempt_idx + 1 == total_attempts;
        let attempt_has_alternative = !is_last_attempt || has_alternative;
        match dispatch_resolved(
            state,
            req.provider.as_str(),
            req.model.as_str(),
            matched_special_route_index,
            inbound,
            attempt_has_alternative,
            // `wrap_failures = false`: routing entries keep the legacy
            // `Retriable`/`Committed` semantics in PR 4. PR 5 will collapse
            // them to the wrap path.
            false,
        )
        .await
        {
            AttemptOutcome::Committed(resp) => return WalkOutcome::Committed(resp),
            AttemptOutcome::Retriable(err) => {
                errors.push(err);
                let Some(delay) = backoff.next() else {
                    break;
                };
                tokio::time::sleep(delay).await;
                attempt_idx += 1;
            }
            // Unreachable: routing entries pass `wrap_failures = false` so
            // `Wrapped` never fires here. PR 5 flips the path; PR 4 keeps
            // a defensive branch so any accidental rewire surfaces as a
            // 500 instead of a silent panic.
            AttemptOutcome::Wrapped(_) => {
                return WalkOutcome::Committed(
                    NanogatewayError::ResponseBuildFailed.into_response(),
                );
            }
        }
    }
    WalkOutcome::AllRetriable(errors)
}

/// Shared post-resolution dispatch: runs the pre-send pipeline (allowlists,
/// body/URL rewrite, AWS region resolution), builds a [`ResolvedAttempt`],
/// and hands off to [`send_attempt`] / [`commit_attempt`]. The route-policy
/// gate and the rate-limit pre-check both live inside `send_attempt`.
///
/// Callers must have already picked the provider + model + matched special
/// route index. The `kind` in `inbound` must agree with the matched route's
/// kind.
///
/// `wrap_failures` (added in PR 4 for the gateway direct-dispatch path)
/// short-circuits the rest of this contract: when `true`, every upstream
/// failure — network errors AND non-2xx HTTP responses — produces
/// [`AttemptOutcome::Wrapped`] carrying a [`RequestEntry`] for the caller
/// to embed in an [`crate::error::NanogatewayError::UpstreamEnvelope`].
/// `has_alternative` is ignored in this mode. PR 5 will collapse the
/// routing-entry path into the same mode and remove the knob.
///
/// When `wrap_failures = false` (existing routing-entry path), the
/// historical semantics still apply:
///   - `has_alternative = true` (a fallback sibling is available) returns
///     [`AttemptOutcome::Retriable`] so the walker can advance on
///     5xx/429.
///   - `has_alternative = false` (no alternative) commits the real
///     upstream response so the client sees the actual status, headers,
///     and body.
///   - Network errors always return `Retriable` regardless.
pub async fn dispatch_resolved(
    state: &Arc<AppState>,
    provider_name: &str,
    model: &str,
    matched_special_route_index: usize,
    inbound: &InboundContext,
    has_alternative: bool,
    wrap_failures: bool,
) -> AttemptOutcome {
    match dispatch_resolved_inner(
        state,
        provider_name,
        model,
        matched_special_route_index,
        inbound,
        has_alternative,
        wrap_failures,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(e) => AttemptOutcome::Committed(e.into_response()),
    }
}

async fn dispatch_resolved_inner(
    state: &Arc<AppState>,
    provider_name: &str,
    model: &str,
    matched_special_route_index: usize,
    inbound: &InboundContext,
    has_alternative: bool,
    wrap_failures: bool,
) -> Result<AttemptOutcome, NanogatewayError> {
    let InboundContext {
        parts,
        body,
        parsed_body,
        kind: _,
        url_model_range,
    } = inbound;
    // `RequestApiKeyExtension` is `Arc`-backed; the clone is cheap.
    let request_api_key = parts.extensions.get::<RequestApiKeyExtension>().cloned();

    let Some(provider) = state.config.providers.get(provider_name) else {
        return Err(NanogatewayError::ResponseBuildFailed);
    };

    // Workspace allowlist.
    let workspace = request_api_key
        .as_ref()
        .map(|ext| ext.key_info.workspace.as_str())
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
    //
    // `body` is `Bytes` (Arc-backed; clone is cheap). `parsed_body` is the
    // expensive one — we clone-and-mutate in the body-rewrite path and
    // shallow-clone for the URL pass-through path. Cloning here (rather
    // than in the fallback walker) means each attempt only pays for what
    // it actually forwards.
    let url_based = url_model_range.is_some();
    let (rewritten_body, rewritten_parsed) = if url_based {
        (body.clone(), parsed_body.clone())
    } else {
        rewrite_body_model(parsed_body.clone(), model)?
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
    let upstream_path = match provider.special_routes[matched_special_route_index]
        .route()
        .path()
    {
        LiteralOrRegex::Literal(path) => path.clone(),
        LiteralOrRegex::Regex(_) => {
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
    // Phase 1: send + peek status. A network failure either wraps into a
    // `RequestEntry` (PR 4 wrap-failures mode) or surfaces as a retriable
    // attempt error (legacy routing path). An internal failure (route gate,
    // rate-limit pre-check, AWS signing, etc.) renders the typed
    // `NanogatewayError` via `IntoResponse` and commits — those aren't
    // retriable or wrappable.
    let upstream = match send_attempt(state, provider, credential, attempt, parts).await {
        Ok(u) => u,
        Err(SendError::Network(msg)) => {
            if wrap_failures {
                return Ok(AttemptOutcome::Wrapped(network_request_entry(
                    provider_name,
                    &msg,
                )));
            }
            return Ok(AttemptOutcome::Retriable(AttemptError {
                provider: provider_name.to_owned(),
                model: model.to_owned(),
                kind: AttemptErrorKind::Network(msg),
            }));
        }
        Err(SendError::Internal(err)) => {
            return Ok(AttemptOutcome::Committed(err.into_response()));
        }
    };

    // Wrap-failures mode (PR 4): every non-2xx upstream response is drained
    // into a `RequestEntry` instead of committed. 2xx responses still flow
    // through phase 2 below for the normal stream-back path.
    if wrap_failures && !upstream.status.is_success() {
        let entry = drain_attempt_into_entry(state, upstream).await;
        return Ok(AttemptOutcome::Wrapped(entry));
    }

    // Legacy routing-entry path: peek upstream status. 5xx/429 → if the
    // walker has a sibling target to try, drop the response without
    // committing to the client so the walker can advance. With no
    // alternative (single Request, or the last target of a fallback
    // chain), commit the upstream response as-is so the client sees the
    // real status, headers, and body (e.g. a 429 with `Retry-After`)
    // instead of a synthetic 502. PR 5 will replace this branch with
    // unconditional wrapping.
    //
    // Rate-limit accounting for the dropped path: the per-request
    // `requests_per_X` bucket is already debited inside `send_attempt`'s
    // pre-check and that debit is not refundable. What we skip is the
    // post-flight `post_consume` step — i.e. the `tokens_per_X` debit
    // (the ticket falls out of scope and the bucket is never debited
    // since the dropped 5xx/429 didn't produce usable usage).
    if has_alternative && is_retriable_status(upstream.status) {
        return Ok(AttemptOutcome::Retriable(AttemptError {
            provider: provider_name.to_owned(),
            model: model.to_owned(),
            kind: AttemptErrorKind::UpstreamStatus(upstream.status.as_u16()),
        }));
    }

    // Phase 2: commit the response (tee + spawn parse/rate-limit task).
    Ok(match commit_attempt(state, upstream).await {
        Ok(resp) => AttemptOutcome::Committed(resp),
        Err(err) => AttemptOutcome::Committed(err.into_response()),
    })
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

    #[test]
    fn resolve_gateway_aws_region_falls_back_to_default_region() {
        let headers = HeaderMap::new();
        let region = resolve_gateway_aws_region(&headers, Some("us-west-2")).expect("parses");
        assert_eq!(region, "us-west-2");
    }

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

    /// Build the JSON payload the aggregate-error response embeds, without
    /// going through the axum Response machinery. Mirrors the format inside
    /// [`aggregate_error_response`] so the test pins the wire shape.
    fn aggregate_error_json(errors: &[AttemptError]) -> serde_json::Value {
        serde_json::json!({
            "error": {
                "message": "all routing-entry targets failed",
                "attempts": errors.iter().map(|e| serde_json::json!({
                    "provider": e.provider,
                    "model": e.model,
                    "kind": e.kind.as_short_label(),
                    "detail": e.kind.detail(),
                })).collect::<Vec<_>>(),
            }
        })
    }

    #[test]
    fn aggregate_error_response_status_is_bad_gateway() {
        let resp = aggregate_error_response(vec![AttemptError {
            provider: "openai".into(),
            model: "gpt-5".into(),
            kind: AttemptErrorKind::Network("dns lookup failed".into()),
        }]);
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(
            resp.headers()
                .get(http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/json"),
        );
    }

    #[test]
    fn aggregate_error_json_shape_single() {
        let body = aggregate_error_json(&[AttemptError {
            provider: "openai".into(),
            model: "gpt-5".into(),
            kind: AttemptErrorKind::Network("dns lookup failed".into()),
        }]);
        let attempts = body
            .pointer("/error/attempts")
            .and_then(|v| v.as_array())
            .expect("attempts array");
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0]["provider"], "openai");
        assert_eq!(attempts[0]["model"], "gpt-5");
        assert_eq!(attempts[0]["kind"], "network_error");
        assert_eq!(attempts[0]["detail"], "dns lookup failed");
    }

    #[test]
    fn aggregate_error_json_shape_upstream_status() {
        let body = aggregate_error_json(&[AttemptError {
            provider: "openai".into(),
            model: "gpt-5".into(),
            kind: AttemptErrorKind::UpstreamStatus(503),
        }]);
        let attempts = body
            .pointer("/error/attempts")
            .and_then(|v| v.as_array())
            .expect("attempts array");
        assert_eq!(attempts[0]["kind"], "upstream_status");
        assert_eq!(attempts[0]["detail"], "upstream returned HTTP 503");
    }

    #[test]
    fn build_retry_backoff_yields_exactly_n_delays() {
        let backoff = build_retry_backoff(3, 8.0);
        let delays: Vec<_> = backoff.collect();
        assert_eq!(delays.len(), 3, "retries=3 must yield exactly 3 delays");
        // Un-jittered step doubles per retry (capped at max_delay_s=8s):
        // 1s, 2s, 4s. backon's `with_jitter` adds [0, step] to each, so the
        // actual delay is in [step, 2 * step]. We assert that loose upper.
        let upper_caps = [2.0_f32, 4.0, 8.0];
        for (i, d) in delays.iter().enumerate() {
            assert!(
                d.as_secs_f32() <= upper_caps[i] + 0.01,
                "retry {i} delay {d:?} exceeded 2x cap {:?}",
                upper_caps[i],
            );
        }
    }

    #[test]
    fn build_retry_backoff_zero_retries_yields_nothing() {
        let backoff = build_retry_backoff(0, 10.0);
        assert_eq!(backoff.count(), 0);
    }

    #[test]
    fn build_retry_backoff_caps_at_max_delay() {
        // retries=5, factor=2, start=1s → un-jittered steps 1,2,4,4,4 (capped at 4).
        // With backon's jitter (adds [0, step] to step), actual delays land
        // in [step, 2 * step], so the loose ceiling is 2 * 4 = 8s.
        let backoff = build_retry_backoff(5, 4.0);
        let delays: Vec<_> = backoff.collect();
        assert_eq!(delays.len(), 5);
        for d in &delays {
            assert!(
                d.as_secs_f32() <= 8.0 + 0.01,
                "delay {d:?} exceeded 2 * max_delay_s",
            );
        }
    }

    #[test]
    fn is_retriable_status_classifies_5xx_and_429() {
        assert!(is_retriable_status(StatusCode::INTERNAL_SERVER_ERROR));
        assert!(is_retriable_status(StatusCode::BAD_GATEWAY));
        assert!(is_retriable_status(StatusCode::SERVICE_UNAVAILABLE));
        assert!(is_retriable_status(StatusCode::TOO_MANY_REQUESTS));
        assert!(!is_retriable_status(StatusCode::OK));
        assert!(!is_retriable_status(StatusCode::BAD_REQUEST));
        assert!(!is_retriable_status(StatusCode::FORBIDDEN));
        assert!(!is_retriable_status(StatusCode::NOT_FOUND));
    }

    #[test]
    fn aggregate_error_json_shape_multiple() {
        let body = aggregate_error_json(&[
            AttemptError {
                provider: "openai".into(),
                model: "gpt-5".into(),
                kind: AttemptErrorKind::Network("connect refused".into()),
            },
            AttemptError {
                provider: "azure".into(),
                model: "gpt-5".into(),
                kind: AttemptErrorKind::Network("tls handshake failed".into()),
            },
        ]);
        let attempts = body
            .pointer("/error/attempts")
            .and_then(|v| v.as_array())
            .expect("attempts array");
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0]["provider"], "openai");
        assert_eq!(attempts[1]["provider"], "azure");
    }

    /// Realistic multi-provider fallback: first target hits a network
    /// error, second target reaches the upstream but gets a retriable
    /// HTTP status. The aggregate must preserve walker order and tag
    /// each entry with the right kind/detail so callers can tell which
    /// failure mode hit which provider.
    #[test]
    fn aggregate_error_json_shape_mixed_kinds_preserves_walker_order() {
        let body = aggregate_error_json(&[
            AttemptError {
                provider: "openai".into(),
                model: "gpt-5".into(),
                kind: AttemptErrorKind::Network("dns lookup failed".into()),
            },
            AttemptError {
                provider: "azure".into(),
                model: "gpt-5".into(),
                kind: AttemptErrorKind::UpstreamStatus(503),
            },
        ]);
        let attempts = body
            .pointer("/error/attempts")
            .and_then(|v| v.as_array())
            .expect("attempts array");
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0]["provider"], "openai");
        assert_eq!(attempts[0]["kind"], "network_error");
        assert_eq!(attempts[0]["detail"], "dns lookup failed");
        assert_eq!(attempts[1]["provider"], "azure");
        assert_eq!(attempts[1]["kind"], "upstream_status");
        assert_eq!(attempts[1]["detail"], "upstream returned HTTP 503");
    }
}
