//! Gateway-overhead tracking middleware.
//!
//! Records `nanogateway_inference_latency_overhead_seconds` — total request
//! wall time minus the union of all egress HTTP intervals — as a Prometheus
//! histogram. The arithmetic is owned by `tensorzero_overhead::OverheadTimingLayer`,
//! which is registered on the global tracing subscriber by `nanogateway-otel`.
//! This module's job is to:
//!
//! 1. Open a per-request **tracking span** carrying the
//!    `tensorzero.overhead.track` attribute, so the overhead layer attaches
//!    its accumulator to that span.
//! 2. Run the downstream handler under that span.
//! 3. Wrap the response body so the elapsed time is recorded the moment the
//!    last frame is sent — *not* on body drop. This keeps any post-response
//!    background work (e.g. parse-and-record) out of the numerator.
//!
//! Egress spans (the upstream HTTP calls made via `tensorzero-http`) are
//! already tagged `tensorzero.overhead.external_span = true` upstream, so
//! the layer subtracts them automatically; this module does not touch the
//! egress side.
//!
//! The tracking span uses `target = "tensorzero.overhead"` and a
//! `tensorzero.overhead.*` field — both rejected by `accept_for_otel` in
//! `nanogateway-otel`, so the span never reaches the OTel exporter. It is
//! observed only by the overhead layer (which has no per-layer filter).

use axum::body::Body;
use axum::extract::Request;
use axum::middleware::Next;
use axum::response::Response;
use bytes::Bytes;
use http_body::{Body as HttpBody, Frame, SizeHint};
use metrics::Label;
use std::cell::Cell;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Instant;
use tensorzero_overhead::{OverheadSpanExt, TENSORZERO_TRACK_OVERHEAD_ATTRIBUTE_NAME};
use tracing::{Instrument, Level, Span};

/// Mounts onto the proxy router (NOT the `/metrics` route) via
/// [`axum::middleware::from_fn`].
///
/// The middleware sits *inside* `http_trace_middleware`, so the SERVER span
/// is a descendant of the tracking span at the tracing level — sufficient
/// for `OverheadTimingLayer::on_close` to walk parent chains from any egress
/// span up to this tracking span as ancestor.
pub async fn overhead_tracking_middleware(request: Request, next: Next) -> Response {
    let start = Instant::now();

    // The provider sits after the `/v1/proxy/` namespace prefix —
    // `provider_route_segment` in `nanogateway-otel/src/middleware.rs`
    // uses the same convention. The value is captured before the handler
    // runs so it stays available even if the handler short-circuits (e.g.
    // unmapped provider returns 404).
    let provider = provider_from_proxy_path(request.uri().path()).map(str::to_owned);

    let tracking_span = tracing::span!(
        target: "tensorzero.overhead",
        Level::DEBUG,
        "request_overhead_tracking",
        { TENSORZERO_TRACK_OVERHEAD_ATTRIBUTE_NAME } = true,
    );

    let response = next.run(request).instrument(tracking_span.clone()).await;

    let labels = provider.map(|p| vec![Label::new("gen_ai.provider.name", p)]);

    response.map(|body| Body::new(OverheadBody::new(body, tracking_span, start, labels)))
}

/// Response-body wrapper that records the overhead histogram on a clean
/// end-of-body. Mirrors the `ConnectionDropGuard` + `GuardBodyWrapper`
/// behavior in tensorzero/tensorzero: only normal finishes are recorded —
/// mid-stream client disconnects do NOT update the histogram.
///
/// Recording fires on the FIRST of:
/// - `poll_frame` returning `Poll::Ready(None)` (final frame consumed)
/// - `is_end_stream()` returning `true` (consumer queries terminality
///   without polling — happens for empty bodies)
///
/// The state is taken via interior mutability (`Cell`) so `is_end_stream`'s
/// `&self` signature can still flip the latch. Recording is one-shot: once
/// the state has been taken, subsequent calls are no-ops, matching the
/// underlying layer (`OverheadSpanData` is dropped from the span extension
/// on the first `set_inference_latency_and_record`).
pub struct OverheadBody {
    inner: Body,
    state: Cell<Option<RecordState>>,
}

struct RecordState {
    span: Span,
    start: Instant,
    labels: Option<Vec<Label>>,
}

impl OverheadBody {
    fn new(inner: Body, span: Span, start: Instant, labels: Option<Vec<Label>>) -> Self {
        Self {
            inner,
            state: Cell::new(Some(RecordState {
                span,
                start,
                labels,
            })),
        }
    }

    fn mark_finished(&self) {
        if let Some(state) = self.state.take() {
            state
                .span
                .set_inference_latency_and_record(state.start.elapsed(), state.labels);
        }
    }
}

impl HttpBody for OverheadBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.as_mut().get_mut();
        let result = Pin::new(&mut this.inner).poll_frame(cx);
        if matches!(result, Poll::Ready(None)) {
            this.mark_finished();
        }
        result
    }

    fn is_end_stream(&self) -> bool {
        let end = self.inner.is_end_stream();
        if end {
            self.mark_finished();
        }
        end
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// Provider segment from a proxy path of the form
/// `/v1/proxy/{provider}/...`, or `None` when the prefix is absent or the
/// provider slot is empty. Mirrors `provider_route_segment` in
/// `nanogateway-otel/src/middleware.rs`.
fn provider_from_proxy_path(path: &str) -> Option<&str> {
    let trimmed = path.strip_prefix("/v1/proxy/")?;
    let seg = match trimmed.find('/') {
        Some(idx) => &trimmed[..idx],
        None => trimmed,
    };
    (!seg.is_empty()).then_some(seg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_from_proxy_path_extracts_provider() {
        assert_eq!(
            provider_from_proxy_path("/v1/proxy/openai/v1/chat"),
            Some("openai")
        );
        assert_eq!(
            provider_from_proxy_path("/v1/proxy/anthropic"),
            Some("anthropic")
        );
        assert_eq!(
            provider_from_proxy_path("/v1/proxy/aws_bedrock/model/foo"),
            Some("aws_bedrock")
        );
    }

    #[test]
    fn provider_from_proxy_path_none_for_root() {
        assert_eq!(provider_from_proxy_path("/v1/proxy/"), None);
        assert_eq!(provider_from_proxy_path("/"), None);
        assert_eq!(provider_from_proxy_path(""), None);
        assert_eq!(provider_from_proxy_path("/v1/proxy///"), None);
    }

    #[test]
    fn provider_from_proxy_path_none_without_prefix() {
        // Legacy unprefixed paths no longer map to a provider label.
        assert_eq!(provider_from_proxy_path("/openai/v1/chat"), None);
        assert_eq!(provider_from_proxy_path("/anthropic"), None);
    }
}
