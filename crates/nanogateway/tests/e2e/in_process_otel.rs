//! In-process span-leak verification.
//!
//! The other tests in this directory run the gateway as a subprocess. That's
//! the right shape for testing exporter wiring and graceful-shutdown signal
//! handling, but it cannot exercise [`SpanLeakDetector`]: the detector is a
//! [`tracing_subscriber::Layer`] that observes spans in *its own* process,
//! and a subprocess gateway is opaque from here.
//!
//! This test constructs the gateway router and observability handle in the
//! test process itself, drives real OpenAI-shaped requests through the
//! canned upstream — one for each parsed route (`/v1/chat/completions`,
//! `/v1/responses`) — gracefully shuts down the server, and then asserts
//! two things:
//!
//! 1. The leak detector saw `on_close` for every span it observed in
//!    `on_new_span`. The CLIENT inference span is the interesting one: the
//!    response-body tee spawns a parse-and-record task that holds a clone
//!    of the inner span across an `await` boundary (see `proxy.rs` §7), and
//!    this is the leak shape `SpanLeakDetector`'s docstring calls out.
//! 2. The parser → `IntoGenAi` → span-record pipeline populated the expected
//!    `gen_ai.*` attributes on each CLIENT span. The subprocess-based tests
//!    in [`super::otel`] cover this for chat; doing it again here covers
//!    Responses-API specifically, including the
//!    `gen_ai.usage.reasoning.output_tokens` attribute the canned mock
//!    populates only for that route.
//!
//! ## Why this is the only in-process test in the e2e binary
//!
//! `tracing::subscriber::set_global_default` is one-shot per process; the
//! integration-test runner shares one process across all `#[tokio::test]`
//! cases in the binary. That means **only one test** in this binary can
//! install a subscriber. New parser routes are added as additional [`Case`]s
//! driven from the same test rather than as new `#[tokio::test]`s. If a
//! second subscriber-installing test is ever genuinely needed, move it to
//! its own `tests/<name>.rs` file (each top-level test file becomes its
//! own binary).
//!
//! [`SpanLeakDetector`]: nanogateway_otel::SpanLeakDetector

use super::helpers::start_canned_genai_upstream;
use nanogateway::proxy;
use nanogateway_config::{Config, OtlpProtocol, ResolvedOtlpTracesConfig};
use nanogateway_otel::test_collector::OtlpTestCollector;
use nanogateway_otel::{
    HttpTraceState, LogFormat, SpanLeakDetector, http_trace_middleware, setup_observability,
};
use opentelemetry_proto::tonic::common::v1::any_value::Value as AnyValueInner;
use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue};
use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, Span};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tower_http::decompression::RequestDecompressionLayer;

/// OTLP span-kind enum: 3 == CLIENT. We want the inner inference span,
/// which the proxy records as `otel.kind = "client"`.
const SPAN_KIND_CLIENT: i32 = 3;

/// One request to drive through the in-process gateway, plus the
/// expectations the resulting CLIENT span must satisfy.
struct Case {
    /// Path on the proxy (e.g. `/v1/proxy/mock/v1/chat/completions`). The
    /// `/v1/proxy/{provider}/` prefix selects the provider; the remainder
    /// routes to the matching special route.
    path: &'static str,
    body: serde_json::Value,
    /// Value of `gen_ai.request.model` that uniquely identifies this case's
    /// CLIENT span among the captured spans. Each case sends a distinct
    /// model so the assertion can pick the right span by model.
    request_model: &'static str,
    /// Required `gen_ai.*` attributes on the resulting CLIENT span. String
    /// attributes either match exactly (`Eq`) or contain a substring
    /// (`Contains`); ints match exactly.
    expected_string_attrs: &'static [(&'static str, StrMatch)],
    expected_int_attrs: &'static [(&'static str, i64)],
}

