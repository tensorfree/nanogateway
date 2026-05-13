//! Rate-limiting runtime: Valkey connection, [`RateLimitManager`]
//! construction, and the per-request pre/post hooks the proxy handler calls.
//!
//! [`init`] reads `[rate_limiting]` config and the Valkey env vars
//! (`NANOGATEWAY_VALKEY_URL`, `NANOGATEWAY_VALKEY_CONNECTION_POOL_SIZE`,
//! `NANOGATEWAY_VALKEY_COMMAND_TIMEOUT_MS`), connects to Valkey, and builds
//! the manager the proxy holds for the rest of its lifetime.
//!
//! When `[rate_limiting] enabled = false` (the default) [`init`] returns
//! `Ok(None)` without touching env vars or the network. When enabled, a
//! Valkey connect failure is a hard startup error — same posture as the
//! auth Postgres pool — so an operator can never silently end up with
//! rate limiting "on" but unenforced.
//!
//! [`pre_check`] and [`post_consume`] live here so the proxy handler stays
//! provider-routing logic + I/O glue and the rate-limit decision/metrics
//! plumbing is in one place.

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Body;
use http::StatusCode;
use http::header::CONTENT_TYPE;
use metrics::counter;
use nanogateway_config::{RateLimitingConfig, SpecialRouteKind};
use nanogateway_rate_limiting::backend::BackendError;
use nanogateway_rate_limiting::backend::valkey::{ValkeyBackend, ValkeyConnectOptions};
use nanogateway_rate_limiting::{
    RateLimitError, RateLimitManager, ResponseTokenUsage, ScopeInfo, Ticket,
};
use thiserror::Error;

const ENV_VALKEY_URL: &str = "NANOGATEWAY_VALKEY_URL";
const ENV_POOL_SIZE: &str = "NANOGATEWAY_VALKEY_CONNECTION_POOL_SIZE";
const ENV_COMMAND_TIMEOUT_MS: &str = "NANOGATEWAY_VALKEY_COMMAND_TIMEOUT_MS";
const DEFAULT_POOL_SIZE: u32 = 10;
const DEFAULT_COMMAND_TIMEOUT_MS: u64 = 250;

/// Live manager handle, shared with [`crate::proxy::AppState`].
pub type RateLimitRuntime = Arc<RateLimitManager<ValkeyBackend>>;

