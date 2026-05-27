//! In-process OTLP/HTTP trace collector for end-to-end tests.
//!
//! Stands up a tiny axum server that implements the
//! [OTLP/HTTP](https://opentelemetry.io/docs/specs/otlp/#otlphttp) trace
//! ingest endpoint (`POST /v1/traces`, `Content-Type: application/x-protobuf`).
//! Captures every received `ExportTraceServiceRequest` into a shared buffer
//! a test can inspect.
//!
//! Two reasons for HTTP/protobuf instead of gRPC:
//!
//! 1. No `tonic` server-stub dependency — opentelemetry-proto's
//!    `gen-tonic-messages` feature alone gives us the prost-decodable
//!    message types, and the wire format on POST bodies is just
//!    `ExportTraceServiceRequest` encoded with prost.
//! 2. The gateway already supports `http/protobuf` as an OTLP protocol
//!    (`OtlpProtocol::HttpProtobuf`), so e2e tests configure
//!    `OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf` and don't need any
//!    test-only code paths in the gateway itself.
//!
//! Gated on the `e2e_tests` feature — production builds skip the
//! `opentelemetry-proto` and `prost` deps entirely. Test-only code, so the
//! workspace's `clippy::panic` lint is locally lifted via `expect`.

#![expect(
    clippy::panic,
    reason = "test-only collector — bind failures should fail loud, not silently degrade"
)]
//!
//! Usage in a test:
//!
//! ```ignore
//! let collector = OtlpTestCollector::start().await;
//! /* point gateway at collector.endpoint(), exercise it, then: */
//! let captured = collector.captured_spans();
//! assert!(captured.iter().any(|rs| /* attribute predicate */));
//! ```

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use opentelemetry_proto::tonic::collector::trace::v1::{
    ExportTraceServiceRequest, ExportTraceServiceResponse,
};
use opentelemetry_proto::tonic::trace::v1::ResourceSpans;
use prost::Message;
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;

/// In-process collector handle. Cloning shares the same captured-spans
/// buffer, so a test can pass one clone into the gateway plumbing and keep
/// another for assertions.
#[derive(Clone, Debug)]
pub struct OtlpTestCollector {
    endpoint: String,
    captured: Arc<Mutex<Vec<ResourceSpans>>>,
    /// Request headers from every export POST, in arrival order. The OTLP
    /// exporter is the only place a `nanogateway-otlp-traces-extra-header-*`
    /// value lands on the wire, so capturing the export request's headers is
    /// the only way an e2e test can observe that feature.
    captured_headers: Arc<Mutex<Vec<HeaderMap>>>,
    /// Holding `Arc<()>` keeps the count below; the server task is only
    /// detected as "live" while the parent collector exists (it doesn't
    /// shut down on drop — kept alive by the tokio runtime — but the
    /// captured-spans buffer outlives the request lifecycle for assertion
    /// after the gateway has flushed and exited).
    _keepalive: Arc<()>,
}

impl OtlpTestCollector {
    /// Bind a fresh OS-assigned port, spawn the receiver task, and return
    /// once the listener is ready.
    pub async fn start() -> Self {
        let captured: Arc<Mutex<Vec<ResourceSpans>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_headers: Arc<Mutex<Vec<HeaderMap>>> = Arc::new(Mutex::new(Vec::new()));
        let state = CollectorState {
            captured: Arc::clone(&captured),
            captured_headers: Arc::clone(&captured_headers),
        };
        // Accept on both the spec path `/v1/traces` (used when callers
        // resolve `OTEL_EXPORTER_OTLP_ENDPOINT` and the SDK appends the
        // signal suffix) and on `/` (used when callers pass a full
        // per-signal URL via `with_endpoint`). The gateway's
        // `build_otlp_exporter` takes the latter path with HTTP/protobuf.
        let app = Router::new()
            .route("/v1/traces", post(receive_traces))
            .route("/", post(receive_traces))
            .with_state(state);

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap_or_else(|e| panic!("collector bind failed: {e}"));
        let port = listener
            .local_addr()
            .unwrap_or_else(|e| panic!("collector local_addr failed: {e}"))
            .port();

        // The endpoint OTLP/HTTP exporters expect is the *base*; they append
        // `/v1/traces` themselves. So we hand back `http://127.0.0.1:<port>`,
        // not the full URL.
        let endpoint = format!("http://127.0.0.1:{port}");

        tokio::spawn(async move {
            // `axum::serve` returns Err only if the listener fails; in tests
            // we just let it run for the duration of the test process.
            let _ = axum::serve(listener, app).await;
        });

        Self {
            endpoint,
            captured,
            captured_headers,
            _keepalive: Arc::new(()),
        }
    }

