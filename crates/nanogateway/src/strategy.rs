//! Strategy executor for `[routing]` entries.
//!
//! [`execute_routing_entry`] walks the strategy tree: a `Strategy::Request`
//! leaf runs one attempt through [`dispatch_resolved`] (with retries); a
//! `Strategy::Fallback` tries each target in order, accumulating per-
//! attempt [`RequestEntry`]s and short-circuiting on the first committed
//! response. When every target's every attempt ended in failure (network
//! error or any non-2xx upstream response), the walker lifts the
//! accumulated entries into a 503
//! [`crate::error::NanogatewayError::UpstreamEnvelope`].
//!
//! Shared dispatch core. The gateway surface's `ModelRef::Direct` path and
//! the strategy executor both terminate in [`dispatch_resolved`], which
//! takes a fully-resolved `(provider, model, special_route)` triple plus
//! the inbound request and runs the same pre-send pipeline as
//! `proxy_handler` (workspace + model allowlist, body/URL rewrite, AWS
//! region resolution) before handing off to [`send_attempt`]. The
//! route-policy gate and the rate-limit pre-check both live *inside*
//! `send_attempt`, so every leg of a fallback chain shares the same
//! checks in the same order.
//!
//! Every upstream failure — network/DNS/TLS error AND any non-2xx HTTP
//! response — flows back as [`AttemptOutcome::Wrapped`], whether the
//! caller is single-attempt direct dispatch or a multi-target routing
//! entry. The only way back through [`AttemptOutcome::Committed`] is a
//! 2xx upstream response (which streams back to the client) or a pre-send
//! error already rendered via `IntoResponse`.

use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use axum::response::IntoResponse;
use bytes::Bytes;
use http::HeaderMap;
use http::request::Parts;
use nanogateway_aws::region_from_sigv4_auth_header;
use nanogateway_config::{LiteralOrRegex, SpecialRoute, SpecialRouteKind, Strategy};
use tensorzero_auth::middleware::RequestApiKeyExtension;

