//! Forwarding — *executing* a `Forward` decision against an upstream.
//!
//! The gateway's decision (the Action) is separate from its execution. Executing
//! a `Forward` means relaying to the upstream — and that sits behind the
//! [`Forwarder`] seam on purpose: *how* it relays (pools, TLS, retries) is the
//! impl's business; the gateway depends only on the trait.
//!
//! **Responses stream.** An LLM gateway's job is to get the first token to the
//! client as fast as the upstream produces it, so a [`Response`] body is a
//! [`BodyStream`] — chunks flow through as they arrive (one chunk for a single
//! JSON body, many for SSE). Buffering is a choice the *consumer* makes (e.g. to
//! record), never forced by the seam.

use std::pin::Pin;
use std::sync::Mutex;
use std::task::{Context, Poll};

use async_trait::async_trait;
use futures::{Stream, StreamExt};

use crate::domain::names::StatusCode;
use crate::domain::request::{Method, Request};
use crate::domain::targets::Upstream;

// Body lives in `domain` (the request's wire-bytes); still read as `forward::Body`.
pub use crate::domain::request::Body;

/// A response body delivered as a sequence of byte chunks — one for a unary
/// response, many for an SSE stream. The gateway never buffers the whole body
/// unless a consumer asks (via [`BodyStream::collect`]).
pub struct BodyStream {
    inner: Pin<Box<dyn Stream<Item = Vec<u8>> + Send>>,
}

impl BodyStream {
    /// Wrap any chunk stream.
    pub fn from_stream(s: impl Stream<Item = Vec<u8>> + Send + 'static) -> Self {
        Self { inner: Box::pin(s) }
    }

    /// A single-chunk body (a unary response, a canned/replayed one).
    pub fn once(bytes: Vec<u8>) -> Self {
        Self::from_stream(futures::stream::once(async move { bytes }))
    }

    /// A single-chunk text body (rejections, error messages).
    pub fn text(s: impl AsRef<str>) -> Self {
        Self::once(s.as_ref().as_bytes().to_vec())
    }

    /// Replay a recorded body **chunk for chunk** — each `Vec<u8>` is one SSE
    /// event (or the single chunk of a unary body). The dual of [`collect_chunks`].
    pub fn from_chunks(chunks: Vec<Vec<u8>>) -> Self {
        Self::from_stream(futures::stream::iter(chunks))
    }

    /// Drain the stream into bytes — what a *consumer* does when it needs the
    /// whole body (a test assertion). Production streaming never calls this.
    pub async fn collect(mut self) -> Vec<u8> {
        let mut out = Vec::new();
        while let Some(chunk) = self.inner.next().await {
            out.extend_from_slice(&chunk);
        }
        out
    }

    /// Drain the stream **preserving chunk boundaries** — what the recorder does to
    /// capture a response faithfully, so replay re-streams the same events (not one
    /// flattened blob). The dual of [`from_chunks`].
    pub async fn collect_chunks(mut self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        while let Some(chunk) = self.inner.next().await {
            out.push(chunk);
        }
        out
    }
}

impl Stream for BodyStream {
    type Item = Vec<u8>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Vec<u8>>> {
        self.inner.as_mut().poll_next(cx)
    }
}

/// What the gateway returns to the client: a status + a streaming body. Not
/// `Clone` (a live stream isn't) — collect it if you need the bytes twice.
pub struct Response {
    pub status: StatusCode,
    pub body: BodyStream,
}

impl Response {
    /// A unary response from status + bytes (the common non-streaming case).
    pub fn unary(status: StatusCode, body: Vec<u8>) -> Self {
        Self { status, body: BodyStream::once(body) }
    }
}

/// The relay seam. The gateway hands a `Forwarder` the request + resolved
/// upstream; the impl performs the actual transport and returns the response.
#[async_trait]
pub trait Forwarder: Send + Sync {
    async fn forward(&self, req: &Request, upstream: &Upstream) -> Response;
}

/// Test double — records every upstream it was asked to dial and returns a fixed
/// canned response. No network. (Stores the canned bytes, not a `Response`, so
/// it can hand out a fresh stream each call.)
pub struct RecordingForwarder {
    status: StatusCode,
    chunks: Vec<Vec<u8>>,
    dialed: Mutex<Vec<Upstream>>,
}

impl RecordingForwarder {
    /// A fake upstream that always returns this status + a unary body.
    pub fn returning(status: StatusCode, body: impl AsRef<str>) -> Self {
        Self {
            status,
            chunks: vec![body.as_ref().as_bytes().to_vec()],
            dialed: Mutex::new(Vec::new()),
        }
    }

    /// A fake upstream that returns a multi-chunk (SSE-shaped) stream — one chunk
    /// per element — to exercise streaming relay + faithful record/replay.
    pub fn returning_stream(status: StatusCode, chunks: &[&str]) -> Self {
        Self {
            status,
            chunks: chunks.iter().map(|c| c.as_bytes().to_vec()).collect(),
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
        Response { status: self.status, body: BodyStream::from_chunks(self.chunks.clone()) }
    }
}

/// The **real** relay: dials the upstream over HTTPS and **streams** its response
/// straight through — the same path for a single JSON body and an SSE stream.
pub struct HttpForwarder {
    client: reqwest::Client,
}

impl Default for HttpForwarder {
    fn default() -> Self {
        Self { client: reqwest::Client::new() }
    }
}

impl HttpForwarder {
    pub fn new() -> Self {
        Self::default()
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

        // Transport failures map to a 502 — a Forwarder never panics the request
        // path, and an error is a status, never spliced into the body bytes.
        let resp = match builder.send().await {
            Ok(r) => r,
            Err(e) => return Response::unary(StatusCode(502), format!("upstream dial failed: {e}").into_bytes()),
        };

        let status = StatusCode(resp.status().as_u16());
        // Stream chunks straight through as they arrive — no buffering.
        let body = resp.bytes_stream().map(|chunk| chunk.map(|b| b.to_vec()).unwrap_or_default());
        Response { status, body: BodyStream::from_stream(body) }
    }
}
