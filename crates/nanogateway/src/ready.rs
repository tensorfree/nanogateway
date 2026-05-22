//! `/ready` readiness handler.
//!
//! Reports the live status of the gateway's two stateful dependencies:
//! Postgres (auth / admin keys) and Valkey (rate limiting). Each component
//! is one of three states:
//!   - `ok` — the probe succeeded.
//!   - `disabled` — the component was not configured at startup; it isn't
//!     expected to be reachable, so absence is not a failure.
//!   - `error` — the component was configured but the probe failed. The
//!     associated `error` field carries the message.
//!
//! The HTTP status is `200 OK` only when no component is in `error`; any
//! `error` flips the response to `503 Service Unavailable` so probers can
//! treat the gateway as not-ready without parsing the body.
//!
//! Mounted on the proxy listener *after* the auth middleware (see
//! `main.rs`) so liveness/readiness probes never require a Bearer token.

use axum::Json;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use nanogateway::rate_limiting::RateLimitRuntime;
use serde::Serialize;
use sqlx::PgPool;
use std::time::Duration;
use tokio::time::timeout;

/// Upper bound on how long the Postgres readiness probe waits before
/// reporting `error`. Matches the spirit of the Valkey ping's
/// `command_timeout` — a probe that hangs is worse than one that fails.
const POSTGRES_PING_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Serialize)]
pub struct ReadinessResponse {
    pub status: &'static str,
    pub postgres: ComponentStatus,
    pub valkey: ComponentStatus,
}

#[derive(Serialize)]
pub struct ComponentStatus {
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ComponentStatus {
    fn ok() -> Self {
        Self {
            status: "ok",
            error: None,
        }
    }

    fn disabled() -> Self {
        Self {
            status: "disabled",
            error: None,
        }
    }

    fn error(msg: String) -> Self {
        Self {
            status: "error",
            error: Some(msg),
        }
    }

    fn is_error(&self) -> bool {
        self.status == "error"
    }
}

pub async fn ready_handler(
    postgres: Option<PgPool>,
    rate_limit: Option<RateLimitRuntime>,
) -> impl IntoResponse {
    let postgres = match postgres {
        None => ComponentStatus::disabled(),
        Some(pool) => {
            match timeout(
                POSTGRES_PING_TIMEOUT,
                sqlx::query("SELECT 1").execute(&pool),
            )
            .await
            {
                Ok(Ok(_)) => ComponentStatus::ok(),
                Ok(Err(e)) => ComponentStatus::error(e.to_string()),
                Err(_) => ComponentStatus::error("postgres ping timed out".into()),
            }
        }
    };
    let valkey = match rate_limit {
        None => ComponentStatus::disabled(),
        Some(rt) => match rt.ping().await {
            Ok(()) => ComponentStatus::ok(),
            Err(e) => ComponentStatus::error(e.to_string()),
        },
    };

    let any_error = postgres.is_error() || valkey.is_error();
    let http_status = if any_error {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    };
    let status = if any_error { "error" } else { "ok" };

    (
        http_status,
        Json(ReadinessResponse {
            status,
            postgres,
            valkey,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use axum::response::IntoResponse;

    // Live Postgres / Valkey paths are exercised in e2e tests; here we just
    // pin the "no dependencies configured" shape so the JSON contract
    // doesn't drift silently.
    #[tokio::test]
    async fn ready_with_no_dependencies_reports_disabled_and_200() {
        let resp = ready_handler(None, None).await.into_response();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["status"], "ok");
        assert_eq!(v["postgres"]["status"], "disabled");
        assert_eq!(v["valkey"]["status"], "disabled");
        assert!(v["postgres"].get("error").is_none());
        assert!(v["valkey"].get("error").is_none());
    }
}
