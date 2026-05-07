//! In-process span-leak verification.
//!
//! The other tests in this directory run the gateway as a subprocess. That's
//! the right shape for testing exporter wiring and graceful-shutdown signal
//! handling, but it cannot exercise [`SpanLeakDetector`]: the detector is a
//! [`tracing_subscriber::Layer`] that observes spans in *its own* process,
//! and a subprocess gateway is opaque from here.
//!
//! This test instead constructs the gateway router and observability handle
//! in the test process itself, drives a real OpenAI-shaped chat completion
//! through the canned upstream, gracefully shuts down the server, and then
//! asserts the detector saw `on_close` for every span it observed in
//! `on_new_span`. The CLIENT inference span is the interesting one: the
//! response-body tee spawns a parse-and-record task that holds a clone of
//! the inner span across an `await` boundary (see `proxy.rs` §7), and this
//! is the leak shape `SpanLeakDetector`'s docstring calls out.
//!
//! ## Why this is the only in-process test in the e2e binary
//!
//! `tracing::subscriber::set_global_default` is one-shot per process; the
//! integration-test runner shares one process across all `#[tokio::test]`
//! cases in the binary. That means **only one test** in this binary can
//! install a subscriber. If a second in-process subscriber-installing test
//! is needed in the future, move it to its own `tests/<name>.rs` file
//! (each top-level test file becomes its own binary).
//!
//! [`SpanLeakDetector`]: nanogateway_otel::SpanLeakDetector

use super::helpers::start_canned_genai_upstream;
use nanogateway::proxy;
use nanogateway_config::{Config, OtlpProtocol, ResolvedOtlpTracesConfig};
use nanogateway_otel::test_collector::OtlpTestCollector;
use nanogateway_otel::{
    HttpTraceState, LogFormat, SpanLeakDetector, http_trace_middleware,
    setup_observability_with_layer,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tower_http::decompression::RequestDecompressionLayer;

/// Build the same router shape as `nanogateway::main`. Kept locally rather
/// than refactored into a shared helper because the only other caller is
/// `main.rs` and the binary's wiring still includes a couple of bits
/// (CLI parsing, signal handling) that don't belong in test scaffolding.
fn build_app(state: Arc<proxy::AppState>, trace_state: HttpTraceState) -> axum::Router {
    use axum::Router;
    use axum::extract::DefaultBodyLimit;
    use axum::middleware::from_fn_with_state;
    use axum::routing::any;
    Router::new()
        .route("/", any(proxy::proxy_handler))
        .route("/{*path}", any(proxy::proxy_handler))
        .layer(DefaultBodyLimit::max(100 * 1024 * 1024))
        .layer(RequestDecompressionLayer::new())
        .layer(from_fn_with_state(trace_state, http_trace_middleware))
        .with_state(state)
}

#[tokio::test]
async fn test_in_process_no_span_leak_after_clean_shutdown() {
    // ---- Wire observability with the leak detector layer ------------------
    let detector = SpanLeakDetector::new();
    let mut handle = setup_observability_with_layer(LogFormat::Pretty, detector.clone())
        .expect("install subscriber");

    // ---- Point OTel at the in-process collector ---------------------------
    // Enabling OTel matters for two reasons:
    //   1. The trace-context middleware attaches an `InFlightOtelOnlySpan`
    //      token to the OTel `Context`; that token only propagates to the
    //      parse-and-record task when the OTel layer is actually live, and
    //      `handle.shutdown` waits on the resulting `TaskTracker` to drain.
    //   2. Without enabling, the OTel layer's filter rejects every span and
    //      the parent-context plumbing silently no-ops.
    let collector = OtlpTestCollector::start().await;
    let traces_url = collector.traces_url();
    let resolved = ResolvedOtlpTracesConfig {
        enabled: true,
        endpoint: Some(traces_url),
        protocol: OtlpProtocol::HttpProtobuf,
        service_name: "nanogateway-leak-detector-e2e".to_owned(),
        headers: HashMap::new(),
        capture_content: true,
        request_body_cap_bytes: 4 * 1024 * 1024,
        response_body_cap_bytes: 4 * 1024 * 1024,
    };
    handle.enable_otel(resolved).expect("enable otel");

    // ---- Build gateway state from a TOML config ---------------------------
    // Going through the public `Config::from_file` path keeps this honest —
    // any future config-shape change shows up here exactly as it would for
    // production.
    let mock_port = start_canned_genai_upstream();
    let config_toml = format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        otel_provider_name = "openai"
        special_routes = [{{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }}]
        "#,
    );
    let mut config_file = tempfile::NamedTempFile::new().expect("temp file");
    std::io::Write::write_all(&mut config_file, config_toml.as_bytes()).expect("write config");
    let loaded = Config::from_file(config_file.path()).expect("parse config");
    let user_specified: HashSet<String> = loaded.user_specified_providers;
    let state = Arc::new(
        proxy::AppState::new(loaded.config, &user_specified)
            .await
            .expect("AppState::new"),
    );

    let trace_state: HttpTraceState = Arc::clone(&handle.shutdown_tracker);
    let app = build_app(state, trace_state);

    // ---- Serve on an OS-assigned port ------------------------------------
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let local_addr = listener.local_addr().expect("local_addr");

    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await;
    });

    // ---- Drive an OpenAI-shaped chat completion --------------------------
    let req_body = serde_json::json!({
        "model": "gpt-4o-mini",
        "messages": [{"role": "user", "content": "Hello there."}],
        "temperature": 0.5,
        "max_tokens": 64,
    });
    let resp = crate::helpers::http_client()
        .post(format!("http://{local_addr}/mock/v1/chat/completions"))
        .json(&req_body)
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 200);
    let _body = resp.bytes().await.expect("read body");

    // ---- Stop the server, drain in-flight, flush --------------------------
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
    handle.shutdown(Duration::from_secs(5)).await;

    // ---- Assert no leaks --------------------------------------------------
    // After `handle.shutdown` returns, the §11.3 task tracker has drained
    // (the parse-and-record task's token has dropped) and the OTLP exporter
    // has flushed. Every span the detector saw open should have closed.
    let still_open = detector.open_spans();
    assert!(
        still_open.is_empty(),
        "spans still open after clean shutdown: {:#?}",
        detector.debug_open_spans(),
    );
}
