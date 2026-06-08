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
//! `/v1/responses`) — gracefully shuts down the server, and then asserts:
//!
//! 1. The leak detector saw `on_close` for every span it observed in
//!    `on_new_span`. The CLIENT inference span is the interesting one: the
//!    response-body tee spawns a parse-and-record task that holds a clone
//!    of the inner span across an `await` boundary (see `proxy.rs` §7), and
//!    this is the leak shape `SpanLeakDetector`'s docstring calls out.
//! 2. The parser → `IntoGenAi` → span-record pipeline populated the
//!    expected `gen_ai.*` attributes on each CLIENT span. The
//!    subprocess-based tests in [`super::otel`] cover this for chat;
//!    doing it again here covers Responses-API specifically, including the
//!    `gen_ai.usage.reasoning.output_tokens` attribute the canned mock
//!    populates only for that route.
//!
//! ## Wiring (migrated to upstream `tensorzero-otel`)
//!
//! - Subscriber installed via
//!   [`tensorzero_otel::setup_observability_with_exporter_override`] with a
//!   `CapturingOtelExporter` so the test can read `SpanData` directly without
//!   running an OTLP server. The leak detector is owned by the resulting
//!   [`ObservabilityHandle::leak_detector`] (`Some` because we depend on
//!   `tensorzero-otel/e2e_tests`).
//! - The router mirrors `nanogateway/src/main.rs`: catch-all proxy routes
//!   wrapped with `apply_top_level_otel_http_trace_layer`. The §10.1
//!   capture-content opt-out is resolved inside `proxy_handler` (gateway-wide
//!   `AppState.capture_content_default` merged with the per-request
//!   `nanogateway-otel-capture-content` header), so there's no separate
//!   middleware to mount here. `overhead_tracking_middleware` lives in the
//!   binary crate and is omitted — the assertions don't depend on it, and
//!   pulling it in would require exposing `nanogateway::router`/`overhead`
//!   from the lib.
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

use super::helpers::start_canned_genai_upstream;
use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::routing::any;
use nanogateway::proxy;
use nanogateway_config::{Config, ResolvedOtlpTracesConfig};
use opentelemetry::Value;
use opentelemetry::trace::SpanKind;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::trace::{SpanData, SpanExporter};
use secrecy::SecretString;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tensorzero_auth::key::TensorZeroApiKey;
use tensorzero_auth::middleware::RequestApiKeyExtension;
use tensorzero_auth::postgres::KeyInfo;
use tensorzero_otel::{
    LogFormat, ObservabilityHandle, ObservabilitySettings, OtelEnabledRoutes, OtlpProtocol,
    RouterExt, TracerWrapper, default_response_error_extractor,
    setup_observability_with_exporter_override,
};
use tower_http::decompression::RequestDecompressionLayer;

/// Synthetic caller identity attached to every request by
/// [`inject_synthetic_auth`]. Pins the values the test asserts on the
/// emitted CLIENT span — see the `key.*` expectations on each `Case`.
const TEST_ORGANIZATION: &str = "test_org";
const TEST_WORKSPACE: &str = "test_workspace";
const TEST_PUBLIC_ID: &str = "testpubid001";

/// `ObservabilitySettings` for the test. Mirrors the gateway binary's
/// constants in `main.rs` so the same scope name / metric name / log
/// directives apply to spans emitted under test.
const TEST_OBSERVABILITY_SETTINGS: ObservabilitySettings = ObservabilitySettings {
    service_name: "nanogateway-leak-detector-e2e",
    tracer_name: "nanogateway",
    overhead_metric_name: "nanogateway_inference_latency_overhead_seconds",
    // Mirror the binary's rebrand of the custom OTLP header families.
    otlp_header_prefix: "nanogateway",
    default_log_directives: "warn,nanogateway=info,nanogateway_otel=info",
    debug_log_directives: "warn,nanogateway=debug,nanogateway_otel=debug",
    // Overhead layer requires a Prometheus `metrics` recorder to be installed;
    // we don't install one in this test, so leave the histogram off.
    register_overhead_layer: false,
    // Doesn't matter — this test installs an in-memory `SpanExporter` override
    // via `setup_observability_with_exporter_override`, so the OTLP transport
    // is never built. Field is required, value is unused.
    otlp_protocol: OtlpProtocol::HttpBinary,
};

/// In-memory `SpanExporter` that stores every `export()`-ed `SpanData`
/// without dropping them on shutdown. Mirrors the pattern used by
/// `tensorzero-core`'s own otel e2e tests
/// (`tensorzero-core/tests/e2e/otel.rs::CapturingOtelExporter`).
///
/// The SDK's `InMemorySpanExporter` would otherwise work, but its
/// `shutdown_with_timeout` clears the buffer by default and the
/// `keep_records_on_shutdown` builder method is `#[cfg(test)]`-gated
/// inside `opentelemetry_sdk`. Rolling our own is simpler than reaching
/// inside that gate.
#[derive(Clone, Debug)]
struct CapturingOtelExporter {
    spans: Arc<Mutex<Vec<SpanData>>>,
}