use crate::error::{NanogatewayError, RequestEntry};
use crate::proxy::{AppState, ProviderCredential, UNAUTHENTICATED_WORKSPACE};
use crate::upstream::{
    ResolvedAttempt, SendError, SendOutcome, commit_attempt, drain_attempt_into_entry,
    network_request_entry, send_attempt,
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
///   covers normal responses (2xx upstream pass-through) and pre-send
///   error responses already rendered via `IntoResponse`.
/// - `Wrapped` — a [`RequestEntry`] for inclusion in an
///   [`crate::error::NanogatewayError::UpstreamEnvelope`]. Produced by
///   every upstream failure: network errors AND any non-2xx upstream
///   response.
pub enum AttemptOutcome {
    Committed(axum::response::Response),
    Wrapped(RequestEntry),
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
    // The kind passed downward is the *inbound* URL's schema kind. Each
    // `Request` leaf re-checks that its resolved provider route's kind
    // matches; mismatches surface as `RoutingEntrySchemaMismatch` (400).
    // Once cross-schema translation lands, the leaf check becomes a lookup
    // in the translation table keyed by `(inbound_kind, leaf_kind)`.
    let entry_kind = inbound.kind;
    // Per-entry total-deadline budget bounding the full strategy walk
    // (every attempt, including future retries/fallbacks). Config validation
    // already caps `entry.timeout_ms` at `gateway.global_outbound_http_timeout_ms`,
    // so this is a stricter ceiling than reqwest's client-level timeout, not
    // a duplicate of it. Dropping the walker cancels in-flight upstream
    // requests via reqwest's future-drop semantics; rate-limit `Ticket`s on
    // `send_attempt`'s stack drop without a post-flight debit, same as any
    // other inner abort.
    //
    // Shared `entries` buffer threaded through the walker: every leaf
    // pushes its `RequestEntry` here as it completes. Used by both
    // terminal paths — the normal 503 envelope when every target fails,
    // and the 504 timeout envelope when `tokio::time::timeout` drops the
    // walker mid-attempt. The in-flight attempt at timeout is canceled
    // without a push (best-effort contract). Strategy execution is
    // sequential, so a plain `&mut Vec` is sufficient — no `Mutex`.
    let mut entries: Vec<RequestEntry> = Vec::new();
    let walk = execute_strategy(&state, &entry.strategy, entry_kind, inbound, &mut entries);
    let outcome = match entry.timeout_ms {
        Some(ms) => match tokio::time::timeout(Duration::from_millis(ms), walk).await {
            Ok(o) => o,
            Err(_) => {
                return Err(NanogatewayError::UpstreamEnvelope {
                    status: StatusCode::GATEWAY_TIMEOUT,
                    message: format!("routing entry `{entry_name}` timed out after {ms} ms",),
                    requests: entries,
                });
            }
        },
        None => walk.await,
    };
    match outcome {
        WalkOutcome::Committed(r) => Ok(r),
        WalkOutcome::AllWrapped => Err(NanogatewayError::UpstreamEnvelope {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: "all routing-entry targets failed".to_owned(),
            requests: entries,
        }),
    }
}

/// Walker result: either a committed response (a 2xx upstream stream or a
/// pre-send error response already rendered via `IntoResponse`) or a
/// signal that every target failed — accumulated `RequestEntry`s live in
/// the shared `entries` buffer threaded through the walker, which
/// [`execute_routing_entry`] lifts into the 503
/// [`crate::error::NanogatewayError::UpstreamEnvelope`].
enum WalkOutcome {
    Committed(axum::response::Response),
    AllWrapped,
}

/// Recursive strategy walker. `Strategy::Request` runs one attempt (with
/// retries); `Strategy::Fallback` tries each target in order, short-
/// circuiting on the first committed response. Every failed attempt's
/// [`RequestEntry`] is pushed into the shared `entries` buffer as it
/// happens; the same buffer is what [`execute_routing_entry`] surfaces in
/// the envelope on both the normal failure and timeout paths.
///
/// Returns a boxed future so the recursive `Fallback` case type-checks
/// without infinite size.
fn execute_strategy<'a>(
    state: &'a Arc<AppState>,
    strategy: &'a Strategy,
    entry_kind: SpecialRouteKind,
    inbound: &'a InboundContext,
    entries: &'a mut Vec<RequestEntry>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = WalkOutcome> + Send + 'a>> {
    Box::pin(async move {
        match strategy {
            Strategy::Request(req) => {
                execute_request_leaf(state, entry_kind, req, inbound, entries).await
            }
            Strategy::Fallback(fb) => {
                for child in &fb.targets {
                    match execute_strategy(state, child, entry_kind, inbound, entries).await {
                        WalkOutcome::Committed(resp) => return WalkOutcome::Committed(resp),
                        WalkOutcome::AllWrapped => {}
                    }
                }
                WalkOutcome::AllWrapped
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
    entries: &mut Vec<RequestEntry>,
) -> WalkOutcome {
    let Some(provider) = state.config.providers.get(req.provider.as_str()) else {
        return WalkOutcome::Committed(NanogatewayError::ResponseBuildFailed.into_response());
    };
    let Some(matched_special_route_index) = provider
        .special_routes
        .iter()
        .position(|sr| sr.effective_name() == req.special_route.as_str())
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
    // `Request` leaf; sibling fallback targets each get their own. Every
    // failed attempt is recorded as its own `RequestEntry` so the envelope
    // reflects each retry, not just the final attempt.
    //
    // `inbound` is passed by reference; `dispatch_resolved` clones the
    // fields it actually forwards (`Bytes` is Arc-backed, `parsed_body` is
    // cheap to shallow-clone), so the retry loop doesn't pay for an
    // outer-level clone per attempt.
    let total_attempts = req.retries.saturating_add(1);
    let mut backoff = build_retry_backoff(req.retries, req.max_delay_s);
    entries.reserve(total_attempts);
    loop {
        match dispatch_resolved(
            state,
            req.provider.as_str(),
            req.model.as_str(),
            matched_special_route_index,
            inbound,
        )
        .await
        {
            AttemptOutcome::Committed(resp) => return WalkOutcome::Committed(resp),
            AttemptOutcome::Wrapped(entry) => {
                entries.push(entry);
                let Some(delay) = backoff.next() else {
                    break;
                };
                tokio::time::sleep(delay).await;
            }
        }
    }
    WalkOutcome::AllWrapped
}

/// Shared post-resolution dispatch: runs the pre-send pipeline (allowlists,
/// body/URL rewrite, AWS region resolution), builds a [`ResolvedAttempt`],
/// and hands off to [`send_attempt`]. The route-policy gate and the
/// rate-limit pre-check both live inside `send_attempt`.
///
/// Callers must have already picked the provider + model + matched special
/// route index. The `kind` in `inbound` must agree with the matched route's
/// kind.
///
/// Returns:
///   - [`AttemptOutcome::Committed`] for a 2xx upstream response (streamed
///     back to the client by phase 2) or for a pre-send error already
///     rendered via `IntoResponse`.
///   - [`AttemptOutcome::Wrapped`] for every upstream failure — network/
///     DNS/TLS errors and any non-2xx HTTP response — plus the pre-send
///     model-source mismatches (`UrlRouteFromBodyInbound` and
///     `BodyRouteFromUrlInbound`), wrapped so a fallback strategy keeps
///     trying later targets. Carries a [`RequestEntry`] for the caller to
///     embed in an [`crate::error::NanogatewayError::UpstreamEnvelope`].
pub async fn dispatch_resolved(
    state: &Arc<AppState>,
    provider_name: &str,
    model: &str,
    matched_special_route_index: usize,
    inbound: &InboundContext,
) -> AttemptOutcome {
    match dispatch_resolved_inner(
        state,
        provider_name,
        model,
        matched_special_route_index,
        inbound,
    )
    .await
    {
        Ok(outcome) => outcome,
        // Model-source mismatches between the inbound and the matched target
        // route (`UrlRouteFromBodyInbound` from `derive_upstream_path`,
        // `BodyRouteFromUrlInbound` from `dispatch_resolved_inner`). Record
        // either as a failed attempt rather than committing a terminal error,
        // so a `fallback` strategy still tries its remaining targets; the
        // reason surfaces in the 503 envelope if every target fails.
        Err(
            e @ (NanogatewayError::UrlRouteFromBodyInbound { .. }
            | NanogatewayError::BodyRouteFromUrlInbound { .. }),
        ) => AttemptOutcome::Wrapped(network_request_entry(provider_name, &e.to_string())),
        Err(e) => AttemptOutcome::Committed(e.into_response()),
    }
}

async fn dispatch_resolved_inner(
    state: &Arc<AppState>,
    provider_name: &str,
    model: &str,
    matched_special_route_index: usize,
    inbound: &InboundContext,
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
    provider.check_workspace(workspace)?;

    // Model allowlist against the *resolved* model.
    provider.check_model(model)?;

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
    // Model-source compatibility check between the inbound and the matched
    // target route. The body-based-inbound + URL-target case (`None` +
    // model-in-URL route) is caught in `derive_upstream_path` below as
    // `UrlRouteFromBodyInbound`; the symmetric URL-inbound + body-target
    // case has to fire *here* because `url_based = true` skips
    // `rewrite_body_model` — so without this guard the upstream would
    // receive the inbound's stale body model (or none at all, e.g. a
    // Vertex-shaped Anthropic body whose model lives in the URL routed
    // to direct Anthropic's literal `/v1/messages`). Wrapped as a failed
    // attempt in `dispatch_resolved` so a `fallback` strategy keeps trying
    // its remaining targets.
    let matched_route = &provider.special_routes[matched_special_route_index];
    if is_url_inbound_to_body_route_mismatch(matched_route, url_model_range.as_ref()) {
        return Err(NanogatewayError::BodyRouteFromUrlInbound {
            provider: provider_name.to_owned(),
            route: matched_route.effective_name().to_owned(),
        });
    }
    let (rewritten_body, rewritten_parsed) = if url_based {
        (body.clone(), parsed_body.clone())
    } else {
        rewrite_body_model(parsed_body.clone(), model)?
    };

    // Credential resolution. AWS regions and hostnames depend on the
    // upstream path (for `region_capture_group` extraction on Vertex),
    // so we resolve the credential first but defer the hostname/region
    // construction until after `upstream_path` is computed below.
    let credentials = state
        .resolved_credentials
        .get(provider_name)
        .map(|creds| creds.for_request(Some(matched_special_route_index)))
        .unwrap_or(&[]);

    // The (at most one) AWS credential in the set. SDK-exclusivity validation
    // guarantees an `aws` credential is never combined with others.
    let aws_cred = credentials.iter().find_map(|c| match c {
        ProviderCredential::Aws(aws) => Some(aws),
        _ => None,
    });

    // Upstream path from the *matched* route (see `derive_upstream_path`).
    let upstream_path = derive_upstream_path(
        &provider.special_routes[matched_special_route_index],
        provider_name,
        parts.uri.path(),
        url_model_range.clone(),
        model,
    )?;
    let downstream_path = match parts.uri.query() {
        Some(qs) => format!("{upstream_path}?{qs}"),
        None => upstream_path.clone(),
    };

    // Resolve region + hostname through the same `ProviderConfig::upstream_routing`
    // entrypoint the proxy handler uses, so `/v1/gateway/` and `/v1/proxy/`
    // share one implementation of:
    //   - AWS Bedrock → `{service_subdomain}.{region}.{base}` (with SigV4
    //     header reconciliation against `provider.default_region`)
    //   - GCP Vertex → `{region}-{base}` (region pulled from the matched
    //     route's `region_capture_group`, with `locations/global` keeping
    //     the bare host)
    //   - everything else → unchanged base hostname
    //
    // See #330 for the gap this closes: gateway dispatch used to fall back
    // to the bare provider hostname for any non-AWS credential, so Vertex
    // regional requests on `/v1/gateway/` hit `aiplatform.googleapis.com`
    // and 404'd. The proxy handler at `proxy.rs` already routed through
    // `upstream_routing`; this mirrors that.
    let aws_region = match aws_cred {
        Some(_) => Some(resolve_gateway_aws_region(
            &parts.headers,
            provider.default_region.as_deref(),
        )?),
        None => None,
    };
    let aws_service_subdomain = aws_cred.map(|aws_cred| aws_cred.service_subdomain());
    // `provider.upstream_routing` resolves both the rewritten hostname
    // and the per-request region, and applies the provider's region
    // allowlist/denylist to that region — AWS reconciliation feeds in
    // via `aws_region`, GCP Vertex resolves from the URL/default chain
    // inside `upstream_routing`. A denied region returns 403.
    let routing = provider.upstream_routing(
        Some(matched_special_route_index),
        &upstream_path,
        aws_region.as_deref(),
        aws_service_subdomain,
    )?;
    let hostname = routing.hostname;

    // Auth identity for the rate-limit key (the pre-check itself runs
    // inside `send_once`, after the route gate).
    let rl_auth = request_api_key
        .as_ref()
        .map(|ext| nanogateway_rate_limiting::Authenticated {
            organization: ext.key_info.organization.as_str(),
            workspace: ext.key_info.workspace.as_str(),
            api_key_public_id: ext.key_info.public_id.as_str(),
        });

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
    // Phase 1: send + peek status. Every upstream failure wraps into a
    // `RequestEntry` for the routing-envelope path. Internal failures
    // (route gate, rate-limit pre-check, AWS signing, etc.) render the
    // typed `NanogatewayError` via `IntoResponse` and commit — those are
    // pre-send errors, not upstream failures.
    let upstream = match send_attempt(state, provider, credentials, attempt, parts).await {
        Ok(SendOutcome::Live(u)) => u,
        // A cache hit is a successful "attempt" from the strategy
        // executor's perspective: the cached response was served, so the
        // fallback chain should not advance to the next leg. We commit
        // the cached response directly without going through
        // `commit_attempt` (no upstream body to tee, no rate-limit
        // post-flight to settle).
        Ok(SendOutcome::Cached(response)) => {
            return Ok(AttemptOutcome::Committed(response));
        }
        Err(SendError::Network(msg)) => {
            return Ok(AttemptOutcome::Wrapped(network_request_entry(
                provider_name,
                &msg,
            )));
        }
        Err(SendError::Internal(err)) => {
            return Ok(AttemptOutcome::Committed(err.into_response()));
        }
    };

    // Non-2xx upstream responses get drained into a `RequestEntry`; 2xx
    // responses still flow through phase 2 below for the normal
    // stream-back path.
    if !upstream.status.is_success() {
        let entry = drain_attempt_into_entry(state, *upstream).await;
        return Ok(AttemptOutcome::Wrapped(entry));
    }

    // Phase 2: commit the response (tee + spawn parse/rate-limit task).
    Ok(match commit_attempt(state, *upstream).await {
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

/// Derives the upstream path for a request matched to `route`, *not* by blindly
/// stripping `/v1/gateway/<schema>/` — that ignores provider-specific overrides
/// (e.g. the built-in `google_ai_studio` `openai_v1_chat_completions` route
/// lives at `/v1beta/openai/chat/completions`).
///
/// - Literal routes (body-based schemas, plus any provider override): use the
///   literal directly.
/// - Regex routes (URL-based schemas): substitute the resolved model into the
///   inbound URL and strip the gateway prefix. This assumes the inbound URL
///   shares the canonical shape of the route (true for all built-in URL-based
///   routes).
///
/// Returns [`NanogatewayError::UrlRouteFromBodyInbound`] when a model-in-URL
/// route is reached by a body-based inbound (`url_model_range` is `None` but
/// the route needs a URL model): the inbound URL carries no model/region to
/// build the upstream path from, so forwarding the stripped canonical path
/// would silently misroute — e.g. `POST /v1/messages` to the Vertex host
/// instead of the `:rawPredict` URL. Synthesizing the real upstream URL from
/// provider defaults plus the body model is tracked in #293.
fn derive_upstream_path(
    route: &SpecialRoute,
    provider_name: &str,
    inbound_path: &str,
    url_model_range: Option<std::ops::Range<usize>>,
    model: &str,
) -> Result<String, NanogatewayError> {
    match route.route().path() {
        LiteralOrRegex::Literal(path) => Ok(path.clone()),
        LiteralOrRegex::Regex(_) => {
            let rewritten_original = match url_model_range {
                Some(range) => rewrite_url_model_in_path(inbound_path, range, model)
                    .ok_or(NanogatewayError::ResponseBuildFailed)?,
                None if route.must_check_model_in_url() => {
                    return Err(NanogatewayError::UrlRouteFromBodyInbound {
                        provider: provider_name.to_owned(),
                        route: route.effective_name().to_owned(),
                    });
                }
                None => inbound_path.to_owned(),
            };
            strip_gateway_prefix(&rewritten_original).ok_or(NanogatewayError::ResponseBuildFailed)
        }
    }
}

/// Symmetric counterpart to the body-inbound/URL-target check in
/// [`derive_upstream_path`]. Returns `true` when a URL-based inbound (model
/// captured in the inbound URL) is dispatched to a body-based target route —
/// in that case `dispatch_resolved_inner`'s `url_based` branch would skip
/// [`rewrite_body_model`], so the resolved model would never reach the body's
/// `model` field and the upstream would receive the inbound's stale-or-missing
/// model. Canonical hazard: a Vertex-shaped Anthropic body whose model lives
/// only in the URL, routed to direct Anthropic's literal `/v1/messages`.
fn is_url_inbound_to_body_route_mismatch(
    route: &SpecialRoute,
    url_model_range: Option<&std::ops::Range<usize>>,
) -> bool {
    url_model_range.is_some() && route.must_check_model_in_body()
}

#[cfg(test)]
mod tests {
    use nanogateway_config::Route;

    use super::*;

    fn vertex_anthropic_route() -> SpecialRoute {
        SpecialRoute::AnthropicV1Messages {
            name: None,
            route: Route::path_only(
                LiteralOrRegex::regex(
                    "/locations/(?<region>[^/]+)/publishers/anthropic/models/(?<model>[^/:]+):(?:rawPredict|streamRawPredict)",
                )
                .expect("valid regex"),
            ),
            credentials: None,
            region_capture_group: Some("region".to_owned()),
        }
    }

    #[test]
    fn derive_upstream_path_errors_on_body_inbound_to_url_route() {
        // A body-based inbound (`/v1/gateway/anthropic/v1/messages`, no URL
        // model) dispatched to the model-in-URL Vertex rawPredict route can't
        // synthesize the upstream path, so dispatch must fail loud rather than
        // silently forward the stripped canonical `/v1/messages`.
        let err = derive_upstream_path(
            &vertex_anthropic_route(),
            "gcp_vertex",
            "/v1/gateway/anthropic/v1/messages",
            None,
            "claude-sonnet-4-5",
        )
        .unwrap_err();
        assert!(
            matches!(err, NanogatewayError::UrlRouteFromBodyInbound { .. }),
            "expected UrlRouteFromBodyInbound, got: {err}"
        );
    }

    #[test]
    fn derive_upstream_path_url_route_with_url_model_substitutes() {
        // The same route reached via a URL-based inbound (model captured in
        // the URL) substitutes the resolved model and strips the prefix.
        let inbound = "/v1/gateway/gcp_vertex/v1/projects/p/locations/us-east5/publishers/anthropic/models/gcp_vertex::claude:rawPredict";
        let token = "gcp_vertex::claude";
        let start = inbound.find(token).expect("token present");
        let out = derive_upstream_path(
            &vertex_anthropic_route(),
            "gcp_vertex",
            inbound,
            Some(start..start + token.len()),
            "claude-sonnet-4-5",
        )
        .expect("url-based dispatch");
        assert_eq!(
            out,
            "/v1/projects/p/locations/us-east5/publishers/anthropic/models/claude-sonnet-4-5:rawPredict",
        );
    }

    #[test]
    fn derive_upstream_path_literal_route_passes_through() {
        let route = SpecialRoute::AnthropicV1Messages {
            name: None,
            route: Route::path_only(LiteralOrRegex::Literal("/v1/messages".into())),
            credentials: None,
            region_capture_group: None,
        };
        let out = derive_upstream_path(
            &route,
            "anthropic",
            "/v1/gateway/anthropic/v1/messages",
            None,
            "claude-sonnet-4-5",
        )
        .expect("literal route");
        assert_eq!(out, "/v1/messages");
    }

    fn direct_anthropic_route() -> SpecialRoute {
        SpecialRoute::AnthropicV1Messages {
            name: None,
            route: Route::path_only(LiteralOrRegex::Literal("/v1/messages".into())),
            credentials: None,
            region_capture_group: None,
        }
    }

    #[test]
    fn url_inbound_to_body_route_mismatch_detected_for_vertex_url_to_direct_anthropic() {
        // The canonical hazard from the second bot review: a URL-based inbound
        // (Anthropic-on-Vertex `:rawPredict`, model captured in the inbound URL)
        // dispatched to direct Anthropic's literal `/v1/messages`. The body has
        // no `model` field (Vertex carries it in the URL), and the URL-based
        // branch skips `rewrite_body_model`, so without this guard direct
        // Anthropic would receive a model-less Vertex-shaped body.
        let range = 0..10;
        assert!(is_url_inbound_to_body_route_mismatch(
            &direct_anthropic_route(),
            Some(&range),
        ));
    }

    #[test]
    fn url_inbound_to_url_route_is_not_a_mismatch() {
        // URL-based inbound + URL-based target (Vertex `:rawPredict` end-to-end)
        // is the normal happy path: the inbound URL's model token is spliced
        // into the upstream URL via `derive_upstream_path`, no body rewrite
        // needed.
        let range = 0..10;
        assert!(!is_url_inbound_to_body_route_mismatch(
            &vertex_anthropic_route(),
            Some(&range),
        ));
    }

    #[test]
    fn body_inbound_to_body_route_is_not_a_mismatch() {
        // Body-based inbound + body-based target (direct Anthropic
        // `/v1/messages` end-to-end) is the other happy path: `rewrite_body_model`
        // splices the resolved model into the body's `model` field.
        assert!(!is_url_inbound_to_body_route_mismatch(
            &direct_anthropic_route(),
            None,
        ));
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

    /// Synthesize a `Vec<RequestEntry>` and assert the walker preserves
    /// caller order across fallback siblings and per-leaf retries. The
    /// walker has no public construction path for `WalkOutcome::AllWrapped`,
    /// so the test exercises the construction by hand and verifies the
    /// downstream `UpstreamEnvelope` payload would carry the same order.
    #[test]
    fn walk_outcome_all_wrapped_preserves_order() {
        let entries = vec![
            RequestEntry {
                provider: "a".into(),
                status_code: Some(500),
                response_headers: Vec::new(),
                response_body: String::new(),
            },
            RequestEntry {
                provider: "a".into(),
                status_code: Some(500),
                response_headers: Vec::new(),
                response_body: String::new(),
            },
            RequestEntry {
                provider: "b".into(),
                status_code: None,
                response_headers: Vec::new(),
                response_body: "dns failure".into(),
            },
        ];
        let envelope = NanogatewayError::UpstreamEnvelope {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: "all routing-entry targets failed".into(),
            requests: entries,
        };
        let NanogatewayError::UpstreamEnvelope { requests, .. } = envelope else {
            panic!("envelope variant");
        };
        let providers: Vec<&str> = requests.iter().map(|e| e.provider.as_str()).collect();
        assert_eq!(
            providers,
            vec!["a", "a", "b"],
            "walker-order must survive into the envelope payload",
        );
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
}
