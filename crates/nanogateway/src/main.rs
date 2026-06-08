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
use nanogateway_config::env::{EnvSource, otel};
use std::collections::HashSet;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;
use tensorzero_auth::middleware::{
    TensorzeroAuthMiddlewareState, TensorzeroAuthMiddlewareStateInner, tensorzero_auth_middleware,
};
use tensorzero_otel::span_leak_detector::SpanLeakDetector;
use tensorzero_otel::{
    LogFormat, ObservabilityHandle, ObservabilitySettings, OtelEnabledRoutes, OtlpProtocol,
    RouterExt, TracerWrapper, default_response_error_extractor, setup_observability,
};
use tower_http::decompression::RequestDecompressionLayer;

/// How long `TracerWrapper::shutdown` is allowed to drain in-flight spans
/// before we give up and exit. Matches common k8s
/// `terminationGracePeriodSeconds`. Upstream's `shutdown` internally polls
/// forever, so we wrap it in a `tokio::time::timeout`.
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(15);

/// Build `ObservabilitySettings` for the gateway. Field-by-field overrides
/// of upstream's `TENSORZERO_DEFAULTS` so the metric names, scope name, and
/// log directives all read as first-party `nanogateway_*` signals. The
/// `otlp_protocol` field is resolved from env at startup — see
/// [`resolve_otlp_protocol`].
fn observability_settings(otlp_protocol: OtlpProtocol) -> ObservabilitySettings {
    ObservabilitySettings {
        service_name: "nanogateway",
        tracer_name: "nanogateway",
        overhead_metric_name: metrics::OVERHEAD_HISTOGRAM_NAME,
        // Rebrand the per-request custom OTLP header families from the upstream
        // `tensorzero` default, so callers use `nanogateway-otlp-traces-extra-*`.
        otlp_header_prefix: "nanogateway",
        default_log_directives: "warn,nanogateway=info,nanogateway_otel=info",
        debug_log_directives: "warn,nanogateway=debug,nanogateway_otel=debug",
        register_overhead_layer: true,
        otlp_protocol,
    }
}

/// Resolve the OTLP trace transport protocol from the OpenTelemetry env vars.
/// The signal-specific `OTEL_EXPORTER_OTLP_TRACES_PROTOCOL` wins over the
/// generic `OTEL_EXPORTER_OTLP_PROTOCOL` (mirrors the SDK's own priority).
/// Recognized values are `"grpc"` and `"http/protobuf"`; anything else is
/// rejected at startup so a misconfigured operator hears about it instead of
/// silently getting the default. Unset / empty falls back to gRPC over
/// HTTP/2 — the pre-`tensorzero-otel` default, provided by the `grpc-tonic`
/// feature on `opentelemetry-otlp`.
fn resolve_otlp_protocol(env: &impl EnvSource) -> Result<OtlpProtocol, String> {
    let raw = env
        .get(otel::TRACES_PROTOCOL)
        .filter(|s| !s.is_empty())
        .or_else(|| env.get(otel::PROTOCOL).filter(|s| !s.is_empty()));
    match raw.as_deref() {
        None => Ok(OtlpProtocol::Grpc),
        Some("grpc") => Ok(OtlpProtocol::Grpc),
        Some("http/protobuf") => Ok(OtlpProtocol::HttpBinary),
        Some(other) => Err(format!(
            "unsupported OTLP protocol `{other}`; nanogateway supports `grpc` and `http/protobuf`"
        )),
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let otlp_protocol = match resolve_otlp_protocol(&StdEnvSource) {
        Ok(p) => p,
        Err(e) => {
            // Bootstrap-only path: this runs before the subscriber is
            // installed, so `tracing::error!` would be a no-op.
            #[expect(
                clippy::print_stderr,
                reason = "subscriber setup failed; tracing isn't available yet"
            )]
            {
                eprintln!("{e}");
            }
            return ExitCode::FAILURE;
        }
    };
    let handle =
        match setup_observability(LogFormat::Pretty, observability_settings(otlp_protocol)).await {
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

    // Pull the bits we need for shutdown out of the handle before passing the
    // rest into `main_inner`. `delayed_otel` is consumed during enable, so
    // it can't ride alongside; the tracer and leak detector are what we need
    // to drain on SIGTERM.
    let otel_tracer = handle.otel_tracer.clone();
    let leak_detector = handle.leak_detector.clone();

    let exit_code = main_inner(handle).await;

    // Wait for in-flight spans to drain, then shut down the OTLP exporter.
    // Spans owned by background tasks (the parse-and-record path) outlive
    // the request handler, so without this they'd be lost on SIGTERM. Wrap
    // in a timeout because upstream's shutdown polls indefinitely.
    if let Some(tracer) = &otel_tracer {
        shutdown_with_timeout(tracer, leak_detector.as_ref(), SHUTDOWN_DRAIN_TIMEOUT).await;
    }
    exit_code
}

