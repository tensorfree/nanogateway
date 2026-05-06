use axum::Router;
use axum::routing::any;
use nanogateway::proxy;
use std::sync::Arc;

pub fn router() -> Router<Arc<proxy::AppState>> {
    Router::new()
        .route("/", any(proxy::proxy_handler))
        .route("/{*path}", any(proxy::proxy_handler))
}
