use axum::Router;
use axum::routing::{any, get};
use metrics_exporter_prometheus::PrometheusHandle;
use nanogateway::proxy;
use std::sync::Arc;

pub fn router(metrics_handle: PrometheusHandle) -> Router<Arc<proxy::AppState>> {
    Router::new()
        .route(
            "/metrics",
            get(move || std::future::ready(metrics_handle.render())),
        )
        .route("/", any(proxy::proxy_handler))
        .route("/{*path}", any(proxy::proxy_handler))
}
