//! In-process OTLP trace collector for end-to-end tests.
//!
//! A collector serves exactly one of the two OTLP transports the gateway
//! supports — chosen at construction so a test never binds a port it won't use:
//!
//! 1. **OTLP/HTTP** ([`OtlpTestCollector::start`]) — an axum server
//!    implementing the
//!    [OTLP/HTTP](https://opentelemetry.io/docs/specs/otlp/#otlphttp) ingest
//!    endpoint (`POST /v1/traces`, `Content-Type: application/x-protobuf`). The
//!    request body is just an `ExportTraceServiceRequest` encoded with prost.
//!    Selected by `OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf` against
//!    [`OtlpTestCollector::traces_url`].
//! 2. **OTLP/gRPC** ([`OtlpTestCollector::start_grpc`]) — a `tonic` server
//!    implementing the generated `TraceService` stub. This is the gateway's
//!    *default* transport (`OtlpProtocol::Grpc`, i.e. no
//!    `OTEL_EXPORTER_OTLP_PROTOCOL` set, or `=grpc`), dialed at
//!    [`OtlpTestCollector::grpc_endpoint`].
//!
//! Both decode into the same `ExportTraceServiceRequest` message type
//! (opentelemetry-proto) and land every received `ResourceSpans` in the same
//! shape of capture buffer — so a test asserts on identical span trees whichever
//! transport it picked.
//!
//! Gated on the `e2e_tests` feature — production builds skip the
//! `opentelemetry-proto` / `prost` / `tonic` (server) deps entirely. The gRPC
//! server stub comes from `opentelemetry-proto/gen-tonic`, layered on top of
//! the workspace's message-only `gen-tonic-messages` baseline by that same
//! feature. Test-only code, so the workspace's `clippy::panic` lint is locally
//! lifted via `expect`.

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
use opentelemetry_proto::tonic::collector::trace::v1::trace_service_server::{
    TraceService, TraceServiceServer,
};
use opentelemetry_proto::tonic::collector::trace::v1::{
    ExportTraceServiceRequest, ExportTraceServiceResponse,
};
use opentelemetry_proto::tonic::trace::v1::ResourceSpans;
use prost::Message;
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tonic::transport::Server;
use tonic::transport::server::TcpIncoming;

/// In-process collector handle. Cloning shares the same captured-spans
/// buffer, so a test can pass one clone into the gateway plumbing and keep
/// another for assertions.
#[derive(Clone, Debug)]
pub struct OtlpTestCollector {
    /// Base URL (`http://127.0.0.1:<port>`) of whichever single server this
    /// collector started — the axum HTTP receiver ([`start`](Self::start)) or
    /// the `tonic` gRPC receiver ([`start_grpc`](Self::start_grpc)). Surfaced
    /// to callers transport-appropriately by [`traces_url`](Self::traces_url)
    /// (HTTP, with the `/v1/traces` suffix) and
    /// [`grpc_endpoint`](Self::grpc_endpoint) (gRPC, base as-is).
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
    /// Bind a fresh OS-assigned port for the OTLP/HTTP (axum) receiver, spawn
    /// it, and return once the listener is ready. Only the HTTP server is
    /// started — point the gateway at [`traces_url`](Self::traces_url) with
    /// `OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf`. For gRPC use
    /// [`start_grpc`](Self::start_grpc).
    ///
    /// # Panics
    ///
    /// Panics if the OTLP/HTTP receiver cannot bind a port or read its local
    /// address.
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

    /// OTLP/gRPC counterpart of [`start`](Self::start): bind a fresh
    /// OS-assigned port for the `tonic` receiver, spawn it, and return once it
    /// is bound. Only the gRPC server is started — point the gateway at
    /// [`grpc_endpoint`](Self::grpc_endpoint) with
    /// `OTEL_EXPORTER_OTLP_PROTOCOL=grpc`.
    ///
    /// # Panics
    ///
    /// Panics if the OTLP/gRPC receiver address is invalid or the listener
    /// cannot bind a port or read its local address.
    pub fn start_grpc() -> Self {
        let captured: Arc<Mutex<Vec<ResourceSpans>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_headers: Arc<Mutex<Vec<HeaderMap>>> = Arc::new(Mutex::new(Vec::new()));
        let service = GrpcCollector {
            captured: Arc::clone(&captured),
            captured_headers: Arc::clone(&captured_headers),
        };
        // `TcpIncoming` wraps the listener so `serve_with_incoming` can drive
        // it, and `local_addr` reports the port the OS picked. Cleartext
        // HTTP/2 (h2c): the gRPC exporter dials `http://...` without TLS, and a
        // plain TCP `tonic` server speaks the same.
        let addr = "127.0.0.1:0"
            .parse()
            .unwrap_or_else(|e| panic!("invalid collector grpc addr: {e}"));
        let incoming =
            TcpIncoming::bind(addr).unwrap_or_else(|e| panic!("collector grpc bind failed: {e}"));
        let port = incoming
            .local_addr()
            .unwrap_or_else(|e| panic!("collector grpc local_addr failed: {e}"))
            .port();

        // The OTLP/gRPC exporter dials this base directly — no `/v1/traces`
        // suffix, unlike the HTTP path.
        let endpoint = format!("http://127.0.0.1:{port}");

        tokio::spawn(async move {
            // Like the axum task, this returns only when the listener dies; we
            // let it run for the lifetime of the test process.
            let _ = Server::builder()
                .add_service(TraceServiceServer::new(service))
                .serve_with_incoming(incoming)
                .await;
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

    /// `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` value for the OTLP/gRPC exporter
    /// (`OTEL_EXPORTER_OTLP_PROTOCOL=grpc`). The gRPC exporter dials this base
    /// URL directly — no `/v1/traces` suffix. Only meaningful on a collector
    /// built via [`start_grpc`](Self::start_grpc).
    pub fn grpc_endpoint(&self) -> &str {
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

/// `tonic` service backing the OTLP/gRPC endpoint. Holds clones of the same
/// `Arc<Mutex<..>>` buffers as the HTTP path so spans received over either
/// transport accumulate together.
#[derive(Clone)]
struct GrpcCollector {
    captured: Arc<Mutex<Vec<ResourceSpans>>>,
    captured_headers: Arc<Mutex<Vec<HeaderMap>>>,
}

#[tonic::async_trait]
impl TraceService for GrpcCollector {
    async fn export(
        &self,
        request: tonic::Request<ExportTraceServiceRequest>,
    ) -> Result<tonic::Response<ExportTraceServiceResponse>, tonic::Status> {
        // gRPC carries the same `tensorzero-otlp-*` values as the HTTP path,
        // just as request metadata rather than HTTP headers; round-trip the
        // ascii metadata back into a `HeaderMap` so `captured_request_headers`
        // is uniform across transports.
        let headers = request.metadata().clone().into_headers();
        if let Ok(mut g) = self.captured_headers.lock() {
            g.push(headers);
        }
        let req = request.into_inner();
        if let Ok(mut g) = self.captured.lock() {
            g.extend(req.resource_spans);
        }
        // tonic frames the gRPC status (success) into the response trailers
        // for us; an empty response message is the no-partial-failure case,
        // same as the HTTP handler.
        Ok(tonic::Response::new(ExportTraceServiceResponse::default()))
    }
}

// Note: integration coverage for this collector lives in
// `nanogateway/tests/e2e/otel.rs`, which exercises the full path of
// gateway → OTLP/HTTP exporter → this collector → assertions. A unit
// test here would just prove the protobuf decode wiring works, which is
// already exercised end-to-end when the e2e suite runs.