/// How a captured string attribute is checked.
#[derive(Debug, Clone, Copy)]
enum StrMatch {
    Eq(&'static str),
    Contains(&'static str),
}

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
        .route("/v1/proxy/", any(proxy::proxy_handler))
        .route("/v1/proxy/{*path}", any(proxy::proxy_handler))
        .layer(DefaultBodyLimit::max(100 * 1024 * 1024))
        .layer(RequestDecompressionLayer::new())
        .layer(from_fn_with_state(trace_state, http_trace_middleware))
        .with_state(state)
}

/// Pull a string-typed attribute off an OTLP `KeyValue` list. Mirrors the
/// same-named helper in `super::otel`; duplicated locally because the
/// privacy boundary between sibling test modules would require lifting it
/// out to `helpers.rs`, which feels like more API surface than warranted
/// for two callsites.
fn string_attr<'a>(kvs: &'a [KeyValue], key: &str) -> Option<&'a str> {
    kvs.iter()
        .find(|kv| kv.key == key)
        .and_then(|kv| kv.value.as_ref())
        .and_then(|AnyValue { value }| value.as_ref())
        .and_then(|v| match v {
            AnyValueInner::StringValue(s) => Some(s.as_str()),
            _ => None,
        })
}

fn int_attr(kvs: &[KeyValue], key: &str) -> Option<i64> {
    kvs.iter()
        .find(|kv| kv.key == key)
        .and_then(|kv| kv.value.as_ref())
        .and_then(|AnyValue { value }| value.as_ref())
        .and_then(|v| match v {
            AnyValueInner::IntValue(i) => Some(*i),
            _ => None,
        })
}

/// Iterator over every `Span` across every `ResourceSpans`/`ScopeSpans`
/// payload the collector ingested.
fn all_spans(captured: &[ResourceSpans]) -> impl Iterator<Item = &Span> {
    captured
        .iter()
        .flat_map(|rs| rs.scope_spans.iter())
        .flat_map(|ss| ss.spans.iter())
}