impl CapturingOtelExporter {
    fn new() -> Self {
        Self {
            spans: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn take_spans(&self) -> Vec<SpanData> {
        std::mem::take(&mut self.spans.lock().expect("spans lock poisoned"))
    }
}

impl SpanExporter for CapturingOtelExporter {
    async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
        self.spans
            .lock()
            .expect("spans lock poisoned")
            .extend(batch);
        Ok(())
    }
}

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

/// Build the same router shape as `nanogateway::main`. Kept inline rather
/// than reusing `nanogateway::router::router()` because that lives in the
/// binary crate, not the library, and isn't reachable from this test
/// target.
fn build_app(state: Arc<proxy::AppState>, tracer: Option<Arc<TracerWrapper>>) -> Router {
    // Route templates registered on the proxy router. The upstream OTel
    // middleware compares `MatchedPath::as_str()` against this list to
    // decide whether to open a SERVER span.
    let proxy_otel_routes = OtelEnabledRoutes {
        routes: vec!["/v1/proxy/", "/v1/proxy/{*path}"],
    };
    Router::new()
        .route("/v1/proxy/", any(proxy::proxy_handler))
        .route("/v1/proxy/{*path}", any(proxy::proxy_handler))
        .layer(axum::middleware::from_fn(inject_synthetic_auth))
        .layer(DefaultBodyLimit::max(100 * 1024 * 1024))
        .layer(RequestDecompressionLayer::new())
        .apply_top_level_otel_http_trace_layer(
            tracer,
            proxy_otel_routes,
            default_response_error_extractor,
        )
        .with_state(state)
}

/// Stand-in for `tensorzero_auth::tensorzero_auth_middleware`: attaches a
/// fixed `RequestApiKeyExtension` to every request so `proxy_handler` and
/// `send_attempt` see a populated caller identity without needing a live
/// Postgres pool. The fixed organization/workspace/public-id values are
/// asserted on the emitted CLIENT span below — they pin the new `key.*`
/// recording in `upstream.rs`.
async fn inject_synthetic_auth(
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let api_key = TensorZeroApiKey {
        public_id: TEST_PUBLIC_ID.to_owned(),
        hashed_long_key: SecretString::from("test_hash"),
    };
    let key_info = KeyInfo {
        public_id: TEST_PUBLIC_ID.to_owned(),
        organization: TEST_ORGANIZATION.to_owned(),
        workspace: TEST_WORKSPACE.to_owned(),
        description: None,
        created_at: chrono::Utc::now(),
        disabled_at: None,
        expires_at: None,
    };
    req.extensions_mut().insert(RequestApiKeyExtension {
        api_key: Arc::new(api_key),
        key_info,
    });
    next.run(req).await
}

/// Pull a string-typed attribute off a `SpanData.attributes` list. The
/// upstream SDK doesn't dedupe duplicate keys, so we take the LAST match —
/// matches OTel "latest-write-wins" semantics. Mirrors the same change
/// applied to `string_attr` in [`super::otel`].
fn string_attr<'a>(attrs: &'a [opentelemetry::KeyValue], key: &str) -> Option<&'a str> {
    attrs
        .iter()
        .rev()
        .find(|kv| kv.key.as_str() == key)
        .and_then(|kv| match &kv.value {
            Value::String(s) => Some(s.as_str()),
            _ => None,
        })
}

