//! In-process OpenAI-shaped mock upstream.
//!
//! Two response modes, branched on the `stream` field of the inbound JSON body:
//!
//! - **Unary** (`stream: false` or absent) — fixed JSON `chat.completion`
//!   payload, content-type `application/json`.
//! - **SSE** (`stream: true`) — `text/event-stream` body with N
//!   `chat.completion.chunk` events followed by `data: [DONE]`. This is the
//!   default mode for real OpenAI / Anthropic LLM calls in production.
//!
//! Both modes set `x-mock-elapsed-us` on the response headers (the handler's
//! own measured wall time) so the load tester can derive
//! `overhead = total_e2e − mock_elapsed_us` per request.
//!
//! Optional per-request sleep simulates upstream LLM latency.

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::sleep;

const UNARY_BODY: &str = r#"{"id":"mock","object":"chat.completion","model":"mock","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;

/// Number of `chat.completion.chunk` SSE events emitted per streaming
/// response (excluding the terminal `data: [DONE]`).
const SSE_CHUNK_COUNT: usize = 8;

/// One SSE chunk body. Kept short so the stream is dominated by gateway
/// overhead per chunk rather than payload throughput.
const SSE_CHUNK: &str = r#"data: {"id":"mock","object":"chat.completion.chunk","model":"mock","choices":[{"index":0,"delta":{"content":"x"}}]}

"#;

const SSE_FINAL: &str = r#"data: {"id":"mock","object":"chat.completion.chunk","model":"mock","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}

data: [DONE]

"#;

#[derive(Debug, Clone)]
pub struct MockConfig {
    pub bind_addr: SocketAddr,
    /// Optional per-request sleep (simulates upstream latency).
    pub sleep: Option<Duration>,
}

impl Default for MockConfig {
    fn default() -> Self {
        Self {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            sleep: None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("bind {0} failed: {1}")]
    Bind(SocketAddr, std::io::Error),
    #[error("local_addr failed: {0}")]
    LocalAddr(std::io::Error),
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

/// Returns `true` if the inbound body's `stream` field is `true`.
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

/// Spawn the mock on the configured address. Use `127.0.0.1:0` for an
/// OS-assigned port; the actual port is available via [`MockHandle::addr`].
pub async fn spawn(config: MockConfig) -> Result<MockHandle, Error> {
    let state = MockState {
        sleep_dur: config.sleep,
    };
    let app = Router::new().fallback(any(handler)).with_state(state);

    let listener = TcpListener::bind(config.bind_addr)
        .await
        .map_err(|e| Error::Bind(config.bind_addr, e))?;
    let addr = listener.local_addr().map_err(Error::LocalAddr)?;

    let (tx, rx) = oneshot::channel::<()>();
    let handle = tokio::spawn(async move {
        let server = axum::serve(listener, app).with_graceful_shutdown(async move {
            let _ = rx.await;
        });
        let _ = server.await;
    });

    Ok(MockHandle {
        addr,
        shutdown: Some(tx),
        handle: Some(handle),
    })
}

/// Header name on the mock's response carrying the handler-side elapsed
/// microseconds as an unsigned integer. The load tester subtracts this from
/// total end-to-end latency to derive gateway-only overhead.
pub const MOCK_ELAPSED_HEADER: &str = "x-mock-elapsed-us";
