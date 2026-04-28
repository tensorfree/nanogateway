//! Workaround for [tokio-rs/tracing#2519](https://github.com/tokio-rs/tracing/issues/2519).
//!
//! When the `tracing` Registry has multiple per-layer filters AND any code
//! anywhere in the dependency graph calls `tracing::enabled!` or
//! `log::log_enabled!`, a thread-local inside `tracing-subscriber`'s `Filtered`
//! layer can be set to a stale value. The next event hitting an
//! `Interest::always()` callsite reads the stale value and is silently
//! discarded.
//!
//! The bug surfaces non-deterministically and is triggered by transitive
//! deps (sqlx triggered it for tensorzero). nanogateway hits the same
//! configuration: the OTel `tracing-opentelemetry` layer alongside the fmt
//! layer, each with a different filter — exactly the shape that exposes
//! tracing#2519.
//!
//! ## Workaround
//!
//! Wrap every `Layer::with_filter` invocation in
//! [`apply_filter_fixing_tracing_bug`], which applies the filter via
//! [`tracing_subscriber::filter::dynamic_filter_fn`]. `dynamic_filter_fn`
//! opts out of callsite-`Interest` caching, forcing `Layer::enabled` to be
//! called for every event — which keeps the `Filtered` thread-local in sync.
//!
//! See the workspace `clippy.toml`'s `disallowed-methods` rule banning
//! `tracing_subscriber::Layer::with_filter`; this module is the one place
//! it's allowed.
//!
//! Ports `tensorzero-core/src/observability/tracing_bug.rs:48-77` near-
//! verbatim.

use tracing::Subscriber;
use tracing_subscriber::{Layer, filter, layer::Filter, registry::LookupSpan};

/// Test-only override that disables the workaround so the regression test in
/// this module can confirm the bug actually surfaces without it. Compiled
/// out of release builds.
#[cfg(any(test, feature = "e2e_tests"))]
pub static DISABLE_TRACING_BUG_WORKAROUND: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Apply a filter to a `tracing_subscriber::Layer`, working around
/// tokio-rs/tracing#2519 by going through `dynamic_filter_fn` (no callsite
/// caching).
///
/// This is the only function in `nanogateway-otel` allowed to call
/// `Layer::with_filter` directly.
#[expect(
    clippy::multiple_bound_locations,
    reason = "clippy false positive: the trait bounds need both the where clause and the LookupSpan HRTB"
)]
pub fn apply_filter_fixing_tracing_bug<
    S: Subscriber,
    L: Layer<S> + Send + Sync + 'static,
    F: Filter<S> + Send + Sync + 'static,
>(
    layer: L,
    filter: F,
) -> impl Layer<S> + Send + Sync + 'static
where
    for<'a> S: LookupSpan<'a>,
{
    #[cfg(any(test, feature = "e2e_tests"))]
    {
        if DISABLE_TRACING_BUG_WORKAROUND.load(std::sync::atomic::Ordering::Relaxed) {
            // The implementation of `apply_filter_fixing_tracing_bug` is the
            // one place where we actually want to call `Layer::with_filter`.
            #[expect(
                clippy::disallowed_methods,
                reason = "this function is the sanctioned entry point for `with_filter`"
            )]
            return layer.with_filter(filter).boxed();
        }
    }
    #[expect(
        clippy::disallowed_methods,
        reason = "this function is the sanctioned entry point for `with_filter`"
    )]
    layer
        .with_filter(filter::dynamic_filter_fn(move |metadata, ctx| {
            filter.enabled(metadata, ctx)
        }))
        .boxed()
}

// =============================================================================
// Regression test for tokio-rs/tracing#2519
// =============================================================================
//
// Without the workaround, the second `info_span!` is dropped when a
// `log::log_enabled!` call between the two spans corrupts the `Filtered`
// thread-local. With the workaround (the `dynamic_filter_fn` route in
// `apply_filter_fixing_tracing_bug` above), both spans appear on stdout.
//
// This test installs a thread-local subscriber via `set_default` (not
// `set_global_default`) so it doesn't conflict with other tests in the
// process. Adapted from `tensorzero-core/src/observability/tracing_bug.rs`.

#[cfg(test)]
#[expect(
    clippy::print_stdout,
    reason = "test deliberately captures and asserts on stdout"
)]
mod tests {
    use super::*;
    use gag::BufferRedirect;
    use std::io::Read;
    use tracing::level_filters::LevelFilter;
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;

    #[test]
    fn workaround_prevents_event_loss() {
        DISABLE_TRACING_BUG_WORKAROUND.store(false, std::sync::atomic::Ordering::SeqCst);

        let log_layer = tracing_subscriber::fmt::layer()
            .with_writer(std::io::stdout)
            .json();
        let registry = tracing_subscriber::registry().with(apply_filter_fixing_tracing_bug(
            log_layer,
            LevelFilter::INFO,
        ));

        let _guard = registry.set_default();
        let buf = BufferRedirect::stdout().unwrap();

        log_message("First message");
        // The problematic call from
        // https://github.com/tensorzero/tensorzero/issues/3715
        let _ = log::log_enabled!(target: "fake-target", log::Level::Info);
        // With the workaround, the span info is preserved on this event.
        log_message("Second message");

        let mut output = buf.into_inner();
        let mut stdout = String::new();
        output.read_to_string(&mut stdout).unwrap();
        println!("Stdout (workaround on):\n{stdout}");

        assert!(
            stdout.contains("First message"),
            "first message lost: {stdout}"
        );
        assert!(
            stdout.contains("Second message"),
            "second message lost — the workaround stopped working; \
             tokio-rs/tracing#2519 may have regressed in tracing-subscriber:\n{stdout}"
        );
    }

    fn log_message(message: &str) {
        // Single invocation site so the tracing callsite is reused (this
        // is what the bug exploits — see the doc comment above).
        let _guard = tracing::info_span!(
            target: "nanogateway",
            "test_span",
            otel.name = "test_otel_name",
            outer_message = message
        )
        .entered();
        tracing::info!(target: "nanogateway", "logged: {message}");
    }
}
