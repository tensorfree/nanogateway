//! In-process OpenAI-shaped mock upstream over HTTPS.
//!
//! Serves TLS with the supplied self-signed cert (see [`crate::tls`]) and
//! ALPN advertises `h2` so the gateway's `reqwest::Client` negotiates
//! HTTP/2. This matches production transport, which is what the bench needs
//! to make the gateway's 1024×100 client waterfall behave as designed.
//!
//! Two response modes, branched on the request's `stream` field:
//!
//! - **Unary** (`stream: false` or absent) — fixed JSON `chat.completion`
//!   payload, content-type `application/json`.
//! - **SSE** (`stream: true`) — `text/event-stream` body with N
//!   `chat.completion.chunk` events followed by `data: [DONE]`.
//!
//! Both modes set `x-mock-elapsed-us` on the response so the hammer can
//! derive `overhead = total_e2e − mock_elapsed_us` per request.

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum_server::tls_rustls::RustlsConfig;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::sleep;

const UNARY_BODY: &str = r#"{"id":"mock","object":"chat.completion","model":"mock","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;

const SSE_CHUNK_COUNT: usize = 8;

const SSE_CHUNK: &str = r#"data: {"id":"mock","object":"chat.completion.chunk","model":"mock","choices":[{"index":0,"delta":{"content":"x"}}]}

"#;

const SSE_FINAL: &str = r#"data: {"id":"mock","object":"chat.completion.chunk","model":"mock","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}

data: [DONE]

"#;

#[derive(Debug, Clone)]
pub struct MockConfig {
    /// Address to bind. `127.0.0.1:0` picks a random free port.
    pub bind_addr: SocketAddr,
    /// Optional per-request sleep (simulates upstream latency).
    pub sleep: Option<Duration>,
    /// TLS cert PEM bytes.
    pub cert_pem: Vec<u8>,
    /// TLS private key PEM bytes.
    pub key_pem: Vec<u8>,
}

impl MockConfig {
    pub fn new(cert_pem: Vec<u8>, key_pem: Vec<u8>) -> Self {
        Self {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            sleep: None,
            cert_pem,
            key_pem,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("rustls install default provider: provider already installed")]
    RustlsProvider,
    #[error("rustls config from PEM failed: {0}")]
    Rustls(std::io::Error),
    #[error("bind {0} failed: {1}")]
    Bind(SocketAddr, std::io::Error),
}

pub struct MockHandle {
    addr: SocketAddr,
    shutdown: Option<oneshot::Sender<()>>,
    handle: Option<JoinHandle<()>>,
}

impl MockHandle {
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn url(&self) -> String {
        format!("https://{addr}", addr = self.addr)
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

impl Drop for MockHandle {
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
struct MockState {
    sleep_dur: Option<Duration>,
}

fn request_is_streaming(bytes: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()
        .and_then(|v| v.get("stream").and_then(serde_json::Value::as_bool))
        .unwrap_or(false)
}

async fn handler(State(state): State<MockState>, body: axum::body::Bytes) -> Response {
    let started = Instant::now();
    if let Some(d) = state.sleep_dur {
        sleep(d).await;
    }
    let elapsed_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);

    let mut headers = HeaderMap::new();
    if let Ok(v) = HeaderValue::from_str(&elapsed_us.to_string()) {
        headers.insert("x-mock-elapsed-us", v);
    }

    if request_is_streaming(&body) {
        headers.insert(
            "content-type",
            HeaderValue::from_static("text/event-stream"),
        );
        headers.insert("cache-control", HeaderValue::from_static("no-cache"));
        let mut buf = String::with_capacity(SSE_CHUNK.len() * SSE_CHUNK_COUNT + SSE_FINAL.len());
        for _ in 0..SSE_CHUNK_COUNT {
            buf.push_str(SSE_CHUNK);
        }
        buf.push_str(SSE_FINAL);
        (StatusCode::OK, headers, Body::from(buf)).into_response()
    } else {
        headers.insert("content-type", HeaderValue::from_static("application/json"));
        (StatusCode::OK, headers, Body::from(UNARY_BODY)).into_response()
    }
}

/// Ensure rustls' `ring` crypto provider is installed exactly once for the
/// whole process. `axum_server::bind_rustls` needs a default provider set.
fn ensure_rustls_provider() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Spawn the HTTPS mock with the supplied self-signed cert. Returns a handle
/// exposing the bound `https://127.0.0.1:PORT` URL.
pub async fn spawn(config: MockConfig) -> Result<MockHandle, Error> {
    ensure_rustls_provider();

    let state = MockState {
        sleep_dur: config.sleep,
    };
    let app = Router::new().fallback(any(handler)).with_state(state);

    let tls = RustlsConfig::from_pem(config.cert_pem, config.key_pem)
        .await
        .map_err(Error::Rustls)?;

    // Bind eagerly to discover the OS-assigned port before spawning the
    // server task — callers need the address synchronously.
    let std_listener = std::net::TcpListener::bind(config.bind_addr)
        .map_err(|e| Error::Bind(config.bind_addr, e))?;
    std_listener
        .set_nonblocking(true)
        .map_err(|e| Error::Bind(config.bind_addr, e))?;
    let addr = std_listener
        .local_addr()
        .map_err(|e| Error::Bind(config.bind_addr, e))?;

    let (tx, rx) = oneshot::channel::<()>();
    let handle_tls = Arc::new(tls);
    let handle = tokio::spawn(async move {
        let handle = axum_server::Handle::new();
        let shutdown_handle = handle.clone();
        tokio::spawn(async move {
            let _ = rx.await;
            shutdown_handle.graceful_shutdown(Some(Duration::from_secs(5)));
        });
        let _ = axum_server::from_tcp_rustls(std_listener, (*handle_tls).clone())
            .handle(handle)
            .serve(app.into_make_service())
            .await;
    });

    Ok(MockHandle {
        addr,
        shutdown: Some(tx),
        handle: Some(handle),
    })
}

pub const MOCK_ELAPSED_HEADER: &str = "x-mock-elapsed-us";