#[derive(Debug, Error)]
pub enum RateLimitInitError {
    #[error("`[rate_limiting] enabled = true` but environment variable `{0}` is not set")]
    MissingEnvVar(&'static str),
    #[error("invalid `{name}` value: {source}")]
    InvalidEnvVar {
        name: &'static str,
        #[source]
        source: std::num::ParseIntError,
    },
    #[error("valkey backend init failed: {0}")]
    Connect(#[source] BackendError),
}

/// Connect to Valkey and build the rate-limit manager. Returns `Ok(None)`
/// when rate limiting is disabled so the proxy hot path can skip both the
/// pre- and post-consume hooks entirely.
pub async fn init(
    config: &RateLimitingConfig,
) -> Result<Option<RateLimitRuntime>, RateLimitInitError> {
    if !config.enabled {
        return Ok(None);
    }
    let opts = read_env()?;
    let backend = ValkeyBackend::connect(&opts)
        .await
        .map_err(RateLimitInitError::Connect)?;
    let manager = RateLimitManager::new(backend, config);
    Ok(Some(Arc::new(manager)))
}

fn read_env() -> Result<ValkeyConnectOptions, RateLimitInitError> {
    let url = std::env::var(ENV_VALKEY_URL)
        .map_err(|_| RateLimitInitError::MissingEnvVar(ENV_VALKEY_URL))?;
    let pool_size = match std::env::var(ENV_POOL_SIZE) {
        Ok(s) if !s.is_empty() => {
            s.parse()
                .map_err(|source| RateLimitInitError::InvalidEnvVar {
                    name: ENV_POOL_SIZE,
                    source,
                })?
        }
        _ => DEFAULT_POOL_SIZE,
    };
    let command_timeout_ms = match std::env::var(ENV_COMMAND_TIMEOUT_MS) {
        Ok(s) if !s.is_empty() => {
            s.parse()
                .map_err(|source| RateLimitInitError::InvalidEnvVar {
                    name: ENV_COMMAND_TIMEOUT_MS,
                    source,
                })?
        }
        _ => DEFAULT_COMMAND_TIMEOUT_MS,
    };
    Ok(ValkeyConnectOptions {
        url,
        pool_size,
        command_timeout_ms,
    })
}

/// Handle returned by [`pre_check`] when the request is allowed: the
/// manager + ticket the response-parse task needs to call [`post_consume`].
pub type TicketHandle = (RateLimitRuntime, Ticket);

/// Run the pre-request rate-limit check. Returns:
///   - `Ok(None)` when rate limiting is disabled (no manager) — caller does nothing.
///   - `Ok(Some(handle))` when allowed — caller threads the handle to [`post_consume`].
///   - `Err(_)` when exceeded / backend unavailable — caller should translate
///     via [`error_response`] and short-circuit the request.
///
/// Emits the `nanogateway_rate_limit_decisions_total{outcome=...}` counter
/// on every code path so operators can alert on enforcement drift.
pub async fn pre_check(
    runtime: Option<RateLimitRuntime>,
    workspace: &str,
    api_key_public_id: Option<&str>,
    provider: &str,
    model: Option<&str>,
    special_route: Option<SpecialRouteKind>,
    route_path: &str,
) -> Result<Option<TicketHandle>, RateLimitError> {
    let Some(manager) = runtime else {
        return Ok(None);
    };
    // TODO (#149): thread tags in from request once we have them
    let tags: HashMap<String, String> = HashMap::new();
    let scope_info = ScopeInfo {
        workspace,
        api_key_public_id,
        tags: &tags,
        provider,
        model,
        special_route,
        route_path,
    };
    let now_micros = chrono::Utc::now().timestamp_micros();
    match manager.pre_check(&scope_info, now_micros).await {
        Ok(ticket) => {
            counter!("nanogateway_rate_limit_decisions_total", "outcome" => "allowed").increment(1);
            Ok(Some((manager, ticket)))
        }
        Err(e) => {
            let outcome = match &e {
                RateLimitError::Exceeded(_) => "exceeded",
                RateLimitError::BackendUnavailable(_) => "backend_error",
                RateLimitError::MissingApiKeyForScope(_) => "missing_api_key_for_scope",
            };
            counter!("nanogateway_rate_limit_decisions_total", "outcome" => outcome).increment(1);
            Err(e)
        }
    }
}

/// Debit post-flight token usage against the buckets reserved by [`pre_check`].
///
/// Three outcomes for a token-bucketed request:
///   - `Some(usage)`: parser surfaced usage; debit `usage.total_tokens`.
///   - `None` while ticket has token borrows: the response produced no
///     parseable usage (over-cap body, mid-stream disconnect, unknown shape,
///     upstream error envelope). Skipping silently would let an adversary
///     craft responses that bypass `tokens_per_X` limits, so we emit a
///     counter + warn so operators can alert on drift.
///   - `None` with no token borrows: nothing to do.
pub async fn post_consume(handle: Option<TicketHandle>, usage: Option<ResponseTokenUsage>) {
    let Some((manager, ticket)) = handle else {
        return;
    };
    match usage {
        Some(usage) => {
            let now_micros = chrono::Utc::now().timestamp_micros();
            if let Err(e) = manager.post_consume(&ticket, usage, now_micros).await {
                counter!(
                    "nanogateway_rate_limit_decisions_total",
                    "outcome" => "post_consume_error"
                )
                .increment(1);
                tracing::warn!("rate-limit post_consume failed: {e}");
            }
        }
        None if !ticket.is_empty() => {
            counter!(
                "nanogateway_rate_limit_decisions_total",
                "outcome" => "post_consume_skipped_no_usage"
            )
            .increment(1);
            tracing::warn!(
                "rate-limit post_consume skipped: response carried no parseable token \
                 usage; tokens_per_X bucket was not debited",
            );
        }
        None => {}
    }
}

/// Translate a [`RateLimitError`] into the HTTP response the client sees.
/// 429 carries a JSON body + `Retry-After`; 503 (fail-closed on backend
/// errors) just carries a JSON error envelope.
pub fn error_response(err: &RateLimitError) -> axum::response::Response {
    let status =
        StatusCode::from_u16(err.status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = serde_json::to_vec(&err.body_json()).unwrap_or_default();

    let mut builder = axum::response::Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json");
    if let Some(secs) = err.retry_after_secs() {
        builder = builder.header("retry-after", secs.to_string());
    }
    builder.body(Body::from(body)).unwrap_or_else(|_| {
        let mut resp = axum::response::Response::new(Body::empty());
        *resp.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
        resp
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nanogateway_config::{Interval, Resource};
    use nanogateway_rate_limiting::{Exceeded, RateLimitError};

    // Arm (a): rate limiting disabled (handle = None) — post_consume must be
    // a silent no-op for both usage variants. The other arms (b/c/d) depend
    // on a live `RateLimitManager` and are covered end-to-end in
    // `tests/e2e/rate_limiting.rs` against a real Valkey backend.
    #[tokio::test]
    async fn post_consume_with_no_handle_is_noop_regardless_of_usage() {
        post_consume(None, None).await;
        post_consume(None, Some(ResponseTokenUsage { total_tokens: 42 })).await;
    }

    #[test]
    fn error_response_renders_429_with_retry_after_and_json_body() {
        let err = RateLimitError::Exceeded(Box::new(Exceeded {
            rule: "burst_two".to_string(),
            resource: Resource::Requests,
            interval: Interval::Minute,
            limit: 2,
            remaining: 0,
            retry_after_secs: 42,
        }));

        let resp = error_response(&err);
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            resp.headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/json"),
        );
        assert_eq!(
            resp.headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok()),
            Some("42"),
        );
    }

    #[test]
    fn error_response_for_backend_unavailable_is_503_without_retry_after() {
        let err = RateLimitError::BackendUnavailable("valkey unreachable".to_string());
        let resp = error_response(&err);
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(resp.headers().get("retry-after").is_none());
    }
}