fn int_attr(attrs: &[opentelemetry::KeyValue], key: &str) -> Option<i64> {
    attrs
        .iter()
        .rev()
        .find(|kv| kv.key.as_str() == key)
        .and_then(|kv| match &kv.value {
            Value::I64(i) => Some(*i),
            _ => None,
        })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_in_process_no_span_leak_after_clean_shutdown() {
    // ---- Wire observability with the capturing exporter + leak detector ----
    // The leak detector is installed by `setup_observability_with_exporter_override`
    // when `tensorzero-otel/e2e_tests` is enabled; we just pull it off the
    // returned handle.
    let exporter = CapturingOtelExporter::new();
    let ObservabilityHandle {
        delayed_otel,
        delayed_debug_logs: _,
        otel_tracer,
        leak_detector,
    } = setup_observability_with_exporter_override(
        LogFormat::Pretty,
        Some(exporter.clone()),
        TEST_OBSERVABILITY_SETTINGS,
    )
    .await
    .expect("install subscriber");

    delayed_otel
        .expect("build OTel exporter")
        .enable_otel()
        .expect("enable otel");

    let leak_detector = leak_detector.expect(
        "leak detector should be `Some` under tensorzero-otel/e2e_tests; \
         check the test-binary feature wiring if this panics",
    );
    let otel_tracer = otel_tracer.expect("otel tracer should be wired by setup_observability");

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
    // `capture_content = true`: parsers must record
    // `gen_ai.input.messages` / `gen_ai.output.messages` so the case
    // assertions can pin their shape. Body caps mirror the gateway's
    // 4 MiB defaults so the parse path stays enabled for the
    // canned-upstream payloads. `enabled = false` because the OTel
    // transport was already wired up by `setup_observability_with_exporter_override`
    // + `enable_otel()` above; we don't fire `DelayedOtelEnable` a
    // second time here.
    let observability = ResolvedOtlpTracesConfig {
        enabled: false,
        capture_content: true,
        request_body_cap_bytes: 4 * 1024 * 1024,
        response_body_cap_bytes: 4 * 1024 * 1024,
        max_attribute_bytes: 4 * 1024 * 1024,
    };
    let state = Arc::new(
        proxy::AppState::new(loaded.config, &user_specified, None, None, observability)
            .await
            .expect("AppState::new"),
    );

    let app = build_app(state, Some(Arc::clone(&otel_tracer)));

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
                ("key.organization", StrMatch::Eq(TEST_ORGANIZATION)),
                ("key.workspace", StrMatch::Eq(TEST_WORKSPACE)),
                ("key.public_id", StrMatch::Eq(TEST_PUBLIC_ID)),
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
                ("key.organization", StrMatch::Eq(TEST_ORGANIZATION)),
                ("key.workspace", StrMatch::Eq(TEST_WORKSPACE)),
                ("key.public_id", StrMatch::Eq(TEST_PUBLIC_ID)),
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

    // ---- Drive a handful of error-path requests through the same
    // subscriber so the leak-detector assertion below also covers
    // `proxy_handler`'s early-error branches. Each early-error path
    // returns *before* `send_attempt` opens an inner CLIENT span, so
    // there's no `Case`-shaped assertion to add — the leak count is the
    // only signal that matters. If a future regression starts opening a
    // span on these paths and forgets to close it, the leak assertion
    // below trips. See `super::otel` for the corresponding attribute
    // assertions on the subprocess gateway.
    //
    // - Unknown provider (404) — `proxy_handler` returns before parsing
    //   the body.
    // - Invalid JSON body (400) — provider exists, but the body parse
    //   fails before dispatch.
    let unknown_resp = client
        .post(format!(
            "http://{local_addr}/v1/proxy/fake_provider/12341124341235"
        ))
        .json(&serde_json::json!({"foo": "bar"}))
        .send()
        .await
        .expect("send unknown-provider request");
    assert_eq!(
        unknown_resp.status(),
        404,
        "unknown provider must surface as 404",
    );
    let _ = unknown_resp.bytes().await.expect("read body");

    let invalid_json_resp = client
        .post(format!(
            "http://{local_addr}/v1/proxy/mock/v1/chat/completions"
        ))
        .header("Content-Type", "application/json")
        .body("this is not valid json {{{")
        .send()
        .await
        .expect("send invalid-json request");
    assert_eq!(
        invalid_json_resp.status(),
        400,
        "invalid JSON body must surface as 400",
    );
    let _ = invalid_json_resp.bytes().await.expect("read body");

    // ---- Stop the server, drain in-flight, flush --------------------------
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
    // `TracerWrapper::shutdown` polls indefinitely waiting for the
    // `InFlightOtelOnlySpan` token-tracker to drain; wrap in a timeout to
    // bound test runtime if a span ever leaks. We assert on the leak
    // detector below regardless.
    let _ = tokio::time::timeout(
        Duration::from_secs(15),
        otel_tracer.shutdown(Some(&leak_detector)),
    )
    .await;

    // ---- Assert no leaks --------------------------------------------------
    // After shutdown returns, the task tracker has drained (the
    // parse-and-record task's token has dropped) and the OTLP exporter
    // has flushed. Every span the detector saw open should have closed.
    let open_count = leak_detector.open_span_count();
    assert_eq!(
        open_count,
        0,
        "spans still open after clean shutdown: {:#?}",
        leak_detector.format_active_spans(),
    );

    // ---- Assert CLIENT-span attributes -----------------------------------
    // `shutdown` flushes the batch span processor synchronously, so by the
    // time it returns every exported span is in our buffer — no polling
    // needed unlike the OTLP-HTTP roundtrip path.
    let captured = exporter.take_spans();
    let client_spans: Vec<&SpanData> = captured
        .iter()
        .filter(|s| s.span_kind == SpanKind::Client)
        .collect();
    assert!(
        client_spans.len() >= cases.len(),
        "expected at least {} CLIENT spans, got {}: {captured:#?}",
        cases.len(),
        client_spans.len(),
    );
    for case in &cases {
        let client_span = client_spans
            .iter()
            .copied()
            .find(|s| {
                string_attr(&s.attributes, "gen_ai.request.model") == Some(case.request_model)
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
