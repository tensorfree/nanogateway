//! Route tables for the gateway's two listeners.
//!
//! - [`router`] — the public proxy router served on `--bind-address`.
//!   Requests are forwarded to upstream providers via
//!   [`crate::proxy::proxy_handler`].
//! - [`admin_router`] — the admin REST API served on `--admin-bind-address`.
//!   Wires the `/v1/api_keys` route table to the handlers in
//!   [`crate::admin`], gated by [`crate::admin::admin_auth_middleware`].

use axum::Router;
use axum::middleware::from_fn_with_state;
use axum::routing::{any, get, post};
use metrics_exporter_prometheus::PrometheusHandle;
use nanogateway::proxy;
use std::sync::Arc;

use crate::admin::{
    AdminState, admin_auth_middleware, admin_not_found, create_api_key, disable_api_key,
    get_api_key, list_api_keys, patch_api_key,
};
use crate::overhead::overhead_tracking_middleware;

pub fn router(metrics_handle: PrometheusHandle) -> Router<Arc<proxy::AppState>> {
    // Overhead tracking covers the proxy paths only; `/metrics` lives on a
    // sibling Router merged in below so scrape latency stays out of the
    // overhead histogram.
    let proxy_routes = Router::new()
        .route("/", any(proxy::proxy_handler))
        .route("/{*path}", any(proxy::proxy_handler))
        .layer(axum::middleware::from_fn(overhead_tracking_middleware));

    Router::new()
        .route(
            "/metrics",
            get(move || std::future::ready(metrics_handle.render())),
        )
        .merge(proxy_routes)
}

/// Builds the admin REST API router. Returns a `Router<()>` ready to hand
/// to `axum::serve`. Every request passes through `admin_auth_middleware`
/// before reaching any handler.
pub fn admin_router(state: Arc<AdminState>) -> Router {
    Router::new()
        .route("/v1/api_keys", post(create_api_key).get(list_api_keys))
        .route(
            "/v1/api_keys/{public_id}",
            get(get_api_key).patch(patch_api_key),
        )
        .route("/v1/api_keys/{public_id}/disable", post(disable_api_key))
        .fallback(admin_not_found)
        .layer(from_fn_with_state(
            Arc::clone(&state),
            admin_auth_middleware,
        ))
        .with_state(state)
}
