//! Spawn the real `nanogateway` in-process pointed at the in-process mock.
//!
//! The bench needs the actual gateway code in the request path (otherwise
//! we're benchmarking the mock + hammer ceiling, not the gateway). We build
//! the same router shape `main.rs` ships, configured via a tempfile TOML
//! whose `[providers.mock]` points at the address [`crate::mock::spawn`]
//! returned.
//!
//! Mirrors the pattern in `tests/e2e/in_process_otel.rs` — same building
//! blocks (`Config::from_file`, `proxy::AppState::new`, the proxy router),
//! without the OTel + leak-detection bits that test exercises.

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::middleware::from_fn_with_state;
use axum::routing::any;
use nanogateway::proxy;
use nanogateway_config::Config;
use nanogateway_otel::{HttpTraceState, http_trace_middleware};
use std::collections::HashSet;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_util::task::TaskTracker;
use tower_http::decompression::RequestDecompressionLayer;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("tempfile creation failed: {0}")]
    Tempfile(std::io::Error),
    #[error("write config TOML failed: {0}")]
    Write(std::io::Error),
    #[error("parse config TOML failed: {0}")]
    Config(String),
    #[error("AppState::new failed: {0:?}")]
    AppState(Vec<String>),
    #[error("bind {0} failed: {1}")]
    Bind(SocketAddr, std::io::Error),
    #[error("local_addr failed: {0}")]
    LocalAddr(std::io::Error),
}

pub struct GatewayHandle {
    addr: SocketAddr,
    shutdown: Option<oneshot::Sender<()>>,
    handle: Option<JoinHandle<()>>,
}

impl GatewayHandle {
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn url(&self) -> String {
        format!("http://{addr}", addr = self.addr)
    }

    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.await;
        }
    }
}

impl Drop for GatewayHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

/// Spawn the gateway pointed at the mock at `mock_addr`. The gateway listens
/// on `127.0.0.1:0` (OS-assigned); the returned handle exposes the bound URL.
///
/// The provider is configured with the OpenAI `/v1/chat/completions` route
/// so the hammer can hit `/v1/proxy/mock/v1/chat/completions` and have the
/// gateway parse the inbound, forward to the mock, parse the response, and
/// surface either a unary JSON or an SSE stream depending on the request body.
pub async fn spawn(mock_addr: SocketAddr) -> Result<GatewayHandle, Error> {
    let config_toml = format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{port}"
        use_tls = false
        otel_provider_name = "openai"
        special_routes = [
            {{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }},
        ]
        "#,
        port = mock_addr.port(),
    );

    let mut config_file = tempfile::NamedTempFile::new().map_err(Error::Tempfile)?;
    config_file
        .write_all(config_toml.as_bytes())
        .map_err(Error::Write)?;

    let loaded = Config::from_file(config_file.path()).map_err(|e| Error::Config(e.to_string()))?;
    let user_specified: HashSet<String> = loaded.user_specified_providers;
    let state = Arc::new(
        proxy::AppState::new(loaded.config, &user_specified, None)
            .await
            .map_err(|errs| Error::AppState(errs.iter().map(|e| e.to_string()).collect()))?,
    );

    let trace_state: HttpTraceState = Arc::new(TaskTracker::new());

    let app: Router = Router::new()
        .route("/v1/proxy/", any(proxy::proxy_handler))
        .route("/v1/proxy/{*path}", any(proxy::proxy_handler))
        .layer(DefaultBodyLimit::max(100 * 1024 * 1024))
        .layer(RequestDecompressionLayer::new())
        .layer(from_fn_with_state(trace_state, http_trace_middleware))
        .with_state(state);

    let bind = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
    let listener = TcpListener::bind(bind)
        .await
        .map_err(|e| Error::Bind(bind, e))?;
    let addr = listener.local_addr().map_err(Error::LocalAddr)?;

    let (tx, rx) = oneshot::channel::<()>();
    let handle = tokio::spawn(async move {
        let server = axum::serve(listener, app).with_graceful_shutdown(async move {
            let _ = rx.await;
        });
        let _ = server.await;
    });

    Ok(GatewayHandle {
        addr,
        shutdown: Some(tx),
        handle: Some(handle),
    })
}
