//! Route tables for the gateway's two listeners.
//!
//! - [`router`] — the public proxy router served on `--bind-address`.
//!   Requests are forwarded to upstream providers via
//!   [`crate::proxy::proxy_handler`]. The unauthenticated `/health`
//!   liveness and `/ready` readiness routes are added separately in
//!   `main.rs` after the auth middleware so probes don't require a
//!   Bearer token.
//! - [`admin_router`] — the admin REST API served on `--admin-bind-address`.
//!   Always exposes `GET /metrics` unauthenticated. Adds the `/v1/api_keys`
//!   routes from [`crate::admin`], gated by [`crate::admin::admin_auth_middleware`],
//!   when an [`AdminState`] is supplied.

use axum::Router;
use axum::middleware::from_fn_with_state;
use axum::routing::{any, get, post};
use metrics_exporter_prometheus::PrometheusHandle;
use nanogateway::{gateway, proxy};
use std::sync::Arc;

use crate::admin::{
    AdminState, admin_auth_middleware, admin_not_found, create_api_key, disable_api_key,
    get_api_key, list_api_keys, patch_api_key,
};
use crate::overhead::overhead_tracking_middleware;

pub fn router() -> Router<Arc<proxy::AppState>> {
    Router::new()
        .route("/v1/proxy/", any(proxy::proxy_handler))
        .route("/v1/proxy/{*path}", any(proxy::proxy_handler))
        .route("/v1/gateway/{*path}", any(gateway::gateway_handler))
        .layer(axum::middleware::from_fn(overhead_tracking_middleware))
}

/// Builds the admin REST API router. `/metrics` is always served
/// unauthenticated. The `/v1/api_keys` routes are mounted only when
/// `admin_state` is `Some` — otherwise the admin Bearer token has no
/// configured value, so the routes would be unusable.
///
/// Middleware scoping invariant: `admin_auth_middleware` is applied to
/// the `/v1/api_keys` sub-router **before** the merge with the
/// `/metrics` sub-router. Axum's `Router::merge` preserves per-sub-router
/// layers, so the auth middleware never covers `/metrics`. Do not flatten
/// this into a single `Router::new().route(..).route(..).layer(..)` — that
/// would put the admin Bearer in front of Prometheus scrapes.
pub fn admin_router(
    metrics_handle: PrometheusHandle,
    admin_state: Option<Arc<AdminState>>,
) -> Router {
    let metrics_routes: Router<()> = Router::new().route(
        "/metrics",
        get(move || std::future::ready(metrics_handle.render())),
    );

    let merged = match admin_state {
        Some(state) => {
            let api_keys_routes = Router::new()
                .route("/v1/api_keys", post(create_api_key).get(list_api_keys))
                .route(
                    "/v1/api_keys/{public_id}",
                    get(get_api_key).patch(patch_api_key),
                )
                .route("/v1/api_keys/{public_id}/disable", post(disable_api_key))
                .layer(from_fn_with_state(
                    Arc::clone(&state),
                    admin_auth_middleware,
                ))
                .with_state(state);
            metrics_routes.merge(api_keys_routes)
        }
        None => metrics_routes,
    };

    merged.fallback(admin_not_found)
}
