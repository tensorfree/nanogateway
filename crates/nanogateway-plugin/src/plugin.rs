//! The [`Plugin`] trait every pipeline extension implements.
//!
//! One trait, optional methods (default no-ops), phase-driven dispatch.
//! A plugin declares which phases it participates in via [`Plugin::phases`];
//! the chain only calls the methods for declared phases, so the cost of
//! unsubscribed surface area is zero.

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::stream::BoxStream;
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};

use crate::ctx::RequestCtx;

/// Lifecycle phases a plugin can subscribe to.
///
/// `#[non_exhaustive]` so adding phases later doesn't break downstream
/// `match` arms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Phase {
    /// Runs after auth populates `ctx.identity` but before the upstream
    /// call. Plugins MAY mutate `ctx.request` (headers, tags) and either
    /// return `Decision::Continue` (propagating mutations) or
    /// `Decision::Respond` (short-circuiting with a synthesised
    /// response).
    PostAuth,
    /// Plugin observes each upstream-response chunk as it streams to the
    /// client. The chunk has ALREADY been forwarded; this is observe-only.
    /// Used by VCR record, OTel response parsing, response audit, etc.
    /// The chain only sets up the tee when at least one plugin subscribes.
    OnResponseChunk,
    /// Plugin runs after the response stream completes (either cleanly or
    /// due to client disconnect). Receives a [`ResponseSummary`] with the
    /// status, headers, and total bytes observed. Used by VCR to commit
    /// the cassette, by OTel to finalize the span, etc.
    OnResponseEnd,
}

/// The verdict a plugin returns from [`Plugin::on_request`].
#[derive(Debug)]
pub enum Decision {
    /// Continue to the next plugin / upstream call. Any mutations the
    /// plugin made to `ctx.request` / `ctx.tags` are propagated to the
    /// outbound request.
    Continue,
    /// Short-circuit the chain with a synthesised response. Used for
    /// denial (HTTP 429, 503, …), cassette replay, cached responses, etc.
    /// `body` can be a buffered `Bytes` (small synthesised payloads) or a
    /// streamed body (cassette replay re-emits the recorded SSE chunks
    /// with original timing).
    Respond {
        status: StatusCode,
        headers: Vec<(HeaderName, HeaderValue)>,
        body: ResponseBody,
    },
}

/// Body shape a plugin can return from `Decision::Respond`.
pub enum ResponseBody {
    /// Already in memory. Cheap; used for error responses, small replays,
    /// rate-limit JSON, etc.
    Buffered(Bytes),
    /// Async stream of byte chunks. Used by cassette replay to re-emit
    /// SSE with original inter-chunk delays. The chain wraps this in
    /// `axum::body::Body` and ships it to the client.
    Stream(BoxStream<'static, Result<Bytes, std::io::Error>>),
}

impl std::fmt::Debug for ResponseBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ResponseBody::Buffered(b) => f
                .debug_struct("ResponseBody::Buffered")
                .field("len", &b.len())
                .finish(),
            ResponseBody::Stream(_) => write!(f, "ResponseBody::Stream(<stream>)"),
        }
    }
}

impl From<Bytes> for ResponseBody {
    fn from(b: Bytes) -> Self {
        ResponseBody::Buffered(b)
    }
}

/// Summary of a response after its stream has been fully consumed, handed
/// to plugins subscribed to [`Phase::OnResponseEnd`].
///
/// `body` is `Some(_)` ONLY when at least one plugin asked the chain to
/// buffer the full body (via [`Plugin::wants_buffered_response`]).
/// Otherwise it's `None` and plugins observe via per-chunk callbacks.
pub struct ResponseSummary<'a> {
    pub status: StatusCode,
    pub headers: &'a HeaderMap,
    pub bytes_seen: usize,
    pub body: Option<&'a Bytes>,
}

/// The trait every pipeline plugin implements.
///
/// Plugins are constructed once at startup (or on config reload), shared
/// across the request handler via `Arc<dyn Plugin>`, and invoked from
/// [`crate::PluginChain`] in declared order at each phase.
#[async_trait]
pub trait Plugin: Send + Sync + 'static {
    fn id(&self) -> &str;

    /// Phases this plugin participates in. The chain only calls the
    /// method for declared phases.
    fn phases(&self) -> &[Phase];

    /// `true` if this plugin needs the request body buffered into
    /// `ctx.request.body` before `on_request` fires. Default `false` —
    /// rate-limit, auth, and most pre-flight policy plugins don't need
    /// the body. VCR sets this to `true` so it can hash and persist the
    /// request body.
    fn wants_buffered_request(&self) -> bool {
        false
    }

    /// `true` if this plugin needs the full response body buffered before
    /// `on_response_end` fires. Default `false` — most plugins use the
    /// per-chunk callback and don't need the whole body. VCR's record
    /// path overrides this when it wants to commit a single buffered
    /// JSON cassette; chunk-tee plus end-of-stream accumulation also
    /// works and is cheaper.
    fn wants_buffered_response(&self) -> bool {
        false
    }

    // ---- Phase::PostAuth ----

    /// Default: pass-through. Override for request-side plugins.
    async fn on_request(&self, ctx: &mut RequestCtx, phase: Phase) -> Decision {
        let _ = (ctx, phase);
        Decision::Continue
    }

    // ---- Phase::OnResponseChunk ----

    /// Called once per response chunk for plugins subscribed to
    /// [`Phase::OnResponseChunk`]. The chunk has already been forwarded
    /// to the client by the time this fires (observation, not mutation).
    /// Default: no-op.
    async fn on_response_chunk(&self, ctx: &mut RequestCtx, chunk: &Bytes) {
        let _ = (ctx, chunk);
    }

    // ---- Phase::OnResponseEnd ----

    /// Called once after the response stream completes (or client
    /// disconnects). Plugins finalize spans, commit cassettes, record
    /// metrics, etc. here. Default: no-op.
    async fn on_response_end(&self, ctx: &mut RequestCtx, summary: &ResponseSummary<'_>) {
        let _ = (ctx, summary);
    }
}
