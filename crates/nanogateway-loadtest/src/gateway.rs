//! Spawn the real `nanogateway` in-process pointed at the in-process mock.
//!
//! The provider TOML configures `use_tls = true` so the gateway's outbound
//! reqwest client connects via HTTPS — TLS handshake → ALPN negotiates h2 →
//! HTTP/2 multiplexes ~100 streams per TCP connection. That's the production
//! transport shape, and what the 1024×100 `TensorzeroHttpClient` waterfall
//! is sized for.
//!
//! Because the mock serves a self-signed cert, the default `TensorzeroHttpClient`
//! (which builds reqwest with the system trust store) won't trust it. We
//! construct the gateway's `AppState` normally and then **replace its
//! `http_client` field** with one built via
//! `TensorzeroHttpClient::new_with_extra_root_certs`, passing the mock's cert.

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::middleware::from_fn_with_state;
use axum::routing::any;
use nanogateway::proxy;
use nanogateway_config::Config;
use nanogateway_otel::{HttpTraceState, http_trace_middleware};
use std::borrow::Cow;
use std::collections::HashSet;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use tensorzero_http::{DEFAULT_HTTP_CLIENT_TIMEOUT, TensorzeroHttpClient};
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
    #[error("http client build failed: {0}")]
    HttpClient(String),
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

/// Spawn the gateway pointed at the TLS mock at `mock_addr`. The supplied
/// `reqwest_cert` is added to the gateway's outbound HTTP client's trust
/// store so it can talk to the mock's self-signed cert over h2-via-ALPN.
pub async fn spawn(
    mock_addr: SocketAddr,
    reqwest_cert: reqwest::Certificate,
    enable_special_routes: bool,
) -> Result<GatewayHandle, Error> {
    // With `enable_special_routes = false`, the gateway forwards requests
    // without parsing the OpenAI chat-completions body or running the
    // response-tee pipeline. Provides an A/B against the
    // special_routes-enabled config to isolate the cost of the tee +
    // body-parse machinery (which runs unconditionally when configured,
    // regardless of whether an OTel subscriber is installed).
    let special_routes_block = if enable_special_routes {
        r#"
        special_routes = [
            { type = "openai_v1_chat_completions", route = "/v1/chat/completions" },
        ]
        "#
    } else {
        ""
    };
    let config_toml = format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{port}"
        use_tls = true
        otel_provider_name = "openai"
        {special_routes_block}
        "#,
        port = mock_addr.port(),
    );

    let mut config_file = tempfile::NamedTempFile::new().map_err(Error::Tempfile)?;
    config_file
        .write_all(config_toml.as_bytes())
        .map_err(Error::Write)?;

    let loaded = Config::from_file(config_file.path()).map_err(|e| Error::Config(e.to_string()))?;
    let user_specified: HashSet<String> = loaded.user_specified_providers;
    let mut app_state = proxy::AppState::new(loaded.config, &user_specified, None)
        .await
        .map_err(|errs| Error::AppState(errs.iter().map(|e| e.to_string()).collect()))?;

    // Override the default http_client with one that trusts the mock's
    // self-signed cert. Production-faithful transport (TLS + ALPN h2)
    // requires the client to trust the upstream cert; for a self-signed
    // bench mock that means injecting it explicitly.
    app_state.http_client = TensorzeroHttpClient::new_with_extra_root_certs(
        DEFAULT_HTTP_CLIENT_TIMEOUT,
        None,
        Cow::Borrowed("NANOGATEWAY_E2E_PROXY"),
        vec![reqwest_cert],
    )
    .map_err(|e| Error::HttpClient(e.to_string()))?;

    let state = Arc::new(app_state);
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