async fn shutdown_with_timeout(
    tracer: &TracerWrapper,
    leak_detector: Option<&SpanLeakDetector>,
    timeout: Duration,
) {
    let _ = tokio::time::timeout(timeout, tracer.shutdown(leak_detector)).await;
}

async fn main_inner(handle: ObservabilityHandle) -> ExitCode {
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

    // Resolve `[observability]` (TOML > env > default). The transport config
    // (endpoint/protocol/headers/service.name) is consumed directly from env
    // vars by the upstream tensorzero-otel crate; what we read here is the
    // `enabled` switch (decides whether to fire `DelayedOtelEnable`),
    // `capture_content`, and the request/response body caps. The resolved
    // config is then moved into `AppState::new` so the request path can read
    // the runtime body-capture knobs off it later.
    let observability = match config.observability.resolve() {
        Ok(t) => t,
        Err(e) => {
            tracing::error!("invalid `[observability]` config: {e}");
            return ExitCode::FAILURE;
        }
    };
    // Enable OTel only when `[observability.otlp.traces].enabled` resolves
    // to `true` (explicit TOML, else derived from `OTEL_EXPORTER_OTLP_*`
    // endpoint env vars). Firing the delayed-enable handle without an
    // endpoint installs a propagator into the process for no benefit;
    // gating here keeps the no-OTel path zero-overhead.
    let ObservabilityHandle {
        delayed_otel,
        delayed_debug_logs: _,
        otel_tracer,
        leak_detector: _,
    } = handle;
    if observability.enabled {
        match delayed_otel {
            Ok(enable) => {
                if let Err(e) = enable.enable_otel() {
                    tracing::error!("failed to enable OTel: {e}");
                    return ExitCode::FAILURE;
                }
            }
            Err(e) => {
                tracing::error!("failed to build OTel exporter: {e}");
                return ExitCode::FAILURE;
            }
        }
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

    // Route templates registered in `router::router()`. The upstream OTel
    // middleware compares `MatchedPath::as_str()` against this list to
    // decide whether to open a SERVER span, so the strings have to match
    // the route templates verbatim. Both the `/v1/proxy/` passthrough
    // surface and the `/v1/gateway/` schema surface emit SERVER spans;
    // `proxy_request_middleware` rewrites `http.route` and the span name
    // to a synthesized `/v1/{namespace}/{provider}` form for either.
    let proxy_otel_routes = OtelEnabledRoutes {
        routes: vec!["/v1/proxy/", "/v1/proxy/{*path}", "/v1/gateway/{*path}"],
    };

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
            // Prefer `Proxy-Authorization` (RFC 9110 §11.7.1 — client→proxy
            // auth, distinct from upstream auth) so `Authorization` stays
            // free to carry the upstream credential when a client is doing
            // BYO-key or OAuth pass-through. Fall back to `Authorization`
            // so the simple one-header setup still works.
            auth_headers: vec![
                http::header::PROXY_AUTHORIZATION,
                http::header::AUTHORIZATION,
            ],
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
        .apply_top_level_otel_http_trace_layer(
            otel_tracer.clone(),
            proxy_otel_routes,
            default_response_error_extractor,
        )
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

    // Admin routes that emit OTel SERVER spans. `/metrics` is intentionally
    // excluded — Prometheus scrapes would flood the trace stream.
    let admin_otel_routes = OtelEnabledRoutes {
        routes: vec![
            "/v1/api_keys",
            "/v1/api_keys/{public_id}",
            "/v1/api_keys/{public_id}/disable",
        ],
    };
    let admin_app = router::admin_router(metrics_handle, admin_state)
        // Accept encoded requests and transparently decompress them.
        // Supported encodings: gzip, br, zstd.
        .layer(RequestDecompressionLayer::new())
        .apply_top_level_otel_http_trace_layer(
            otel_tracer,
            admin_otel_routes,
            default_response_error_extractor,
        );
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
/// is the standard signal Kubernetes sends for pod shutdown, so without it
/// the graceful drain path would never trigger in containerized deployments
/// and in-flight spans could be lost.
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
        () = ctrl_c => {},
        () = terminate => {},
    }
}