    /// `OTEL_EXPORTER_OTLP_ENDPOINT` value to hand to the gateway when the
    /// SDK's signal-suffix-appending behavior is in play. Base URL only.
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Full per-signal URL (`<base>/v1/traces`). Use this when the gateway
    /// passes the env var straight to `with_endpoint` (no suffix appended)
    /// — which the current `build_otlp_exporter` path does. Returns an
    /// owned `String` because `format!` allocates fresh.
    pub fn traces_url(&self) -> String {
        format!("{}/v1/traces", self.endpoint)
    }

    /// Snapshot of every `ResourceSpans` payload received so far. Returned
    /// `Vec` is owned; the internal buffer is unchanged so assertions can
    /// re-read.
    pub fn captured_spans(&self) -> Vec<ResourceSpans> {
        match self.captured.lock() {
            Ok(g) => g.clone(),
            Err(p) => p.into_inner().clone(),
        }
    }

    /// Snapshot of the HTTP request headers from every export POST received,
    /// in arrival order. Each entry is one export call's request head. Used to
    /// assert that a `nanogateway-otlp-traces-extra-header-*` header sent to the
    /// gateway rode along on the OTLP export request to this collector.
    pub fn captured_request_headers(&self) -> Vec<HeaderMap> {
        match self.captured_headers.lock() {
            Ok(g) => g.clone(),
            Err(p) => p.into_inner().clone(),
        }
    }

    /// Total number of `ExportTraceServiceRequest` payloads ingested.
    /// One export call from the SDK can carry several `ResourceSpans`, so
    /// this is *not* the same as `captured_spans().len()`. Useful for
    /// `wait_for_exports` polling.
    pub fn captured_count(&self) -> usize {
        match self.captured.lock() {
            Ok(g) => g.len(),
            Err(p) => p.into_inner().len(),
        }
    }

    /// Wait until at least `n` `ResourceSpans` have been captured, or the
    /// deadline elapses. Returns whether the threshold was hit. Polling
    /// avoids needing a notify-channel — the OTLP SDK exporter doesn't
    /// expose flush-completion synchronously.
    pub async fn wait_for_spans(&self, n: usize, timeout: std::time::Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if self.captured_spans().len() >= n {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
}

#[derive(Clone)]
struct CollectorState {
    captured: Arc<Mutex<Vec<ResourceSpans>>>,
    captured_headers: Arc<Mutex<Vec<HeaderMap>>>,
}

async fn receive_traces(
    State(state): State<CollectorState>,
    // `HeaderMap` is a borrowing-free extractor, so it must precede the
    // body-consuming `Bytes` in the argument list.
    headers: HeaderMap,
    body: Bytes,
) -> Result<axum::response::Response, StatusCode> {
    if let Ok(mut g) = state.captured_headers.lock() {
        g.push(headers);
    }
    let req = ExportTraceServiceRequest::decode(body).map_err(|_| StatusCode::BAD_REQUEST)?;
    if let Ok(mut g) = state.captured.lock() {
        g.extend(req.resource_spans);
    }
    // Spec requires a protobuf-encoded `ExportTraceServiceResponse`;
    // empty body is the success case (no partial failure).
    let resp = ExportTraceServiceResponse::default();
    let mut buf = Vec::with_capacity(resp.encoded_len());
    resp.encode(&mut buf)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok((
        StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, "application/x-protobuf")],
        buf,
    )
        .into_response())
}

// Note: integration coverage for this collector lives in
// `nanogateway/tests/e2e/otel.rs`, which exercises the full path of
// gateway → OTLP/HTTP exporter → this collector → assertions. A unit
// test here would just prove the protobuf decode wiring works, which is
// already exercised end-to-end when the e2e suite runs.
