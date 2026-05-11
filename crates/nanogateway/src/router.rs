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
use nanogateway_plugin::{PluginChainState, plugin_chain_middleware};
use std::sync::Arc;

use crate::admin::{
    AdminState, admin_not_found, create_api_key, delete_cassette, disable_api_key, get_api_key,
    list_api_keys, patch_api_key, reload_config,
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

/// Builds the admin REST API router. Auth is delivered as a plugin
/// (`nanogateway-plugin-auth-admin-key`) running in `chain_state`; the
/// PluginChain middleware short-circuits with 401 before any handler
/// runs when the bearer doesn't match the admin key. Routes that
/// require Postgres (`/v1/api_keys/*`) return 503 when the AdminState
/// pool is `None`, so the admin port can serve `/v1/cassettes/*`
/// without an auth-DB configured.
pub fn admin_router(state: Arc<AdminState>, chain_state: PluginChainState) -> Router {
    Router::new()
        .route("/v1/api_keys", post(create_api_key).get(list_api_keys))
        .route(
            "/v1/api_keys/{public_id}",
            get(get_api_key).patch(patch_api_key),
        )
        .route("/v1/api_keys/{public_id}/disable", post(disable_api_key))
        .route(
            "/v1/cassettes/{run_id}/{label}",
            axum::routing::delete(delete_cassette),
        )
        .route("/v1/reload", post(reload_config))
        .fallback(admin_not_found)
        .layer(from_fn_with_state(chain_state, plugin_chain_middleware))
        .with_state(state)
}