/// Poll the collector until at least `n` CLIENT-kind spans have been
/// captured, or the deadline elapses. The OTLP exporter doesn't expose
/// flush-completion synchronously even after `handle.shutdown` returns —
/// `BatchSpanProcessor.Shutdown` only guarantees the *attempt* to flush,
/// not the completion of the receive-side HTTP roundtrip — so a short
/// poll keeps the assertion robust without an unconditional sleep.
async fn wait_for_client_spans(collector: &OtlpTestCollector, n: usize, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let captured = collector.captured_spans();
        let client_count = all_spans(&captured)
            .filter(|s| s.kind == SPAN_KIND_CLIENT)
            .count();
        if client_count >= n {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn test_in_process_no_span_leak_after_clean_shutdown() {
    // ---- Wire observability with the leak detector layer ------------------
    let detector = SpanLeakDetector::new();
    let mut handle =
        setup_observability(LogFormat::Pretty, detector.clone()).expect("install subscriber");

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
        max_attribute_bytes: 4 * 1024 * 1024,
    };
    handle.enable_otel(&resolved).expect("enable otel");

    // ---- Build gateway state from a TOML config ---------------------------
    // Going through the public `Config::from_file` path keeps this honest —
    // any future config-shape change shows up here exactly as it would for
    // production. The provider registers both parsed special routes so the
    // single in-process subscriber install drives both code paths.
    let mock_port = start_canned_genai_upstream();
    let config_toml = format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        otel_provider_name = "openai"
        special_routes = [
            {{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }},
            {{ type = "openai_v1_responses", route = "/v1/responses" }},
        ]
        "#,
    );
    let mut config_file = tempfile::NamedTempFile::new().expect("temp file");
    std::io::Write::write_all(&mut config_file, config_toml.as_bytes()).expect("write config");
    let loaded = Config::from_file(config_file.path()).expect("parse config");
    let user_specified: HashSet<String> = loaded.user_specified_providers;
    let state = Arc::new(
        proxy::AppState::new(loaded.config, &user_specified, None, None, resolved)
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

    // ---- Drive one request per parsed route -------------------------------
    // Each case exercises one parser's request/response pipeline. Running
    // both inside the same test (rather than as separate `#[tokio::test]`s)
    // keeps the single-subscriber-per-process constraint honored — see the
    // module-level doc comment.
    let cases = [
        Case {
            path: "/v1/proxy/mock/v1/chat/completions",
            body: serde_json::json!({
                "model": "gpt-4o-mini",
                "messages": [{"role": "user", "content": "Hello there."}],
                "temperature": 0.5,
                "max_tokens": 64,
            }),
            request_model: "gpt-4o-mini",
            expected_string_attrs: &[
                ("gen_ai.provider.name", StrMatch::Eq("openai")),
                ("gen_ai.operation.name", StrMatch::Eq("chat")),
                ("gen_ai.response.id", StrMatch::Eq("chatcmpl-mock-001")),
                ("gen_ai.response.model", StrMatch::Eq("gpt-4o-mini-2024")),
                ("gen_ai.input.messages", StrMatch::Contains("Hello there.")),
                (
                    "gen_ai.output.messages",
                    StrMatch::Contains("Hi from the canned mock."),
                ),
                ("gen_ai.response.finish_reasons", StrMatch::Contains("stop")),
            ],
            expected_int_attrs: &[
                ("gen_ai.request.max_tokens", 64),
                ("gen_ai.usage.input_tokens", 11),
                ("gen_ai.usage.output_tokens", 7),
            ],
        },
        Case {
            path: "/v1/proxy/mock/v1/responses",
            body: serde_json::json!({
                "model": "gpt-5",
                "input": "Hello there.",
                "max_output_tokens": 64,
            }),
            request_model: "gpt-5",
            expected_string_attrs: &[
                ("gen_ai.provider.name", StrMatch::Eq("openai")),
                // OpenaiV1Responses maps to "chat" — closest predefined
                // value (see `genai_attrs::operation_name_for`).
                ("gen_ai.operation.name", StrMatch::Eq("chat")),
                ("gen_ai.response.id", StrMatch::Eq("resp_mock-001")),
                ("gen_ai.response.model", StrMatch::Eq("gpt-5")),
                ("gen_ai.input.messages", StrMatch::Contains("Hello there.")),
                (
                    "gen_ai.output.messages",
                    StrMatch::Contains("Hi from the canned mock."),
                ),
                ("gen_ai.response.finish_reasons", StrMatch::Contains("stop")),
            ],
            expected_int_attrs: &[
                ("gen_ai.request.max_tokens", 64),
                ("gen_ai.usage.input_tokens", 11),
                ("gen_ai.usage.output_tokens", 9),
                // The reasoning-tokens breakdown is what the canned
                // Responses-API mock emits in `output_tokens_details`. The
                // chat-completions case never sets this (the mock there
                // doesn't include the breakdown) — so checking it on the
                // Responses case alone proves the new attribute is wired
                // end-to-end through this parser specifically.
                ("gen_ai.usage.reasoning.output_tokens", 4),
            ],
        },
    ];
    let client = crate::helpers::http_client();
    for case in &cases {
        let resp = client
            .post(format!("http://{local_addr}{}", case.path))
            .json(&case.body)
            .send()
            .await
            .expect("send");
        assert_eq!(resp.status(), 200, "request to {} failed", case.path);
        let _body = resp.bytes().await.expect("read body");
    }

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

    // ---- Assert CLIENT-span attributes -----------------------------------
    // Poll briefly: `handle.shutdown` returns once the exporter's flush
    // attempt has been dispatched, but the receive-side HTTP roundtrip into
    // the in-process collector still has to complete.
    assert!(
        wait_for_client_spans(&collector, cases.len(), Duration::from_secs(5)).await,
        "fewer than {} CLIENT spans captured by the collector",
        cases.len(),
    );
    let captured = collector.captured_spans();
    for case in &cases {
        let client_span = all_spans(&captured)
            .find(|s| {
                s.kind == SPAN_KIND_CLIENT
                    && string_attr(&s.attributes, "gen_ai.request.model")
                        == Some(case.request_model)
            })
            .unwrap_or_else(|| {
                panic!(
                    "no CLIENT span with gen_ai.request.model = `{}`: {captured:#?}",
                    case.request_model,
                )
            });
        for (key, expected) in case.expected_string_attrs {
            let actual = string_attr(&client_span.attributes, key).unwrap_or_else(|| {
                panic!(
                    "case `{}`: missing string attribute `{key}` on CLIENT span: {client_span:#?}",
                    case.path,
                )
            });
            match expected {
                StrMatch::Eq(want) => assert_eq!(
                    &actual, want,
                    "case `{}`: attribute `{key}` mismatch",
                    case.path,
                ),
                StrMatch::Contains(needle) => assert!(
                    actual.contains(needle),
                    "case `{}`: attribute `{key}` = `{actual}` does not contain `{needle}`",
                    case.path,
                ),
            }
        }
        for (key, want) in case.expected_int_attrs {
            let got = int_attr(&client_span.attributes, key).unwrap_or_else(|| {
                panic!(
                    "case `{}`: missing int attribute `{key}` on CLIENT span: {client_span:#?}",
                    case.path,
                )
            });
            assert_eq!(
                got, *want,
                "case `{}`: attribute `{key}` mismatch",
                case.path
            );
        }
    }
}
