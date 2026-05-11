mod admin;
mod auth;
mod cli;
mod metrics;
mod overhead;
mod router;

use axum::extract::DefaultBodyLimit;
use axum::middleware::from_fn_with_state;
use clap::Parser;
use nanogateway::proxy;
use nanogateway_otel::{
    HttpTraceState, Identity, LogFormat, ObservabilityHandle, http_trace_middleware,
    setup_observability,
};
use std::collections::HashSet;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;
use tensorzero_auth::middleware::{
    TensorzeroAuthMiddlewareState, TensorzeroAuthMiddlewareStateInner, tensorzero_auth_middleware,
};
use tower_http::decompression::RequestDecompressionLayer;

/// How long `shutdown` waits for in-flight spans before flushing the OTLP
/// exporter. Matches common k8s `terminationGracePeriodSeconds`.
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(15);

#[tokio::main]
async fn main() -> ExitCode {
    let mut handle = match setup_observability(LogFormat::Pretty, Identity::new()) {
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

    // When `[auth] enabled = true`, open a Postgres pool, run the
    // `tensorzero-auth` migrations, and build the in-process key cache.
    // When disabled this is a no-op that returns `None` and the gateway
    // serves the public proxy without authentication.
    let auth_runtime = match auth::init(&config.auth).await {
        Ok(rt) => rt,
        Err(e) => {
            tracing::error!("failed to initialize auth: {e}");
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

    // Build the proxy router. The auth middleware lands between request
    // decompression and the body-size limit so it sits inside the trace
    // span (its child `tensorzero_auth` span attaches to that parent) but
    // skips the body-decompression / size-limit cost when auth fails.
    let mut proxy_router =
        router::router(metrics_handle).layer(DefaultBodyLimit::max(100 * 1024 * 1024));
    if let Some(ref runtime) = auth_runtime {
        let auth_state = TensorzeroAuthMiddlewareState::new(TensorzeroAuthMiddlewareStateInner {
            // Empty list — every route on the proxy port (3000) requires
            // a valid API key when auth is enabled. Admin routes live on a
            // separate listener.
            unauthenticated_routes: &[],
            auth_cache: runtime.cache.clone(),
            pool: Some(runtime.pool.clone()),
            error_json: false,
            base_path: None,
        });
        proxy_router =
            proxy_router.layer(from_fn_with_state(auth_state, tensorzero_auth_middleware));
    }
    let app = proxy_router
        // Accept encoded requests and transparently decompress them.
        // Supported encodings: gzip, br, zstd.
        .layer(RequestDecompressionLayer::new())
        .layer(from_fn_with_state(
            trace_state.clone(),
            http_trace_middleware,
        ))
        .with_state(state);

    // Build the admin app from the consumed runtime. Cloning pool/cache for
    // the proxy middleware above is fine — moka and PgPool are both
    // reference-counted internally — so consuming `runtime` here just
    // moves the remaining handles into the admin state.
    //
    // Skip the admin app entirely when `NANOGATEWAY_ADMIN_API_KEY` is
    // unset — without it the admin listener would have no usable
    // credential, so we don't expose it.
    let auth_enabled = auth_runtime.is_some();
    let admin_app = auth_runtime.and_then(|runtime| {
        runtime.admin_api_key.map(|admin_api_key| {
            router::admin_router(Arc::new(admin::AdminState::new(
                runtime.pool,
                &admin_api_key,
            )))
            // Accept encoded requests and transparently decompress them.
            // Supported encodings: gzip, br, zstd.
            .layer(RequestDecompressionLayer::new())
            .layer(from_fn_with_state(
                trace_state.clone(),
                http_trace_middleware,
            ))
        })
    });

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
        Ok(addr) => tracing::info!("proxy listening on {addr}"),
        Err(_) => tracing::info!("proxy listening on {bind_address}"),
    }

    // Bind the admin listener only when auth is enabled and an admin API
    // key was provided. The `--admin-bind-address` CLI flag still parses
    // regardless, but we don't expose the admin surface when there's
    // nothing to manage or no credential to gate it.
    let admin_listener = if admin_app.is_some() {
        let admin_address = args.admin_bind_address.to_string();
        match tokio::net::TcpListener::bind(&admin_address).await {
            Ok(l) => {
                match l.local_addr() {
                    Ok(addr) => tracing::info!("admin API listening on {addr}"),
                    Err(_) => tracing::info!("admin API listening on {admin_address}"),
                }
                Some(l)
            }
            Err(e) => {
                tracing::error!("failed to bind admin listener {admin_address}: {e}");
                graceful_shutdown(handle).await;
                return ExitCode::FAILURE;
            }
        }
    } else {
        if auth_enabled {
            tracing::info!("NANOGATEWAY_ADMIN_API_KEY not set, admin API disabled");
        }
        None
    };

    let proxy_serve = axum::serve(listener, app).with_graceful_shutdown(shutdown_signal());
    let serve_result = match (admin_listener, admin_app) {
        (Some(admin_listener), Some(admin_app)) => {
            // Two listeners; both honor the same SIGINT/SIGTERM and drain
            // independently. Each `shutdown_signal()` call sets up its own
            // signal subscription, which Tokio multicasts so both servers
            // see the same termination event.
            let admin_serve =
                axum::serve(admin_listener, admin_app).with_graceful_shutdown(shutdown_signal());
            let (proxy_result, admin_result) = tokio::join!(proxy_serve, admin_serve);
            if let Err(e) = admin_result {
                tracing::error!("admin server error: {e}");
            }
            proxy_result
        }
        _ => proxy_serve.await,
    };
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
