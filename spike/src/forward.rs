//! Forwarding — *executing* a `Forward` decision against an upstream.
//!
//! Chapter 1 has two test layers:
//!   * **inside / logical** — `passthrough::decide` returns the *Action* (the
//!     decision); you assert it with no client and no socket (the scenario
//!     harness). Action production is separate from execution.
//!   * **outside / real** — something must *perform* the `Forward`: relay the
//!     request to the upstream and return its response. That something is a
//!     [`Forwarder`], and it is **a trait on purpose**. *How* it relays —
//!     connection pools, TLS, reqwest/hyper, retries, timeouts — is the impl's
//!     business and WILL change; the gateway depends only on this seam.
//!
//! Production ships an `HttpForwarder` (not in the spike — it'd pull in a real
//! client). Tests use [`RecordingForwarder`] — the Go `httptest.NewRecorder`
//! analog: it records what was dialed and returns a canned response.

use std::io::Write;
use std::sync::Mutex;

use async_trait::async_trait;
use futures::StreamExt;

use crate::domain::names::StatusCode;
use crate::domain::request::{Method, Request};
use crate::domain::targets::Upstream;

// Body lives in `domain` (request + response share one wire-bytes type); the
// passthrough vocabulary still reads it as `forward::Body`.
pub use crate::domain::request::Body;

/// What the gateway returns to the client.
#[derive(Debug, Clone)]
pub struct Response {
    pub status: StatusCode,
    pub body: Body,
}

/// The relay seam. The gateway hands a `Forwarder` the request + resolved
/// upstream; the impl performs the actual transport and returns the response.
#[async_trait]
pub trait Forwarder: Send + Sync {
    async fn forward(&self, req: &Request, upstream: &Upstream) -> Response;
}

/// Test double — records every upstream it
/// was asked to dial and returns a fixed canned response. No network.
pub struct RecordingForwarder {
    canned: Response,
    dialed: Mutex<Vec<Upstream>>,
}

impl RecordingForwarder {
    /// A recorder whose fake upstream always returns this status + body.
    pub fn returning(status: StatusCode, body: impl AsRef<str>) -> Self {
        Self {
            canned: Response { status, body: Body::text(body) },
            dialed: Mutex::new(Vec::new()),
        }
    }

    /// Everything the gateway asked to relay (in order). Empty means the request
    /// was rejected before any upstream was dialed.
    pub fn dialed(&self) -> Vec<Upstream> {
        self.dialed.lock().unwrap().clone()
    }
}

#[async_trait]
impl Forwarder for RecordingForwarder {
    async fn forward(&self, _req: &Request, upstream: &Upstream) -> Response {
        self.dialed.lock().unwrap().push(upstream.clone());
        self.canned.clone()
    }
}

/// The **real** relay: dials the upstream over HTTPS and returns its response.
/// This is the production `Forwarder` — the one piece the spike kept abstract
/// (the trait) now made concrete. It relays the request's OWN headers (the
/// caller's key, passthrough-style); SSE (`text/event-stream`) responses are
/// streamed chunk-by-chunk and reassembled.
pub struct HttpForwarder {
    client: reqwest::Client,
    /// Demo aid: echo each streamed chunk to stdout as it arrives, so a live
    /// SSE call is *visibly* streaming and not buffered.
    echo_stream: bool,
}

impl Default for HttpForwarder {
    fn default() -> Self {
        Self { client: reqwest::Client::new(), echo_stream: false }
    }
}

impl HttpForwarder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Print each SSE chunk live (for the streaming examples).
    pub fn echoing(mut self) -> Self {
        self.echo_stream = true;
        self
    }
}

fn reqwest_method(m: Method) -> reqwest::Method {
    match m {
        Method::Get => reqwest::Method::GET,
        Method::Post => reqwest::Method::POST,
        Method::Put => reqwest::Method::PUT,
        Method::Patch => reqwest::Method::PATCH,
        Method::Delete => reqwest::Method::DELETE,
        Method::Head => reqwest::Method::HEAD,
        Method::Options => reqwest::Method::OPTIONS,
    }
}

#[async_trait]
impl Forwarder for HttpForwarder {
    async fn forward(&self, req: &Request, upstream: &Upstream) -> Response {
        let url = format!("https://{}{}", upstream.host.as_str(), upstream.path.as_str());

        let mut builder = self.client.request(reqwest_method(req.method), &url);
        for (name, value) in req.headers.iter() {
            builder = builder.header(name, value);
        }
        builder = builder.body(req.body.0.clone());

        // Transport failures map to a 502 — the gateway always answers with a
        // Response (a Forwarder never panics the request path).
        let resp = match builder.send().await {
            Ok(r) => r,
            Err(e) => {
                return Response { status: StatusCode(502), body: Body::text(format!("upstream dial failed: {e}")) };
            }
        };

        let status = StatusCode(resp.status().as_u16());

        // Stream the body. Works for both a single JSON response (one chunk) and
        // an SSE stream (many `data:` chunks) — one code path.
        let mut stream = resp.bytes_stream();
        let mut buf = Vec::new();
        while let Some(next) = stream.next().await {
            match next {
                Ok(chunk) => {
                    if self.echo_stream {
                        print!("{}", String::from_utf8_lossy(&chunk));
                        let _ = std::io::stdout().flush();
                    }
                    buf.extend_from_slice(&chunk);
                }
                Err(e) => {
                    buf.extend_from_slice(format!("\n[stream error: {e}]").as_bytes());
                    break;
                }
            }
        }
        Response { status, body: Body(buf) }
    }
}
