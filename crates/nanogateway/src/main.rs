mod admin;
mod auth;
mod cli;
mod metrics;
mod overhead;
mod ready;
mod router;

use axum::extract::DefaultBodyLimit;
use axum::middleware::from_fn_with_state;
use clap::Parser;
use nanogateway::{cache, proxy, rate_limiting, valkey};
use nanogateway_config::StdEnvSource;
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
    let exit_code = main_inner(&mut handle).await;
    // Wait for in-flight spans to drain, then shut down the OTLP exporter.
    // Spans owned by background tasks (the §8 parse-and-record path in PR 8)
    // outlive the request handler, so without this they'd be lost on SIGTERM.
    handle.shutdown(SHUTDOWN_DRAIN_TIMEOUT).await;
    exit_code
}

async fn main_inner(handle: &mut ObservabilityHandle) -> ExitCode {
    let args = cli::Args::parse();
    let env = StdEnvSource;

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

    // Resolve `[observability]` (TOML > env > default) and hand a borrow to
    // `enable_otel` to build the OTLP exporter. The resolved config is then
    // moved into `AppState::new` so the request path can read the runtime
    // body-capture knobs (`capture_content`, `request_body_cap_bytes`,
    // `response_body_cap_bytes`) off it later.
    let observability = match config.observability.resolve() {
        Ok(t) => t,
        Err(e) => {
            tracing::error!("invalid `[observability]` config: {e}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(e) = handle.enable_otel(&observability) {
        tracing::error!("failed to enable OTel: {e}");
        return ExitCode::FAILURE;
    }

    let metrics_handle = match metrics::setup_metrics() {
        Ok(h) => h,
        Err(e) => {
            tracing::error!("failed to set up metrics: {e}");
            return ExitCode::FAILURE;
        }
    };

    // Open a Postgres pool, run the `tensorzero-auth` migrations, and
    // build the in-process key cache when either `auth.required = true`
    // (proxy enforces) or `NANOGATEWAY_ADMIN_API_KEY` is set (admin
    // endpoints mount). When neither holds this is a no-op that returns
    // `None` and only `/metrics` is served on the admin listener.
    let auth_runtime = match auth::init(&config.auth, &env).await {
        Ok(rt) => rt,
        Err(e) => {
            tracing::error!("failed to initialize auth: {e}");
            return ExitCode::FAILURE;
        }
    };

    let auth_required = config.auth.required;

    // Open one shared Valkey connection at startup. Both rate-limiting and
    // the inference cache pipeline through this single multiplexed
    // connection; `connect_shared` returns `None` (and reads no env vars)
    // when both subsystems are disabled. Initial connect failure is a hard
    // startup error — same fail-closed posture as the auth Postgres pool.
    let shared_valkey =
        match valkey::connect_shared(&config.rate_limiting, &config.cache, &env).await {
            Ok(v) => v,
            Err(e) => {
                tracing::error!("failed to initialize shared Valkey connection: {e}");
                return ExitCode::FAILURE;
            }
        };

    // When `[rate_limiting] enabled = true`, build a [`RateLimitManager`]
    // over the shared Valkey connection.
    let rate_limit = match rate_limiting::init(&config.rate_limiting, shared_valkey.as_ref()) {
        Ok(rl) => rl,
        Err(e) => {
            tracing::error!("failed to initialize rate limiting: {e}");
            return ExitCode::FAILURE;
        }
    };

    // When `[cache] enabled = true`, build the cache runtime over the same
    // shared Valkey connection.
    let cache_runtime = match cache::init(&config.cache, shared_valkey.as_ref()) {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("failed to initialize inference cache: {e}");
            return ExitCode::FAILURE;
        }
    };

    // Snapshot the dependency handles for the `/ready` probe before they
    // are consumed by `AppState::new` (rate_limit) / `drop(auth_runtime)`
    // (Postgres pool). Both clones are cheap — `PgPool` is internally
    // `Arc`-counted and `RateLimitRuntime` is already an `Arc`.
    let ready_pg_pool = auth_runtime.as_ref().map(|rt| rt.pool.clone());
    let ready_rate_limit = rate_limit.clone();

    let state = match proxy::AppState::new(
        config,
        &user_specified_providers,
        rate_limit,
        cache_runtime,
        observability,
    )
    .await
    {
        Ok(s) => Arc::new(s),
        Err(errors) => {
            for e in &errors {
                tracing::error!("{e}");
            }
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
    let mut proxy_router = router::router().layer(DefaultBodyLimit::max(100 * 1024 * 1024));
    if auth_required && let Some(ref runtime) = auth_runtime {
        let auth_state = TensorzeroAuthMiddlewareState::new(TensorzeroAuthMiddlewareStateInner {
            // Empty list — every route on the proxy port (3000) requires
            // a valid API key when auth is enabled. Admin routes live on a
            // separate listener.
            unauthenticated_routes: &[],
            auth_cache: runtime.cache.clone(),
            pool: Some(runtime.pool.clone()),
            error_json: false,
            base_path: None,
            // Use the default `Authorization` header for now
            auth_header: None,
        });
        proxy_router =
            proxy_router.layer(from_fn_with_state(auth_state, tensorzero_auth_middleware));
    }
    // Registered *after* the auth layer so liveness/readiness probes don't
    // require a Bearer token when `auth.required = true`. Axum's `Router::layer`
    // only wraps routes registered before the call, so routes added in
    // afterwards are skipped by the auth middleware.
    let proxy_router = proxy_router
        .route("/health", axum::routing::get(|| async { "OK" }))
        .route(
            "/ready",
            axum::routing::get(move || {
                let pg = ready_pg_pool.clone();
                let rl = ready_rate_limit.clone();
                async move { ready::ready_handler(pg, rl).await }
            }),
        );
    let app = proxy_router
        // Accept encoded requests and transparently decompress them.
        // Supported encodings: gzip, br, zstd.
        .layer(RequestDecompressionLayer::new())
        .layer(from_fn_with_state(
            trace_state.clone(),
            http_trace_middleware,
        ))
        .with_state(state);

    // Build the admin state independently from the proxy-side auth
    // decision: the admin `/v1/api_keys` endpoints mount whenever the
    // Postgres pool + admin Bearer key are both available, even when the
    // proxy itself isn't enforcing auth. `PgPool::clone` is cheap (the
    // pool is internally `Arc`-counted), so cloning here doesn't
    // disturb the middleware borrow above.
    let admin_state = auth_runtime.as_ref().and_then(|rt| {
        rt.admin_api_key
            .as_ref()
            .map(|key| Arc::new(admin::AdminState::new(rt.pool.clone(), key)))
    });
    let admin_routes_enabled = admin_state.is_some();
    let admin_app = router::admin_router(metrics_handle, admin_state)
        // Accept encoded requests and transparently decompress them.
        // Supported encodings: gzip, br, zstd.
        .layer(RequestDecompressionLayer::new())
        .layer(from_fn_with_state(
            trace_state.clone(),
            http_trace_middleware,
        ));
    drop(auth_runtime);

    let bind_address = args.bind_address.to_string();
    let listener = match tokio::net::TcpListener::bind(&bind_address).await {
        Ok(l) => l,
        Err(e) => {
            tracing::error!("failed to bind to {bind_address}: {e}");
            return ExitCode::FAILURE;
        }
    };

    // Log the actual bound address (port may differ from requested if port 0 was used).
    let local_addr = listener.local_addr();
    match &local_addr {
        Ok(addr) => tracing::info!("proxy listening on {addr}"),
        Err(_) => tracing::info!("proxy listening on {bind_address}"),
    }

    // Bind the admin listener unconditionally. `/metrics` is always served
    // there, and `/v1/api_keys` is added on top when both Postgres and an
    // admin Bearer key are configured. Bind failure is always fatal.
    let admin_address = args.admin_bind_address.to_string();
    let admin_listener = match tokio::net::TcpListener::bind(&admin_address).await {
        Ok(l) => {
            match l.local_addr() {
                Ok(addr) => tracing::info!("admin API listening on {addr}"),
                Err(_) => tracing::info!("admin API listening on {admin_address}"),
            }
            l
        }
        Err(e) => {
            tracing::error!("failed to bind admin listener {admin_address}: {e}");
            return ExitCode::FAILURE;
        }
    };
    if !admin_routes_enabled {
        tracing::info!(
            "admin /v1/api_keys routes disabled (NANOGATEWAY_ADMIN_API_KEY unset); \
             /metrics served unauthenticated"
        );
    }

    // Two listeners; both honor the same SIGINT/SIGTERM and drain
    // independently. Each `shutdown_signal()` call sets up its own
    // signal subscription, which Tokio multicasts so both servers see
    // the same termination event.
    let proxy_serve = axum::serve(listener, app).with_graceful_shutdown(shutdown_signal());
    let admin_serve =
        axum::serve(admin_listener, admin_app).with_graceful_shutdown(shutdown_signal());
    let (proxy_result, admin_result) = tokio::join!(proxy_serve, admin_serve);
    let mut res = ExitCode::SUCCESS;
    if let Err(e) = admin_result {
        tracing::error!("admin server error: {e}");
        res = ExitCode::FAILURE;
    }
    if let Err(e) = proxy_result {
        tracing::error!("server error: {e}");
        res = ExitCode::FAILURE;
    }

    res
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
