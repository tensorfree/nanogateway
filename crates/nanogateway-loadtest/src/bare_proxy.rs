//! Minimum-viable HTTP proxy — the "what should a general-purpose Rust
//! gateway cost?" baseline.
//!
//! Forwards every request to a fixed upstream over HTTPS+h2 using a stock
//! `reqwest::Client`. No LLM machinery, no special-route matching, no
//! body parsing, no OTel span construction, no `TensorzeroHttpClient`
//! waterfall. Just hyper inbound → reqwest outbound. If `nanogateway`
//! under "passthrough" configuration is meaningfully slower than this,
//! the LLM-aware code path is adding cost; if they're equivalent, the
//! gateway category itself has a floor we can't compress without going
//! lower in the stack.

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::any;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("reqwest client build failed: {0}")]
    Client(#[from] reqwest::Error),
    #[error("bind {0} failed: {1}")]
    Bind(SocketAddr, std::io::Error),
    #[error("local_addr failed: {0}")]
    LocalAddr(std::io::Error),
}

pub struct BareProxyHandle {
    addr: SocketAddr,
    shutdown: Option<oneshot::Sender<()>>,
    handle: Option<JoinHandle<()>>,
}

impl BareProxyHandle {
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

impl Drop for BareProxyHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

#[derive(Clone)]
struct AppState {
    client: reqwest::Client,
    upstream: Arc<str>,
}

/// One handler for every method/path. Reads the full inbound body, posts
/// to the fixed upstream URL, streams the response back. No filtering,
/// no parsing, no special handling.
async fn forward(State(state): State<AppState>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let body_bytes = match axum::body::to_bytes(body, 100 * 1024 * 1024).await {
        Ok(b) => b,
        Err(_) => return error_response(StatusCode::BAD_REQUEST),
    };

    // Forward most inbound headers verbatim — strip hop-by-hop headers
    // that hyper rejects on outbound. Stays minimal on purpose; a real
    // proxy would do more careful filtering.
    let mut req_builder = state.client.post(state.upstream.as_ref());
    for (name, value) in parts.headers.iter() {
        let n = name.as_str();
        if matches!(
            n,
            "host" | "connection" | "transfer-encoding" | "content-length"
        ) {
            continue;
        }
        req_builder = req_builder.header(n, value);
    }
    req_builder = req_builder.body(body_bytes);

    let upstream_resp = match req_builder.send().await {
        Ok(r) => r,
        Err(_) => return error_response(StatusCode::BAD_GATEWAY),
    };

    let status = upstream_resp.status();
    let headers = upstream_resp.headers().clone();
    let body_stream = upstream_resp.bytes_stream();

    let mut response = Response::builder().status(status);
    for (name, value) in headers.iter() {
        response = response.header(name, value);
    }
    response
        .body(Body::from_stream(body_stream))
        .unwrap_or_else(|_| {
            let mut r = Response::new(Body::empty());
            *r.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
            r
        })
}

fn error_response(status: StatusCode) -> Response {
    let mut r = Response::new(Body::empty());
    *r.status_mut() = status;
    r
}

/// Spawn the bare proxy pointed at the mock at `mock_url`. The proxy
/// itself listens on `127.0.0.1:0` (OS-assigned); the returned handle
/// exposes the bound URL.
pub async fn spawn(
    mock_url: &str,
    reqwest_cert: reqwest::Certificate,
) -> Result<BareProxyHandle, Error> {
    let client = reqwest::Client::builder()
        .add_root_certificate(reqwest_cert)
        .pool_max_idle_per_host(20_000)
        .pool_idle_timeout(Some(std::time::Duration::from_secs(90)))
        .build()?;

    // Hardcode the upstream URL to the OpenAI chat-completions path on
    // the mock, matching what the gateway-mode bench forwards to.
    let upstream = Arc::<str>::from(format!("{mock_url}/v1/chat/completions").as_str());

    let state = AppState { client, upstream };
    let app: Router = Router::new()
        .route("/", any(forward))
        .route("/{*path}", any(forward))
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

    Ok(BareProxyHandle {
        addr,
        shutdown: Some(tx),
        handle: Some(handle),
    })
}
