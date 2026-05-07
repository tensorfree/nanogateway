mod cli;
mod metrics;
mod routes;

use axum::extract::DefaultBodyLimit;
use axum::middleware::from_fn_with_state;
use clap::Parser;
use nanogateway::proxy;
use nanogateway_otel::{
    HttpTraceState, LogFormat, ObservabilityHandle, http_trace_middleware, setup_observability,
};
use std::collections::HashSet;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;
use tower_http::decompression::RequestDecompressionLayer;

/// How long `shutdown` waits for in-flight spans before flushing the OTLP
/// exporter. Matches common k8s `terminationGracePeriodSeconds`.
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(15);

#[tokio::main]
async fn main() -> ExitCode {
    let mut handle = match setup_observability(LogFormat::Pretty) {
        Ok(h) => h,
        Err(e) => {
            // Bootstrap-only path: this runs before the subscriber is
            // installed, so `tracing::error!` would be a no-op. eprintln is
            // the only way to surface this to the operator.
            #[expect(
                clippy::print_stderr,
                reason = "subscriber setup failed; tracing isn't available yet"
            )]
            {
                eprintln!("failed to install tracing subscriber: {e}");
            }
            return ExitCode::FAILURE;
        }
    };

    let args = cli::Args::parse();

    let (config, user_specified_providers) = match args.config {
        Some(path) => match nanogateway_config::Config::from_file(&path) {
            Ok(loaded) => (loaded.config, loaded.user_specified_providers),
            Err(e) => {
                tracing::error!("{e}");
                return ExitCode::FAILURE;
            }
        },
        None => (nanogateway_config::Config::default(), HashSet::new()),
    };

    // Resolve `[observability]` (TOML > env > default) and hand it to
    // `enable_otel`. That call is what builds the OTLP exporter from the
    // resolved endpoint/protocol/headers, swaps the real tracer into the
    // subscriber's slot, and flips the emission gate.
    let observability = match config.observability.resolve() {
        Ok(t) => t,
        Err(e) => {
            tracing::error!("invalid `[observability]` config: {e}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(e) = handle.enable_otel(observability) {
        tracing::error!("failed to enable OTel: {e}");
        return ExitCode::FAILURE;
    }

    let metrics_handle = match metrics::setup_metrics() {
        Ok(h) => h,
        Err(e) => {
            tracing::error!("failed to set up metrics: {e}");
            graceful_shutdown(handle).await;
            return ExitCode::FAILURE;
        }
    };

    let state = match proxy::AppState::new(config, &user_specified_providers).await {
        Ok(s) => Arc::new(s),
        Err(errors) => {
            for e in &errors {
                tracing::error!("{e}");
            }
            graceful_shutdown(handle).await;
            return ExitCode::FAILURE;
        }
    };

    // The trace-context middleware wraps every request: extracts incoming
    // W3C `traceparent`, opens the SERVER span, attaches a TaskTracker token
    // so graceful shutdown waits for in-flight spans (§11.3, §9, §8.2).
    let trace_state: HttpTraceState = Arc::clone(&handle.shutdown_tracker);

    let app = routes::router(metrics_handle)
        .layer(DefaultBodyLimit::max(100 * 1024 * 1024))
        // Accept encoded requests and transparently decompress them.
        // Supported encodings: gzip, br, zstd.
        .layer(RequestDecompressionLayer::new())
        .layer(from_fn_with_state(trace_state, http_trace_middleware))
        .with_state(state);

    let bind_address = args.bind_address.to_string();
    let listener = match tokio::net::TcpListener::bind(&bind_address).await {
        Ok(l) => l,
        Err(e) => {
            tracing::error!("failed to bind to {bind_address}: {e}");
            graceful_shutdown(handle).await;
            return ExitCode::FAILURE;
        }
    };

    // Log the actual bound address (port may differ from requested if port 0 was used).
    let local_addr = listener.local_addr();
    match &local_addr {
        Ok(addr) => tracing::info!("listening on {addr}"),
        Err(_) => tracing::info!("listening on {bind_address}"),
    }

    let serve_result = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await;
    if let Err(e) = serve_result {
        tracing::error!("server error: {e}");
        graceful_shutdown(handle).await;
        return ExitCode::FAILURE;
    }

    graceful_shutdown(handle).await;
    ExitCode::SUCCESS
}

/// Resolves on the first SIGINT or SIGTERM, signaling axum to drain. SIGTERM
/// is the standard signal Kubernetes sends for pod shutdown, so without it the
/// graceful drain path would never trigger in containerized deployments and
/// in-flight spans could be lost.
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                let _ = sig.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

/// Wait for in-flight spans to drain, then shut down the OTLP exporter.
/// Spans owned by background tasks (the §8 parse-and-record path in PR 8)
/// outlive the request handler, so without this they'd be lost on SIGTERM.
async fn graceful_shutdown(handle: ObservabilityHandle) {
    handle.shutdown(SHUTDOWN_DRAIN_TIMEOUT).await;
}
