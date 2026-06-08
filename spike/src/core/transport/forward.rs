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
// Headers are the same typed map on the way in and the way out — a faithful relay
// returns the upstream's response headers (content-type, request-id, …) verbatim.
pub use crate::domain::request::Headers;

/// A response body delivered as a sequence of byte chunks — one for a unary
/// response, many for an SSE stream. The gateway never buffers the whole body
/// unless a consumer asks (via [`BodyStream::collect`]).
pub struct BodyStream {
    // Chunks carry a `Result`: a mid-stream upstream failure is a real `Err`, propagated
    // to the client (the connection breaks) — NOT swallowed into a clean EOF that would
    // serve a truncated body as a 200, the worst failure mode for an LLM relay.
    inner: Pin<Box<dyn Stream<Item = std::io::Result<Vec<u8>>> + Send>>,
}

impl BodyStream {
    /// Wrap an **infallible** chunk stream (a replay, a mock, a canned body) — each chunk
    /// is `Ok`. The producer can't fail, so there's nothing to propagate.
    pub fn from_stream(s: impl Stream<Item = Vec<u8>> + Send + 'static) -> Self {
        Self { inner: Box::pin(s.map(Ok)) }
    }

    /// Wrap a **fallible** chunk stream (the real upstream relay, the post-effect tee) —
    /// a mid-stream `Err` flows to the client instead of a silent truncation.
    pub fn from_try_stream(s: impl Stream<Item = std::io::Result<Vec<u8>>> + Send + 'static) -> Self {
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

    /// Drain the stream into a flat byte buffer — what a *consumer* does when it needs the whole
    /// body (a **test assertion** drains it to compare). Production streaming never calls this; the
    /// production buffered paths use the fallible [`collect_chunks`](Self::collect_chunks), which
    /// REPORTS a mid-stream error so the caller can 502. This one is intentionally lenient — it
    /// stops at the first error and returns what arrived — because its only callers are test drains
    /// that assert on the bytes, not on stream health.
    pub async fn collect(mut self) -> Vec<u8> {
        let mut out = Vec::new();
        while let Some(chunk) = self.inner.next().await {
            match chunk {
                Ok(b) => out.extend_from_slice(&b),
                Err(_) => break,
            }
        }
        out
    }

    /// Drain the stream **preserving chunk boundaries** — what the recorder does to
    /// capture a response faithfully, so replay re-streams the same events (not one
    /// flattened blob). The dual of [`from_chunks`]. Stops at the first error.
    /// Returns the chunks AND whether the stream was **truncated by a mid-stream error** — so a
    /// buffered caller (`transform_and_serve`, fan-out `collect_attempt`) can emit an honest error
    /// response (502) instead of a clean, short success. (Deadline-bounding is the caller's job: it
    /// holds the call's `Deadline` and wraps this in `timeout_at`.)
    pub async fn collect_chunks(mut self) -> (Vec<Vec<u8>>, bool) {
        let mut out = Vec::new();
        let mut errored = false;
        while let Some(chunk) = self.inner.next().await {
            match chunk {
                Ok(b) => out.push(b),
                Err(_) => {
                    errored = true;
                    break;
                }
            }
        }
        (out, errored)
    }
}

impl BodyStream {
    /// Carry RAII `guard`s alongside the body so they live until the stream is fully drained,
    /// errors, or is dropped — **not** merely until the headers are produced. The gateway uses this
    /// to hold an admission slot (a concurrency permit) for the WHOLE response: a long SSE keeps
    /// counting as in-flight until its last byte, not just until its first. The guard is opaque here
    /// (`Send + 'static`) so transport stays decoupled from what's being held.
    pub fn holding<G: Send + Unpin + 'static>(self, guard: G) -> Self {
        Self::from_try_stream(Holding { inner: self, _guard: guard })
    }
}

impl Stream for BodyStream {
    type Item = std::io::Result<Vec<u8>>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}

/// A body that owns a RAII guard for its lifetime — yields the inner stream's chunks unchanged and
/// drops `_guard` when the stream ends or is dropped. (`BodyStream` is `Unpin`, so delegation is a
/// simple `poll_next_unpin`.) See [`BodyStream::holding`].
struct Holding<G> {
    inner: BodyStream,
    _guard: G,
}

impl<G: Send + Unpin> Stream for Holding<G> {
    type Item = std::io::Result<Vec<u8>>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inner.poll_next_unpin(cx)
    }
}

/// What the gateway returns to the client: a status, the upstream's response
/// **headers** (relayed verbatim — content-type, request-id, rate-limit, …), and
/// a streaming body. Not `Clone` (a live stream isn't) — collect it if you need
/// the bytes twice.
pub struct Response {
    pub status: StatusCode,
    pub headers: Headers,
    pub body: BodyStream,
}

