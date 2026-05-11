mod admin;
mod auth;
mod cli;
mod metrics;
mod overhead;
mod plugins;
mod router;

use axum::extract::DefaultBodyLimit;
use axum::middleware::from_fn_with_state;
use clap::Parser;
use nanogateway::proxy;
use nanogateway_otel::{
    HttpTraceState, Identity, LogFormat, ObservabilityHandle, http_trace_middleware,
    setup_observability,
};
use nanogateway_plugin::plugin_chain_middleware;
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

    let (config, user_specified_providers) = match args.config.as_ref() {
        Some(path) => match nanogateway_config::Config::from_file(path) {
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

    // When auth is enabled, build the bearer-auth plugin from the live
    // `AuthRuntime` (Postgres pool + moka cache) and prepend it to the
    // chain. This is the **plugin** form of what used to live as a
    // tower middleware; running auth inside the chain means downstream
    // plugins (rate-limit, VCR, pricing) see a populated `ctx.identity`
    // without a separate identity-injection layer.
    let bearer_auth_plugin: Option<Arc<dyn nanogateway_plugin::Plugin>> =
        auth_runtime.as_ref().map(|runtime| {
            Arc::new(nanogateway_plugin_auth_bearer::BearerAuthPlugin::new(
                "auth.bearer",
                runtime.pool.clone(),
                runtime.cache.clone(),
            )) as Arc<dyn nanogateway_plugin::Plugin>
        });
    let mut chain_prepend: Vec<Arc<dyn nanogateway_plugin::Plugin>> = Vec::new();
    if let Some(plugin) = bearer_auth_plugin {
        chain_prepend.push(plugin);
    }

    // Build the plugin chain from `[plugins.*]` config sections + the
    // binary-built `chain_prepend` plugins. `Ok(None)` means no plugins
    // are configured at all (no TOML sections AND no auth) — we skip
    // the middleware mount entirely so the empty-chain path doesn't
    // cost a hash lookup per request.
    let built_plugins = match plugins::build_chain(&config, chain_prepend).await {
        Ok(state) => state,
        Err(e) => {
            tracing::error!("failed to initialize plugin chain: {e}");
            graceful_shutdown(handle).await;
            return ExitCode::FAILURE;
        }
    };
    let plugin_chain_state = built_plugins.as_ref().map(|b| b.chain.clone());
    let vcr_store_for_admin = built_plugins.as_ref().and_then(|b| b.vcr_store.clone());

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

    // Build the proxy router. Auth runs as the first plugin in the
    // chain (`auth.bearer`) when `[auth] enabled = true`; there's no
    // separate tower middleware for auth anymore. See the
    // `chain_prepend` block above.
    let mut proxy_router =
        router::router(metrics_handle).layer(DefaultBodyLimit::max(100 * 1024 * 1024));

    // Plugin chain layer. axum applies layers in reverse of order added,
    // so the chain runs *before* the body-limit + handler. Auth is the
    // first plugin in the chain; subsequent plugins see populated
    // identity + extensions.
    if let Some(ref chain_state) = plugin_chain_state {
        proxy_router = proxy_router.layer(from_fn_with_state(
            chain_state.clone(),
            plugin_chain_middleware,
        ));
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

    // Admin port: decoupled from auth_runtime. Spins up whenever
    // `NANOGATEWAY_ADMIN_API_KEY` is set, with or without Postgres.
    // Routes that NEED Postgres (`/v1/api_keys/*`) return 503 when the
    // pool isn't wired. See `admin::build_admin_app` for the assembly.
    let admin_app = match admin::build_admin_app(admin::AdminAppDeps {
        auth_pool: auth_runtime.as_ref().map(|r| r.pool.clone()),
        vcr_store: vcr_store_for_admin,
        chain_state: plugin_chain_state.clone(),
        config_path: args.config.clone(),
        trace_state: trace_state.clone(),
    }) {
        Ok(app) => app,
        Err(e) => {
            tracing::error!("failed to build admin app: {e}");
            graceful_shutdown(handle).await;
            return ExitCode::FAILURE;
        }
    };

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

    // Bind the admin listener only when auth is enabled. The `--admin-bind-address`
    // CLI flag still parses regardless, but we don't expose the admin surface
    // when there's nothing to manage.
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
