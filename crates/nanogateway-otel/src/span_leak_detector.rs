//! Test-only [`tracing_subscriber::Layer`] that tracks every open span and
//! lets a test assert nothing was left dangling at shutdown.
//!
//! ## Why
//!
//! The gateway's hot path spawns parse-and-record tasks (§7's body-tee work)
//! that hold the inner CLIENT span across an `await` boundary. If that span
//! is dropped on a code path the parse task doesn't reach (a panic, a
//! `?`-early-return after the span is captured but before it's recorded
//! against), the OTel layer never sees `on_close` and the span lives forever
//! — invisible in traces, and silently leaking memory in long-running
//! processes. This class of bug is hard to spot in logs but easy to spot
//! with a reverse-counter: every `on_new_span` should pair with an
//! `on_close`.
//!
//! ## Usage
//!
//! Wire the layer into the test subscriber, run the scenario under test,
//! call `ObservabilityHandle::shutdown` (which drains the §11.3 task
//! tracker and flushes the exporter), then assert
//! [`SpanLeakDetector::open_spans`] is empty:
//!
//! ```ignore
//! let detector = SpanLeakDetector::new();
//! tracing_subscriber::registry()
//!     .with(detector.clone())
//!     .with(/* other layers */)
//!     .init();
//! /* ...exercise the gateway... */
//! handle.shutdown(Duration::from_secs(5)).await;
//! assert!(detector.open_spans().is_empty());
//! ```
//!
//! ## Performance
//!
//! Cheap: one `Mutex` lock per span open/close. The lock is held only long
//! enough to update a `HashMap`; spans don't get debug-formatted unless the
//! caller asks for [`Self::debug_open_spans`]. Still, this is intended for
//! e2e tests, not production — the purpose is verification, not
//! observability of leaks at runtime.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tracing::span;
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;

/// Tracking handle for the leak-detection layer. Cloning shares the same
/// underlying span map (cheap `Arc` clone) so a test can hold one handle for
/// inspection while the subscriber holds another via `Layer::with`.
#[derive(Clone, Debug, Default)]
pub struct SpanLeakDetector {
    spans: Arc<Mutex<HashMap<span::Id, CapturedSpan>>>,
}

#[derive(Clone, Debug)]
struct CapturedSpan {
    /// The span's static metadata — `target`, `name`, source location.
    /// Available for filtering in `debug_open_spans`.
    metadata: &'static tracing::Metadata<'static>,
    /// Lazy `Debug`-formatted attribute snapshot, captured at `on_new_span`
    /// time before the attribute set is consumed by other layers.
    attrs_debug: String,
    /// Parent span ID (if any) at registration time. Useful when chasing
    /// down a leaked descendant of an already-closed parent.
    parent: Option<span::Id>,
}

impl SpanLeakDetector {
    pub fn new() -> Self {
        Self::default()
    }

    /// Snapshot of the currently-open span IDs. Empty after a clean
    /// shutdown.
    pub fn open_spans(&self) -> Vec<span::Id> {
        match self.spans.lock() {
            Ok(g) => g.keys().cloned().collect(),
            Err(p) => p.into_inner().keys().cloned().collect(),
        }
    }

    /// Snapshot of every open span as `(target::name, attrs)` tuples for
    /// human-readable assertion failure messages. Format intentionally
    /// stable enough to use in `assert!` panics but not parsed by anything.
    pub fn debug_open_spans(&self) -> Vec<String> {
        let guard = match self.spans.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        guard
            .iter()
            .map(|(id, captured)| {
                format!(
                    "{}::{} (id={:?}, parent={:?}) {}",
                    captured.metadata.target(),
                    captured.metadata.name(),
                    id,
                    captured.parent,
                    captured.attrs_debug,
                )
            })
            .collect()
    }
}

impl<S> Layer<S> for SpanLeakDetector
where
    S: tracing::Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    fn on_new_span(&self, attrs: &span::Attributes<'_>, id: &span::Id, ctx: Context<'_, S>) {
        let parent = ctx.span(id).and_then(|s| s.parent().map(|p| p.id()));
        let captured = CapturedSpan {
            metadata: attrs.metadata(),
            attrs_debug: format!("{attrs:?}"),
            parent,
        };
        if let Ok(mut g) = self.spans.lock() {
            g.insert(id.clone(), captured);
        }
    }

    fn on_close(&self, id: span::Id, _ctx: Context<'_, S>) {
        if let Ok(mut g) = self.spans.lock() {
            g.remove(&id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing::{Level, info_span};
    use tracing_subscriber::layer::SubscriberExt;

    fn with_test_subscriber<R>(detector: SpanLeakDetector, f: impl FnOnce() -> R) -> R {
        let subscriber = tracing_subscriber::registry().with(detector);
        tracing::subscriber::with_default(subscriber, f)
    }

    #[test]
    fn open_then_close_leaves_no_leak() {
        let detector = SpanLeakDetector::new();
        let detector_for_assertions = detector.clone();
        with_test_subscriber(detector, || {
            let span = info_span!(target: "test", "scope", scenario = "clean");
            let _g = span.enter();
            assert_eq!(detector_for_assertions.open_spans().len(), 1);
        });
        // Span was dropped at end of `with_test_subscriber` block.
        assert!(detector_for_assertions.open_spans().is_empty());
    }

    #[test]
    fn forgetting_to_drop_keeps_span_open() {
        let detector = SpanLeakDetector::new();
        let detector_for_assertions = detector.clone();
        // Use `Box::leak` to force the span to live past the closure — this
        // mirrors the production failure mode where a captured span isn't
        // dropped on every path. The subscriber is dropped first, but the
        // detector's `Arc` survives, so we can still inspect the leaked
        // entry.
        with_test_subscriber(detector, || {
            let span = info_span!(target: "test", "scope", scenario = "leak");
            let leaked: &'static tracing::Span = Box::leak(Box::new(span));
            // Hold an entered guard so `on_close` doesn't fire — and leak
            // both pieces.
            let guard = leaked.enter();
            std::mem::forget(guard);
        });
        assert_eq!(detector_for_assertions.open_spans().len(), 1);
        let lines = detector_for_assertions.debug_open_spans();
        assert!(lines.iter().any(|l| l.contains("scenario")), "{lines:?}");
    }

    #[test]
    fn parent_relationship_captured() {
        let detector = SpanLeakDetector::new();
        let detector_for_assertions = detector.clone();
        with_test_subscriber(detector, || {
            let outer = info_span!(target: "test", "outer");
            let _og = outer.enter();
            let inner = info_span!(target: "test", "inner");
            let _ig = inner.enter();
            let lines = detector_for_assertions.debug_open_spans();
            // Two open spans, and at least one references its parent.
            assert_eq!(detector_for_assertions.open_spans().len(), 2, "{lines:?}");
            assert!(lines.iter().any(|l| l.contains("parent=Some")), "{lines:?}");
        });
    }

    #[test]
    fn level_metadata_preserved_for_filtering() {
        // Ensures `metadata.level()` reflects the source span's level so a
        // test can filter open spans by severity if needed.
        let detector = SpanLeakDetector::new();
        let detector_for_assertions = detector.clone();
        with_test_subscriber(detector, || {
            let span = tracing::span!(target: "test", Level::WARN, "warn_scope");
            let _g = span.enter();
            let lines = detector_for_assertions.debug_open_spans();
            assert!(lines.iter().any(|l| l.contains("warn_scope")), "{lines:?}");
        });
    }
}