impl Response {
    /// A unary response from status + bytes, no headers (gateway-originated
    /// errors/rejections — there's no upstream whose headers to relay).
    pub fn unary(status: StatusCode, body: Vec<u8>) -> Self {
        Self { status, headers: Headers::default(), body: BodyStream::once(body) }
    }

    /// Hold a RAII `guard` for the response's whole body lifetime (see [`BodyStream::holding`]) —
    /// the gateway attaches the admission slot here so the concurrency permit releases on body EOF,
    /// not at headers.
    pub fn hold<G: Send + Unpin + 'static>(mut self, guard: G) -> Self {
        self.body = self.body.holding(guard);
        self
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
    headers: Headers,
    chunks: Vec<Vec<u8>>,
    dialed: Mutex<Vec<Upstream>>,
}

impl RecordingForwarder {
    /// A fake upstream that always returns this status + a unary body.
    pub fn returning(status: StatusCode, body: impl AsRef<str>) -> Self {
        Self {
            status,
            headers: Headers::default(),
            chunks: vec![body.as_ref().as_bytes().to_vec()],
            dialed: Mutex::new(Vec::new()),
        }
    }

    /// Give the canned response a header (e.g. `content-type: text/event-stream`)
    /// so a test can assert the relay returns it. Chainable.
    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers = self.headers.iter().chain(std::iter::once((name, value))).collect();
        self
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
        Response {
            status: self.status,
            headers: self.headers.clone(),
            body: BodyStream::from_chunks(self.chunks.clone()),
        }
    }
}

/// The **real** relay: dials the upstream over HTTPS and **streams** its response
/// straight through — the same path for a single JSON body and an SSE stream.
pub struct HttpForwarder {
    client: reqwest::Client,
}

impl Default for HttpForwarder {
    fn default() -> Self {
        // A connect timeout so a black-holed upstream can't hang the relay forever. NOTE:
        // no overall request timeout — LLM streams are long-lived, so a blanket timeout
        // would kill legitimate completions; the right control is an idle/first-byte
        // timeout, not a total one.
        // TODO(prod-client): connection pool sizing, retries/backoff, idle-stream timeout,
        // and per-provider TLS/proxy config all belong here — they ride behind the
        // `Forwarder` seam (this struct), so adding them touches nothing else.
        let client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap_or_default();
        Self { client }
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
        // The origin is `https://<host>` by default; a re-host (`base_url`) may
        // carry its OWN scheme (`http://vllm.internal`, or a localhost test mock),
        // in which case we honor it verbatim instead of forcing https.
        let host = upstream.host.as_str();
        let origin = if host.contains("://") { host.to_string() } else { format!("https://{host}") };
        // Relay the resolved path AND the caller's query string verbatim.
        let url = match &req.query {
            Some(q) => format!("{origin}{}?{}", upstream.path.as_str(), q),
            None => format!("{origin}{}", upstream.path.as_str()),
        };

        let mut builder = self.client.request(reqwest_method(req.method), &url);
        for (name, value) in req.headers.iter() {
            builder = builder.header(name, value);
        }
        builder = builder.body(req.body.0.clone());

        // Transport failures map to a 502 — a Forwarder never panics the request path, and an error
        // is a status, never spliced into the body bytes. The client gets a GENERIC message (R15):
        // the raw error can carry internal hostnames/ports/TLS detail, so it's logged server-side and
        // never echoed to the caller.
        let resp = match builder.send().await {
            Ok(r) => r,
            Err(e) => {
                eprintln!("[forward] upstream dial failed for {url}: {e}");
                return Response::unary(StatusCode(502), b"upstream request failed".to_vec());
            }
        };

        let status = StatusCode(resp.status().as_u16());
        // Capture the upstream's response headers BEFORE `bytes_stream` consumes
        // the response — relay them verbatim (UTF-8 values; the rare non-text
        // header is skipped, same as ingress). content-type rides along, so SSE
        // stays SSE to the client.
        let headers: Headers = resp
            .headers()
            .iter()
            .filter_map(|(k, v)| v.to_str().ok().map(|v| (k.as_str(), v)))
            .collect();
        // Stream chunks straight through as they arrive — no buffering. A mid-stream
        // transport error becomes a real `Err` chunk: it propagates to the client and
        // breaks the body, rather than ending in a clean EOF that would serve a
        // truncated-but-200 response (the worst failure mode for an LLM relay). The
        // status line is already on the wire by then, so the signal IS the broken stream.
        let body = resp.bytes_stream().map(|chunk| {
            chunk
                .map(|b| b.to_vec())
                .map_err(|e| std::io::Error::other(format!("upstream stream error mid-body: {e}")))
        });
        Response { status, headers, body: BodyStream::from_try_stream(body) }
    }
}
