//! Exporter decorator that finalizes ambiguous span statuses before export.
//!
//! Per OTel spec, `Status::Unset` means "no status was explicitly set" — but
//! many trace UIs (Arize, Honeycomb, Tempo) display `Unset` as a third visual
//! state distinct from success, instead of green-success. Spans that completed
//! without error end up looking ambiguous.
//!
//! This wrapper rewrites `Status::Unset` to `Status::Ok` immediately before
//! the inner exporter sees the span. `Status::Ok` and `Status::Error` pass
//! through unchanged; the wrapper is a no-op for spans that already had a
//! status set explicitly.
//!
//! Ports `tensorzero-core/src/observability/exporter_wrapper.rs:36-48`.

use opentelemetry::trace::Status;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::trace::{SpanData, SpanExporter};
use std::future::Future;

/// Wraps a `SpanExporter`, rewriting `Status::Unset` → `Status::Ok` just
/// before each batch is exported.
#[derive(Debug)]
pub struct StatusFinalizingExporter<E> {
    inner: E,
}

impl<E> StatusFinalizingExporter<E> {
    pub fn new(inner: E) -> Self {
        Self { inner }
    }
}

impl<E: SpanExporter> SpanExporter for StatusFinalizingExporter<E> {
    fn export(&self, mut batch: Vec<SpanData>) -> impl Future<Output = OTelSdkResult> + Send {
        for span in &mut batch {
            if matches!(span.status, Status::Unset) {
                span.status = Status::Ok;
            }
        }
        self.inner.export(batch)
    }

    fn shutdown(&mut self) -> OTelSdkResult {
        self.inner.shutdown()
    }

    fn force_flush(&mut self) -> OTelSdkResult {
        self.inner.force_flush()
    }

    fn set_resource(&mut self, resource: &opentelemetry_sdk::Resource) {
        self.inner.set_resource(resource);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::trace::SpanContext;
    use opentelemetry_sdk::trace::{SpanData, SpanEvents, SpanLinks};
    use std::sync::Arc;
    use std::sync::Mutex;

    /// Test exporter that records what it received.
    #[derive(Debug, Clone, Default)]
    struct RecordingExporter {
        captured: Arc<Mutex<Vec<SpanData>>>,
    }

    impl SpanExporter for RecordingExporter {
        async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
            self.captured.lock().unwrap().extend(batch);
            Ok(())
        }
    }

    fn make_span(status: Status) -> SpanData {
        // Construct a minimal SpanData. Fields not set here use defaults
        // appropriate for the test.
        SpanData {
            span_context: SpanContext::empty_context(),
            parent_span_id: opentelemetry::trace::SpanId::INVALID,
            parent_span_is_remote: false,
            span_kind: opentelemetry::trace::SpanKind::Internal,
            name: "test".into(),
            start_time: std::time::SystemTime::now(),
            end_time: std::time::SystemTime::now(),
            attributes: Vec::new(),
            dropped_attributes_count: 0,
            events: SpanEvents::default(),
            links: SpanLinks::default(),
            status,
            instrumentation_scope: opentelemetry::InstrumentationScope::default(),
        }
    }

    #[tokio::test]
    async fn unset_is_rewritten_to_ok() {
        let inner = RecordingExporter::default();
        let captured = inner.captured.clone();
        let wrapper = StatusFinalizingExporter::new(inner);
        wrapper
            .export(vec![make_span(Status::Unset)])
            .await
            .unwrap();
        let batch = captured.lock().unwrap();
        assert_eq!(batch.len(), 1);
        assert!(matches!(batch[0].status, Status::Ok));
    }

    #[tokio::test]
    async fn explicit_ok_passes_through() {
        let inner = RecordingExporter::default();
        let captured = inner.captured.clone();
        let wrapper = StatusFinalizingExporter::new(inner);
        wrapper.export(vec![make_span(Status::Ok)]).await.unwrap();
        assert!(matches!(captured.lock().unwrap()[0].status, Status::Ok));
    }

    #[tokio::test]
    async fn error_passes_through() {
        let inner = RecordingExporter::default();
        let captured = inner.captured.clone();
        let wrapper = StatusFinalizingExporter::new(inner);
        let err_status = Status::error("upstream 503");
        wrapper.export(vec![make_span(err_status)]).await.unwrap();
        match &captured.lock().unwrap()[0].status {
            Status::Error { description } => {
                assert_eq!(description.as_ref(), "upstream 503");
            }
            other => panic!("expected Status::Error, got {other:?}"),
        }
    }
}
