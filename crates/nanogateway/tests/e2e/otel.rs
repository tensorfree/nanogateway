//! End-to-end OTel export verification.
//!
//! Spins up: an in-process `OtlpTestCollector` (axum receiver for OTLP/HTTP
//! protobuf), the mock upstream from `helpers`, and the real gateway binary
//! pointed at both. Sends a request through the gateway, then sends SIGTERM
//! and waits — the gateway's graceful-shutdown path flushes the OTLP batch
//! exporter, which lands the captured spans in the collector before the
//! child process exits.
//!
//! Two layers of coverage:
//!
//! 1. **Trace-context middleware** (`test_otel_server_span_exported_with_http_attributes`,
//!    `test_otel_traceparent_propagated_to_upstream`) — exercises §11.4 resource
//!    attributes and the §8.1 SERVER span attributes that PR 4 emits, plus
//!    §9 W3C `traceparent` extraction + injection.
//! 2. **Parser → `IntoGenAi` → span-record pipeline** (the four
//!    `*_emits_gen_ai_attributes` / `*_aggregates_into_gen_ai_attributes` tests)
//!    — drives a request through the gateway against a canned-response upstream
//!    that mirrors real OpenAI / Anthropic shapes, then asserts the inner
//!    CLIENT span carries the `gen_ai.*` request and response attributes the
//!    parser/mapper should have populated.
//!
//! Skipped without the `e2e_tests` feature flag.

use super::helpers::{
    start_canned_genai_upstream, start_failing_stream_upstream, start_gateway, start_mock_upstream,
    write_config, write_mock_provider_config,
};
use nanogateway_otel::test_collector::OtlpTestCollector;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::any_value::Value as AnyValueInner;
use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue};
use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, Span};
use prost::Message;
use std::time::Duration;

#[tokio::test]
async fn test_otel_collector_self_check() {
    // Smoke test that the collector receives + decodes a hand-crafted
    // protobuf POST. Catches regressions in the routing/decoder path
    // without needing the full gateway harness — useful when the larger
    // e2e tests start failing.
    let collector = OtlpTestCollector::start().await;
    let req = ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans::default()],
    };
    let mut buf = Vec::new();
    req.encode(&mut buf).expect("encode protobuf");

    let resp = crate::helpers::http_client()
        .post(collector.traces_url())
        .header("content-type", "application/x-protobuf")
        .body(buf)
        .send()
        .await
        .expect("post to collector");
    assert_eq!(resp.status(), 200);
    assert!(collector.wait_for_spans(1, Duration::from_secs(2)).await);
}

/// Pull a string attribute off a list of `KeyValue` pairs. Returns `None`
/// if the key is missing or the value isn't a string. Used to read both
/// resource attributes (on `Resource`) and span attributes (on `Span`).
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

/// Same as [`string_attr`] but for integer attributes
/// (`gen_ai.usage.input_tokens`, etc.). The OTel SDK encodes Rust `i64`
/// values as `IntValue`.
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

/// Span-kind enum from the OTLP proto: 0 unspecified, 1 internal,
/// 2 server, 3 client, 4 producer, 5 consumer. We assert on `Client (3)`
/// for the inner inference span and `Server (2)` for the trace-context
/// middleware's outer span.
const SPAN_KIND_CLIENT: i32 = 3;

fn all_spans(captured: &[ResourceSpans]) -> impl Iterator<Item = (&ResourceSpans, &Span)> {
    captured
        .iter()
        .flat_map(|rs| rs.scope_spans.iter().map(move |ss| (rs, ss)))
        .flat_map(|(rs, ss)| ss.spans.iter().map(move |s| (rs, s)))
}

#[tokio::test]
async fn test_otel_server_span_exported_with_http_attributes() {
    // 1. Bring up the in-process collector.
    let collector = OtlpTestCollector::start().await;

    // 2. Mock upstream + config that points the gateway at it.
    let mock_port = start_mock_upstream();
    let config = write_mock_provider_config(mock_port);

    // 3. Gateway with OTLP env pointed at the collector. `http/protobuf`
    //    is required because the collector only handles that wire — gRPC
    //    would need tonic's server stubs which we deliberately omit.
    let gw = start_gateway(
        Some(config.path()),
        vec![
            ("OTEL_EXPORTER_OTLP_ENDPOINT", &collector.traces_url()),
            ("OTEL_EXPORTER_OTLP_PROTOCOL", "http/protobuf"),
            ("OTEL_SERVICE_NAME", "nanogateway-otel-e2e"),
        ],
    );

    // 4. Drive a request through. /mock/health hits the catch-all on the
    //    mock upstream, returning 200. The gateway opens a SERVER span,
    //    proxies, closes it.
    let resp = crate::helpers::http_client()
        .get(gw.url("/mock/health"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);

    // 5. Graceful shutdown. The OTLP batch processor doesn't flush until
    //    the SDK is shut down; SIGTERM triggers `graceful_shutdown` in
    //    main.rs, which calls `ObservabilityHandle::shutdown` and drains
    //    the exporter.
    // Run on a blocking thread — `shutdown_gracefully` polls the child
    // process synchronously, and on a single-threaded `#[tokio::test]`
    // runtime that would starve the in-process collector's axum task and
    // the OTLP POST would never get accepted.
    tokio::task::spawn_blocking(move || gw.shutdown_gracefully(Duration::from_secs(20)))
        .await
        .expect("shutdown task panicked");

    // 6. Spans should now be in the collector. Poll briefly in case the
    //    HTTP POST is mid-flight at SIGTERM-receipt time.
    assert!(
        collector.wait_for_spans(1, Duration::from_secs(5)).await,
        "no spans received from gateway",
    );

    // 7. Assert resource attributes — §11.4.
    let captured = collector.captured_spans();
    let any_resource_has_service_name = captured.iter().any(|rs| {
        rs.resource
            .as_ref()
            .map(|r| string_attr(&r.attributes, "service.name") == Some("nanogateway-otel-e2e"))
            .unwrap_or(false)
    });
    assert!(
        any_resource_has_service_name,
        "no resource carries service.name=nanogateway-otel-e2e: {captured:#?}",
    );

    // 8. Assert at least one SERVER span carries the HTTP semconv tuple
    //    PR 4 emits. We look for the `http.route` synthesized as
    //    `/{provider}` (so `/mock` here) plus a `GET` method.
    let mut found_http_span = false;
    for (_rs, span) in all_spans(&captured) {
        let route = string_attr(&span.attributes, "http.route");
        let method = string_attr(&span.attributes, "http.request.method");
        if route == Some("/mock") && method == Some("GET") {
            found_http_span = true;
            break;
        }
    }
    assert!(
        found_http_span,
        "no SERVER span with http.route=/mock and http.request.method=GET: {captured:#?}",
    );
}

#[tokio::test]
async fn test_otel_traceparent_propagated_to_upstream() {
    // The middleware extracts inbound `traceparent` and the inner CLIENT
    // span injects an outbound `traceparent` toward the upstream. The mock
    // server's `/headers` route echoes the request headers as JSON, so we
    // can read what the gateway sent.
    let collector = OtlpTestCollector::start().await;
    let mock_port = start_mock_upstream();
    let config = write_mock_provider_config(mock_port);

    let gw = start_gateway(
        Some(config.path()),
        vec![
            ("OTEL_EXPORTER_OTLP_ENDPOINT", &collector.traces_url()),
            ("OTEL_EXPORTER_OTLP_PROTOCOL", "http/protobuf"),
            ("OTEL_SERVICE_NAME", "nanogateway-otel-e2e"),
        ],
    );

    // W3C traceparent format: `00-<32 hex trace>-<16 hex span>-01`.
    let inbound_traceparent = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
    let resp = crate::helpers::http_client()
        .get(gw.url("/mock/headers"))
        .header("traceparent", inbound_traceparent)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
    let echoed: serde_json::Value = resp.json().await.expect("parse headers");

    let outbound = echoed
        .get("traceparent")
        .and_then(|v| v.as_str())
        .expect("upstream did not see a traceparent header");

    // Outbound traceparent must carry the same trace ID as inbound (so the
    // chain is preserved) but a different span ID (the inner CLIENT span,
    // not the inbound caller's span).
    let inbound_trace_id = &inbound_traceparent[3..35];
    assert!(
        outbound.contains(inbound_trace_id),
        "outbound `traceparent` ({outbound}) must reuse inbound trace ID {inbound_trace_id}",
    );

    // Drain so the test doesn't leak the gateway process. Same blocking-
    // task wrapping as above — see comment in the previous test.
    tokio::task::spawn_blocking(move || gw.shutdown_gracefully(Duration::from_secs(10)))
        .await
        .expect("shutdown task panicked");
    let _ = collector;
}

// =============================================================================
// Inference attribute coverage (CLIENT span)
// =============================================================================
//
// The tests below exercise the parser → IntoGenAi → span-record pipeline
// shipped in PRs 7–10. Each starts a `start_canned_genai_upstream` mock that
// returns a realistic provider response, configures the gateway with a
// `special_routes` declaration so the parser picks up the body, and then
// asserts that the captured CLIENT span carries the `gen_ai.*` attributes
// the request and response sides should have populated.
//
// Coverage matrix (request / response / streaming):
//   - OpenAI Chat Completions:    request + non-streaming response
//   - OpenAI Chat Completions:    streaming aggregation
//   - Anthropic Messages:         request + non-streaming response
//   - Anthropic Messages:         streaming aggregation

/// Standard OTLP env trio for an in-process collector. Pulled out so the
/// inference tests below stay readable.
fn collector_env<'a>(
    collector: &'a OtlpTestCollector,
    traces_url: &'a str,
) -> Vec<(&'a str, &'a str)> {
    let _ = collector;
    vec![
        ("OTEL_EXPORTER_OTLP_ENDPOINT", traces_url),
        ("OTEL_EXPORTER_OTLP_PROTOCOL", "http/protobuf"),
        ("OTEL_SERVICE_NAME", "nanogateway-otel-e2e"),
    ]
}

/// Find the first CLIENT-kind span in the captured payloads. The proxy
/// emits exactly one inference span per request; in tests we only ever
/// drive a single inference, so picking the first match is safe.
fn first_client_span(captured: &[ResourceSpans]) -> Option<&Span> {
    captured
        .iter()
        .flat_map(|rs| rs.scope_spans.iter())
        .flat_map(|ss| ss.spans.iter())
        .find(|s| s.kind == SPAN_KIND_CLIENT)
}

#[tokio::test]
async fn test_otel_openai_chat_inference_emits_gen_ai_attributes() {
    let collector = OtlpTestCollector::start().await;
    let traces_url = collector.traces_url();
    let mock_port = start_canned_genai_upstream();
    // `otel_provider_name = "openai"` exercises PR 11's override path:
    // a user-defined TOML key (`mock`) that wants the spec-blessed
    // `gen_ai.provider.name = "openai"` tag.
    let config = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        otel_provider_name = "openai"
        special_routes = [{{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }}]
        "#,
    ));
    let gw = start_gateway(Some(config.path()), collector_env(&collector, &traces_url));

    let req_body = serde_json::json!({
        "model": "gpt-4o-mini",
        "messages": [{"role": "user", "content": "Hello there."}],
        "temperature": 0.5,
        "max_tokens": 64,
    });
    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1/chat/completions"))
        .json(&req_body)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);

    tokio::task::spawn_blocking(move || gw.shutdown_gracefully(Duration::from_secs(20)))
        .await
        .expect("shutdown task panicked");

    assert!(collector.wait_for_spans(1, Duration::from_secs(5)).await);
    let captured = collector.captured_spans();
    let client = first_client_span(&captured).unwrap_or_else(|| {
        panic!("no CLIENT-kind span in capture: {captured:#?}");
    });

    // --- Identity ---
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.provider.name"),
        Some("openai"),
    );
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.operation.name"),
        Some("chat"),
    );

    // --- Request side ---
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.request.model"),
        Some("gpt-4o-mini"),
    );
    assert_eq!(
        int_attr(&client.attributes, "gen_ai.request.max_tokens"),
        Some(64)
    );
    // `gen_ai.input.messages` is always-on JSON content (capture-content opt-out
    // wasn't sent), so it should round-trip the user message.
    let input_msgs = string_attr(&client.attributes, "gen_ai.input.messages")
        .unwrap_or_else(|| panic!("no gen_ai.input.messages: {client:#?}"));
    assert!(
        input_msgs.contains("Hello there."),
        "input messages missing user content: {input_msgs}",
    );

    // --- Response side ---
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.response.id"),
        Some("chatcmpl-mock-001"),
    );
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.response.model"),
        Some("gpt-4o-mini-2024"),
    );
    assert_eq!(
        int_attr(&client.attributes, "gen_ai.usage.input_tokens"),
        Some(11),
    );
    assert_eq!(
        int_attr(&client.attributes, "gen_ai.usage.output_tokens"),
        Some(7),
    );
    let output_msgs = string_attr(&client.attributes, "gen_ai.output.messages")
        .unwrap_or_else(|| panic!("no gen_ai.output.messages: {client:#?}"));
    assert!(
        output_msgs.contains("Hi from the canned mock."),
        "output messages missing assistant content: {output_msgs}",
    );
    assert!(
        string_attr(&client.attributes, "gen_ai.response.finish_reasons")
            .map(|s| s.contains("stop"))
            .unwrap_or(false),
        "finish_reasons missing 'stop': {client:#?}",
    );
}

#[tokio::test]
async fn test_otel_openai_chat_streaming_aggregates_into_gen_ai_attributes() {
    let collector = OtlpTestCollector::start().await;
    let traces_url = collector.traces_url();
    let mock_port = start_canned_genai_upstream();
    // Different upstream path so the canned SSE handler fires; still the
    // same special-route variant, since our `text/event-stream` detection
    // is based on the upstream `Content-Type`, not the URL.
    let config = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        special_routes = [{{ type = "openai_v1_chat_completions", route = "/v1/chat/completions/stream" }}]
        "#,
    ));
    let gw = start_gateway(Some(config.path()), collector_env(&collector, &traces_url));

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1/chat/completions/stream"))
        .json(&serde_json::json!({
            "model": "gpt-4o-mini",
            "messages": [{"role": "user", "content": "stream please"}],
            "stream": true,
        }))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
    // Drain the stream so the gateway flushes chunks before we send SIGTERM.
    let _body = resp.bytes().await.expect("read stream");

    tokio::task::spawn_blocking(move || gw.shutdown_gracefully(Duration::from_secs(20)))
        .await
        .expect("shutdown task panicked");

    assert!(collector.wait_for_spans(1, Duration::from_secs(5)).await);
    let captured = collector.captured_spans();
    let client = first_client_span(&captured)
        .unwrap_or_else(|| panic!("no CLIENT-kind span in capture: {captured:#?}"));

    // --- Streaming-specific: aggregator stitched chunks into output messages ---
    let output_msgs = string_attr(&client.attributes, "gen_ai.output.messages")
        .unwrap_or_else(|| panic!("no gen_ai.output.messages: {client:#?}"));
    // First chunk emitted "Hi ", second "streaming." — both should have
    // landed in the aggregated assistant message.
    assert!(
        output_msgs.contains("Hi streaming."),
        "streaming aggregation lost chunks: {output_msgs}",
    );
    // Final chunk carried `finish_reason=stop` and a usage block.
    assert_eq!(
        int_attr(&client.attributes, "gen_ai.usage.input_tokens"),
        Some(11),
    );
    assert_eq!(
        int_attr(&client.attributes, "gen_ai.usage.output_tokens"),
        Some(4),
    );
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.response.id"),
        Some("chatcmpl-mock-stream"),
    );
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.response.model"),
        Some("gpt-4o-mini-stream"),
    );
}

#[tokio::test]
async fn test_otel_anthropic_messages_inference_emits_gen_ai_attributes() {
    let collector = OtlpTestCollector::start().await;
    let traces_url = collector.traces_url();
    let mock_port = start_canned_genai_upstream();
    let config = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        otel_provider_name = "anthropic"
        special_routes = [{{ type = "anthropic_v1_messages", route = "/v1/messages" }}]
        "#,
    ));
    let gw = start_gateway(Some(config.path()), collector_env(&collector, &traces_url));

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1/messages"))
        .json(&serde_json::json!({
            "model": "claude-3-5-sonnet",
            "max_tokens": 128,
            "system": "You are concise.",
            "messages": [{"role": "user", "content": "ping"}],
        }))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);

    tokio::task::spawn_blocking(move || gw.shutdown_gracefully(Duration::from_secs(20)))
        .await
        .expect("shutdown task panicked");

    assert!(collector.wait_for_spans(1, Duration::from_secs(5)).await);
    let captured = collector.captured_spans();
    let client = first_client_span(&captured)
        .unwrap_or_else(|| panic!("no CLIENT-kind span in capture: {captured:#?}"));

    assert_eq!(
        string_attr(&client.attributes, "gen_ai.provider.name"),
        Some("anthropic"),
    );
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.operation.name"),
        Some("chat"),
    );
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.request.model"),
        Some("claude-3-5-sonnet"),
    );
    assert_eq!(
        int_attr(&client.attributes, "gen_ai.request.max_tokens"),
        Some(128),
    );
    let system = string_attr(&client.attributes, "gen_ai.system_instructions")
        .unwrap_or_else(|| panic!("no gen_ai.system_instructions: {client:#?}"));
    assert!(
        system.contains("You are concise."),
        "system instructions missing: {system}",
    );

    // Response: the canned handler set `usage.input_tokens=12`,
    // `output_tokens=6`, model echoes the request.
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.response.id"),
        Some("msg_mock-001"),
    );
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.response.model"),
        Some("claude-3-5-sonnet"),
    );
    assert_eq!(
        int_attr(&client.attributes, "gen_ai.usage.input_tokens"),
        Some(12),
    );
    assert_eq!(
        int_attr(&client.attributes, "gen_ai.usage.output_tokens"),
        Some(6),
    );
    assert!(
        string_attr(&client.attributes, "gen_ai.response.finish_reasons")
            .map(|s| s.contains("stop"))
            .unwrap_or(false),
        "finish_reasons missing 'stop' (mapped from end_turn): {client:#?}",
    );
}

#[tokio::test]
async fn test_otel_anthropic_messages_lifts_claude_code_session_header() {
    // Header → attribute mapping exercised end-to-end: the Anthropic
    // request parser pulls `X-Claude-Code-Session-Id` off the request
    // head and lands it on the CLIENT span as `gen_ai.conversation.id`.
    let collector = OtlpTestCollector::start().await;
    let traces_url = collector.traces_url();
    let mock_port = start_canned_genai_upstream();
    let config = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        otel_provider_name = "anthropic"
        special_routes = [{{ type = "anthropic_v1_messages", route = "/v1/messages" }}]
        "#,
    ));
    let gw = start_gateway(Some(config.path()), collector_env(&collector, &traces_url));

    let session_id = "session-e2e-abc-123";
    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1/messages"))
        .header("x-claude-code-session-id", session_id)
        .json(&serde_json::json!({
            "model": "claude-3-5-sonnet",
            "max_tokens": 64,
            "messages": [{"role": "user", "content": "ping"}],
        }))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);

    tokio::task::spawn_blocking(move || gw.shutdown_gracefully(Duration::from_secs(20)))
        .await
        .expect("shutdown task panicked");

    assert!(collector.wait_for_spans(1, Duration::from_secs(5)).await);
    let captured = collector.captured_spans();
    let client = first_client_span(&captured)
        .unwrap_or_else(|| panic!("no CLIENT-kind span in capture: {captured:#?}"));

    assert_eq!(
        string_attr(&client.attributes, "gen_ai.conversation.id"),
        Some(session_id),
        "gen_ai.conversation.id missing or wrong on CLIENT span: {client:#?}",
    );
}

#[tokio::test]
async fn test_otel_upstream_response_stream_error_records_on_span() {
    // Drive the tee's error-capture path end-to-end. The upstream returns
    // a 200 (so the gateway already wrote the response head) and then
    // surfaces a stream error mid-body. The tee should stash the
    // formatted error on `CapturedBody::Full`, and the spawned recording
    // task should flip the inner CLIENT span to ERROR with the matching
    // `error.type` and `nanogateway.otel.response_stream_error` markers.
    let collector = OtlpTestCollector::start().await;
    let traces_url = collector.traces_url();
    let mock_port = start_failing_stream_upstream();
    let config = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        otel_provider_name = "openai"
        special_routes = [{{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }}]
        "#,
    ));
    let gw = start_gateway(Some(config.path()), collector_env(&collector, &traces_url));

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "gpt-4o-mini",
            "messages": [{"role": "user", "content": "ping"}],
        }))
        .send()
        .await
        .expect("send request");
    // The upstream wrote headers before failing, so the gateway forwards
    // a 200. The body itself is truncated; reading it may yield partial
    // bytes or an error — either is fine for this test.
    assert_eq!(resp.status(), 200);
    let _ = resp.bytes().await;

    tokio::task::spawn_blocking(move || gw.shutdown_gracefully(Duration::from_secs(20)))
        .await
        .expect("shutdown task panicked");

    assert!(collector.wait_for_spans(1, Duration::from_secs(5)).await);
    let captured = collector.captured_spans();
    let client = first_client_span(&captured)
        .unwrap_or_else(|| panic!("no CLIENT-kind span: {captured:#?}"));

    // Stream error must flip the span to ERROR with the dedicated
    // `error.type` marker (low-cardinality, distinct from the request-
    // send-side `upstream_request_failed`).
    assert_eq!(
        string_attr(&client.attributes, "error.type"),
        Some("upstream_response_stream_failed"),
        "expected error.type=upstream_response_stream_failed: {client:#?}",
    );
    // OTel SDK exports `otel.status_code = ERROR` as the proto Status
    // field rather than a string attribute, so we read the `status` on
    // the span directly. Status code 2 == ERROR per OTLP proto.
    assert_eq!(
        client.status.as_ref().map(|s| s.code),
        Some(2),
        "expected status.code=ERROR: {client:#?}",
    );
    // The actual upstream error message rides along on the dedicated
    // nanogateway marker. We don't assert on the exact wording (it's
    // shaped by reqwest/hyper internals — "error decoding response body"
    // / "connection closed before message completed" / similar) — only
    // that *some* non-empty diagnostic landed.
    let err_msg = string_attr(&client.attributes, "nanogateway.otel.response_stream_error")
        .unwrap_or_else(|| panic!("no nanogateway.otel.response_stream_error: {client:#?}"));
    assert!(
        !err_msg.is_empty(),
        "response_stream_error must be non-empty",
    );
}

#[tokio::test]
async fn test_otel_anthropic_messages_streaming_aggregates_into_gen_ai_attributes() {
    let collector = OtlpTestCollector::start().await;
    let traces_url = collector.traces_url();
    let mock_port = start_canned_genai_upstream();
    let config = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        special_routes = [{{ type = "anthropic_v1_messages", route = "/v1/messages" }}]
        "#,
    ));
    let gw = start_gateway(Some(config.path()), collector_env(&collector, &traces_url));

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1/messages"))
        .json(&serde_json::json!({
            "model": "claude-3-5-sonnet",
            "max_tokens": 64,
            "stream": true,
            "messages": [{"role": "user", "content": "stream please"}],
        }))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
    let _body = resp.bytes().await.expect("read stream");

    tokio::task::spawn_blocking(move || gw.shutdown_gracefully(Duration::from_secs(20)))
        .await
        .expect("shutdown task panicked");

    assert!(collector.wait_for_spans(1, Duration::from_secs(5)).await);
    let captured = collector.captured_spans();
    let client = first_client_span(&captured)
        .unwrap_or_else(|| panic!("no CLIENT-kind span in capture: {captured:#?}"));

    // The aggregator's per-block state machine should have stitched the
    // two `text_delta` events into a single output message.
    let output_msgs = string_attr(&client.attributes, "gen_ai.output.messages")
        .unwrap_or_else(|| panic!("no gen_ai.output.messages: {client:#?}"));
    assert!(
        output_msgs.contains("Hi streaming."),
        "Anthropic streaming aggregation lost text deltas: {output_msgs}",
    );
    // Usage: message_start carried input_tokens=12, message_delta added
    // output_tokens=4. Anthropic's wire format sends them in separate
    // events, so this also exercises the streaming-side usage merge.
    assert_eq!(
        int_attr(&client.attributes, "gen_ai.usage.input_tokens"),
        Some(12),
    );
    assert_eq!(
        int_attr(&client.attributes, "gen_ai.usage.output_tokens"),
        Some(4),
    );
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.response.id"),
        Some("msg_mock-stream"),
    );
}

// Anthropic Messages on AWS — Claude Platform on AWS (`aws-external-anthropic`).
// Anthropic operates the inference; AWS handles auth + ingress. Wire
// format is byte-identical to vanilla `/v1/messages`, so the parser is
// reused — these tests pin that the new SpecialRoute variant actually
// routes through the dispatch table end-to-end. Provider name is
// configured to `anthropic` since Anthropic operates the service.

#[tokio::test]
async fn test_otel_anthropic_aws_inference_emits_gen_ai_attributes() {
    let collector = OtlpTestCollector::start().await;
    let traces_url = collector.traces_url();
    let mock_port = start_canned_genai_upstream();
    let config = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        otel_provider_name = "anthropic"
        special_routes = [{{ type = "anthropic_aws_v1_messages", route = "/v1/messages" }}]
        "#,
    ));
    let gw = start_gateway(Some(config.path()), collector_env(&collector, &traces_url));

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1/messages"))
        .json(&serde_json::json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 128,
            "messages": [{"role": "user", "content": "ping"}],
        }))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);

    tokio::task::spawn_blocking(move || gw.shutdown_gracefully(Duration::from_secs(20)))
        .await
        .expect("shutdown task panicked");

    assert!(collector.wait_for_spans(1, Duration::from_secs(5)).await);
    let captured = collector.captured_spans();
    let client = first_client_span(&captured)
        .unwrap_or_else(|| panic!("no CLIENT-kind span in capture: {captured:#?}"));

    assert_eq!(
        string_attr(&client.attributes, "gen_ai.provider.name"),
        Some("anthropic"),
    );
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.operation.name"),
        Some("chat"),
    );
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.request.model"),
        Some("claude-sonnet-4-5"),
    );
    assert_eq!(
        int_attr(&client.attributes, "gen_ai.request.max_tokens"),
        Some(128),
    );
    assert_eq!(
        int_attr(&client.attributes, "gen_ai.usage.input_tokens"),
        Some(12),
    );
    assert_eq!(
        int_attr(&client.attributes, "gen_ai.usage.output_tokens"),
        Some(6),
    );
}

#[tokio::test]
async fn test_otel_anthropic_aws_streaming_aggregates_into_gen_ai_attributes() {
    let collector = OtlpTestCollector::start().await;
    let traces_url = collector.traces_url();
    let mock_port = start_canned_genai_upstream();
    let config = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        otel_provider_name = "anthropic"
        special_routes = [{{ type = "anthropic_aws_v1_messages", route = "/v1/messages" }}]
        "#,
    ));
    let gw = start_gateway(Some(config.path()), collector_env(&collector, &traces_url));

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1/messages"))
        .json(&serde_json::json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 64,
            "stream": true,
            "messages": [{"role": "user", "content": "stream please"}],
        }))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
    let _body = resp.bytes().await.expect("read stream");

    tokio::task::spawn_blocking(move || gw.shutdown_gracefully(Duration::from_secs(20)))
        .await
        .expect("shutdown task panicked");

    assert!(collector.wait_for_spans(1, Duration::from_secs(5)).await);
    let captured = collector.captured_spans();
    let client = first_client_span(&captured)
        .unwrap_or_else(|| panic!("no CLIENT-kind span in capture: {captured:#?}"));

    let output_msgs = string_attr(&client.attributes, "gen_ai.output.messages")
        .unwrap_or_else(|| panic!("no gen_ai.output.messages: {client:#?}"));
    assert!(
        output_msgs.contains("Hi streaming."),
        "Anthropic-on-AWS streaming aggregation lost text deltas: {output_msgs}",
    );
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.response.id"),
        Some("msg_mock-stream"),
    );
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.provider.name"),
        Some("anthropic"),
    );
}

// Anthropic Messages on AWS Bedrock — Claude on Bedrock-Mantle. AWS
// operates the inference under Bedrock; the path is `/anthropic/v1/messages`
// and model IDs use the `anthropic.` Bedrock prefix. Wire format is
// otherwise identical to vanilla Anthropic, so the parser is reused —
// distinct variant, distinct billing surface, distinct provider name
// (`aws.bedrock`).

#[tokio::test]
async fn test_otel_aws_bedrock_anthropic_inference_emits_gen_ai_attributes() {
    let collector = OtlpTestCollector::start().await;
    let traces_url = collector.traces_url();
    let mock_port = start_canned_genai_upstream();
    let config = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        otel_provider_name = "aws.bedrock"
        special_routes = [{{ type = "aws_bedrock_anthropic_v1_messages", route = "/anthropic/v1/messages" }}]
        "#,
    ));
    let gw = start_gateway(Some(config.path()), collector_env(&collector, &traces_url));

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/anthropic/v1/messages"))
        .json(&serde_json::json!({
            // Bedrock-Mantle uses the `anthropic.` model-id prefix. The
            // parser preserves it verbatim — it's what observability
            // tooling will see (and what AWS bills against).
            "model": "anthropic.claude-sonnet-4-5",
            "max_tokens": 128,
            "messages": [{"role": "user", "content": "ping"}],
        }))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);

    tokio::task::spawn_blocking(move || gw.shutdown_gracefully(Duration::from_secs(20)))
        .await
        .expect("shutdown task panicked");

    assert!(collector.wait_for_spans(1, Duration::from_secs(5)).await);
    let captured = collector.captured_spans();
    let client = first_client_span(&captured)
        .unwrap_or_else(|| panic!("no CLIENT-kind span in capture: {captured:#?}"));

    assert_eq!(
        string_attr(&client.attributes, "gen_ai.provider.name"),
        Some("aws.bedrock"),
    );
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.operation.name"),
        Some("chat"),
    );
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.request.model"),
        Some("anthropic.claude-sonnet-4-5"),
    );
    assert_eq!(
        int_attr(&client.attributes, "gen_ai.usage.input_tokens"),
        Some(12),
    );
    assert_eq!(
        int_attr(&client.attributes, "gen_ai.usage.output_tokens"),
        Some(6),
    );
}

#[tokio::test]
async fn test_otel_aws_bedrock_anthropic_streaming_aggregates_into_gen_ai_attributes() {
    let collector = OtlpTestCollector::start().await;
    let traces_url = collector.traces_url();
    let mock_port = start_canned_genai_upstream();
    let config = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        otel_provider_name = "aws.bedrock"
        special_routes = [{{ type = "aws_bedrock_anthropic_v1_messages", route = "/anthropic/v1/messages" }}]
        "#,
    ));
    let gw = start_gateway(Some(config.path()), collector_env(&collector, &traces_url));

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/anthropic/v1/messages"))
        .json(&serde_json::json!({
            "model": "anthropic.claude-sonnet-4-5",
            "max_tokens": 64,
            "stream": true,
            "messages": [{"role": "user", "content": "stream please"}],
        }))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
    let _body = resp.bytes().await.expect("read stream");

    tokio::task::spawn_blocking(move || gw.shutdown_gracefully(Duration::from_secs(20)))
        .await
        .expect("shutdown task panicked");

    assert!(collector.wait_for_spans(1, Duration::from_secs(5)).await);
    let captured = collector.captured_spans();
    let client = first_client_span(&captured)
        .unwrap_or_else(|| panic!("no CLIENT-kind span in capture: {captured:#?}"));

    let output_msgs = string_attr(&client.attributes, "gen_ai.output.messages")
        .unwrap_or_else(|| panic!("no gen_ai.output.messages: {client:#?}"));
    assert!(
        output_msgs.contains("Hi streaming."),
        "Bedrock-Mantle Anthropic streaming aggregation lost text deltas: {output_msgs}",
    );
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.provider.name"),
        Some("aws.bedrock"),
    );
}

#[tokio::test]
async fn test_otel_google_ai_studio_inference_emits_gen_ai_attributes() {
    let collector = OtlpTestCollector::start().await;
    let traces_url = collector.traces_url();
    let mock_port = start_canned_genai_upstream();
    let config = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        otel_provider_name = "gcp.gemini"
        special_routes = [{{ type = "google_v1beta_models_generate_content", route = "/v1beta/models/gemini-mock:generateContent" }}]
        "#,
    ));
    let gw = start_gateway(Some(config.path()), collector_env(&collector, &traces_url));

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1beta/models/gemini-mock:generateContent"))
        .json(&serde_json::json!({
            "contents": [{"role": "user", "parts": [{"text": "ping"}]}],
            "systemInstruction": {"parts": [{"text": "Be concise."}]},
            "generationConfig": {"temperature": 0.5, "maxOutputTokens": 64},
        }))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);

    tokio::task::spawn_blocking(move || gw.shutdown_gracefully(Duration::from_secs(20)))
        .await
        .expect("shutdown task panicked");

    assert!(collector.wait_for_spans(1, Duration::from_secs(5)).await);
    let captured = collector.captured_spans();
    let client = first_client_span(&captured)
        .unwrap_or_else(|| panic!("no CLIENT-kind span in capture: {captured:#?}"));

    // Provider + operation tagging.
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.provider.name"),
        Some("gcp.gemini"),
    );
    // Gemini's `:generateContent` endpoint maps to the OTel GenAI
    // `operation.name = "generate_content"` (per the spec; distinct
    // from OpenAI/Anthropic's `chat` operation).
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.operation.name"),
        Some("generate_content"),
    );

    // Sampling — generationConfig should flatten into the GenAI attrs.
    assert_eq!(
        int_attr(&client.attributes, "gen_ai.request.max_tokens"),
        Some(64),
    );

    // System instructions — from top-level systemInstruction.
    let system = string_attr(&client.attributes, "gen_ai.system_instructions")
        .unwrap_or_else(|| panic!("no gen_ai.system_instructions: {client:#?}"));
    assert!(
        system.contains("Be concise."),
        "system instructions missing: {system}",
    );

    // Response: canned mock returned promptTokenCount=9, candidatesTokenCount=6,
    // modelVersion="gemini-mock-001", responseId="resp_mock-001", finishReason="STOP".
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.response.id"),
        Some("resp_mock-001"),
    );
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.response.model"),
        Some("gemini-mock-001"),
    );
    assert_eq!(
        int_attr(&client.attributes, "gen_ai.usage.input_tokens"),
        Some(9),
    );
    assert_eq!(
        int_attr(&client.attributes, "gen_ai.usage.output_tokens"),
        Some(6),
    );
    assert!(
        string_attr(&client.attributes, "gen_ai.response.finish_reasons")
            .map(|s| s.contains("stop"))
            .unwrap_or(false),
        "finish_reasons missing 'stop' (mapped from STOP): {client:#?}",
    );
}

#[tokio::test]
async fn test_otel_google_ai_studio_streaming_aggregates_into_gen_ai_attributes() {
    let collector = OtlpTestCollector::start().await;
    let traces_url = collector.traces_url();
    let mock_port = start_canned_genai_upstream();
    let config = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        otel_provider_name = "gcp.gemini"
        special_routes = [{{ type = "google_v1beta_models_stream_generate_content", route = "/v1beta/models/gemini-mock:streamGenerateContent" }}]
        "#,
    ));
    let gw = start_gateway(Some(config.path()), collector_env(&collector, &traces_url));

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1beta/models/gemini-mock:streamGenerateContent"))
        .json(&serde_json::json!({
            "contents": [{"role": "user", "parts": [{"text": "stream please"}]}],
        }))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
    let _body = resp.bytes().await.expect("read stream");

    tokio::task::spawn_blocking(move || gw.shutdown_gracefully(Duration::from_secs(20)))
        .await
        .expect("shutdown task panicked");

    assert!(collector.wait_for_spans(1, Duration::from_secs(5)).await);
    let captured = collector.captured_spans();
    let client = first_client_span(&captured)
        .unwrap_or_else(|| panic!("no CLIENT-kind span in capture: {captured:#?}"));

    // The streaming aggregator should have concatenated the two text
    // partials into a single output message.
    let output_msgs = string_attr(&client.attributes, "gen_ai.output.messages")
        .unwrap_or_else(|| panic!("no gen_ai.output.messages: {client:#?}"));
    assert!(
        output_msgs.contains("Hi streaming."),
        "Gemini streaming aggregation lost text deltas: {output_msgs}",
    );

    // Usage: canned mock's final event carried promptTokenCount=9,
    // candidatesTokenCount=4. The aggregator's "latest non-empty wins"
    // policy should surface those.
    assert_eq!(
        int_attr(&client.attributes, "gen_ai.usage.input_tokens"),
        Some(9),
    );
    assert_eq!(
        int_attr(&client.attributes, "gen_ai.usage.output_tokens"),
        Some(4),
    );
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.response.id"),
        Some("resp_mock-stream"),
    );
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.response.model"),
        Some("gemini-mock-001"),
    );
    assert!(
        string_attr(&client.attributes, "gen_ai.response.finish_reasons")
            .map(|s| s.contains("stop"))
            .unwrap_or(false),
        "finish_reasons missing 'stop': {client:#?}",
    );
}

// Image redaction (issue #69): when a multimodal request includes a
// base64-encoded image part, the gateway must not emit the raw bytes on
// the exported OTel span. The blob payload is replaced with
// `<redacted: N bytes>` so operators still see that an image was
// present and how large it was, without storing the content.
//
// Anthropic's wire shape for an image part:
//   {"type":"image","source":{"type":"base64","media_type":"image/png","data":"<base64>"}}
// The parser maps that to a `GenAiPart::Blob { modality: image, mime_type,
// content: <base64> }`. The `content` field is what we expect to see
// redacted on `gen_ai.input.messages`.
#[tokio::test]
async fn test_otel_request_image_content_is_redacted_in_span_attributes() {
    let collector = OtlpTestCollector::start().await;
    let traces_url = collector.traces_url();
    let mock_port = start_canned_genai_upstream();
    let config = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        otel_provider_name = "anthropic"
        special_routes = [{{ type = "anthropic_v1_messages", route = "/v1/messages" }}]
        "#,
    ));
    let gw = start_gateway(Some(config.path()), collector_env(&collector, &traces_url));

    // A distinctive base64 string that would never appear in a redaction
    // marker — we'll assert it is *not* substring-present on the span.
    let raw_image_b64 = "AAAABBBBCCCCDDDDEEEEFFFFGGGGHHHH";
    let expected_marker = format!("<redacted: {} bytes>", raw_image_b64.len());

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1/messages"))
        .json(&serde_json::json!({
            "model": "claude-3-5-sonnet",
            "max_tokens": 64,
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "what's in this image?"},
                    {"type": "image", "source": {
                        "type": "base64",
                        "media_type": "image/png",
                        "data": raw_image_b64,
                    }}
                ]
            }],
        }))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);

    tokio::task::spawn_blocking(move || gw.shutdown_gracefully(Duration::from_secs(20)))
        .await
        .expect("shutdown task panicked");

    assert!(collector.wait_for_spans(1, Duration::from_secs(5)).await);
    let captured = collector.captured_spans();
    let client = first_client_span(&captured)
        .unwrap_or_else(|| panic!("no CLIENT-kind span in capture: {captured:#?}"));

    let input_messages = string_attr(&client.attributes, "gen_ai.input.messages")
        .unwrap_or_else(|| panic!("no gen_ai.input.messages: {client:#?}"));

    // The base64 bytes must not appear anywhere on the span attribute.
    assert!(
        !input_messages.contains(raw_image_b64),
        "raw image base64 leaked into gen_ai.input.messages: {input_messages}",
    );
    // The redaction marker must appear in place of the content.
    assert!(
        input_messages.contains(&expected_marker),
        "expected redaction marker '{expected_marker}' in gen_ai.input.messages: {input_messages}",
    );
    // Structural signal preserved — observers should still see "image"
    // somewhere on the messages payload (modality is kept).
    assert!(
        input_messages.contains("\"image\""),
        "image modality marker missing — redactor stripped too much: {input_messages}",
    );
    // The accompanying text part must pass through untouched.
    assert!(
        input_messages.contains("what's in this image?"),
        "text part lost during redaction: {input_messages}",
    );
}

// Vertex shares the Gemini wire format. These tests pin that the gateway
// dispatches Vertex-shaped requests through the same parser pipeline as
// Google AI Studio, and the resulting span carries `gen_ai.operation.name
// = "generate_content"` (per the OTel GenAI spec, same as AI Studio).

#[tokio::test]
async fn test_otel_gcp_vertex_inference_emits_gen_ai_attributes() {
    let collector = OtlpTestCollector::start().await;
    let traces_url = collector.traces_url();
    let mock_port = start_canned_genai_upstream();
    let config = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        otel_provider_name = "gcp.vertex_ai"
        special_routes = [{{ type = "gcp_vertex_v1_models_generate_content", route = "/v1/projects/my-proj/locations/us-central1/publishers/google/models/gemini-mock:generateContent" }}]
        "#,
    ));
    let gw = start_gateway(Some(config.path()), collector_env(&collector, &traces_url));

    let resp = crate::helpers::http_client()
        .post(gw.url(
            "/mock/v1/projects/my-proj/locations/us-central1/publishers/google/models/gemini-mock:generateContent",
        ))
        .json(&serde_json::json!({
            "contents": [{"role": "user", "parts": [{"text": "ping"}]}],
            "generationConfig": {"temperature": 0.5, "maxOutputTokens": 64},
        }))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);

    tokio::task::spawn_blocking(move || gw.shutdown_gracefully(Duration::from_secs(20)))
        .await
        .expect("shutdown task panicked");

    assert!(collector.wait_for_spans(1, Duration::from_secs(5)).await);
    let captured = collector.captured_spans();
    let client = first_client_span(&captured)
        .unwrap_or_else(|| panic!("no CLIENT-kind span in capture: {captured:#?}"));

    assert_eq!(
        string_attr(&client.attributes, "gen_ai.provider.name"),
        Some("gcp.vertex_ai"),
    );
    // Same operation name as AI Studio — both endpoints map to the OTel
    // GenAI spec's `generate_content` operation.
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.operation.name"),
        Some("generate_content"),
    );
    assert_eq!(
        int_attr(&client.attributes, "gen_ai.request.max_tokens"),
        Some(64),
    );
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.response.id"),
        Some("resp_mock-001"),
    );
    assert_eq!(
        int_attr(&client.attributes, "gen_ai.usage.input_tokens"),
        Some(9),
    );
    assert_eq!(
        int_attr(&client.attributes, "gen_ai.usage.output_tokens"),
        Some(6),
    );
}

#[tokio::test]
async fn test_otel_gcp_vertex_streaming_aggregates_into_gen_ai_attributes() {
    let collector = OtlpTestCollector::start().await;
    let traces_url = collector.traces_url();
    let mock_port = start_canned_genai_upstream();
    let config = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        otel_provider_name = "gcp.vertex_ai"
        special_routes = [{{ type = "gcp_vertex_v1_models_stream_generate_content", route = "/v1/projects/my-proj/locations/us-central1/publishers/google/models/gemini-mock:streamGenerateContent" }}]
        "#,
    ));
    let gw = start_gateway(Some(config.path()), collector_env(&collector, &traces_url));

    let resp = crate::helpers::http_client()
        .post(gw.url(
            "/mock/v1/projects/my-proj/locations/us-central1/publishers/google/models/gemini-mock:streamGenerateContent",
        ))
        .json(&serde_json::json!({
            "contents": [{"role": "user", "parts": [{"text": "stream please"}]}],
        }))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
    let _body = resp.bytes().await.expect("read stream");

    tokio::task::spawn_blocking(move || gw.shutdown_gracefully(Duration::from_secs(20)))
        .await
        .expect("shutdown task panicked");

    assert!(collector.wait_for_spans(1, Duration::from_secs(5)).await);
    let captured = collector.captured_spans();
    let client = first_client_span(&captured)
        .unwrap_or_else(|| panic!("no CLIENT-kind span in capture: {captured:#?}"));

    let output_msgs = string_attr(&client.attributes, "gen_ai.output.messages")
        .unwrap_or_else(|| panic!("no gen_ai.output.messages: {client:#?}"));
    assert!(
        output_msgs.contains("Hi streaming."),
        "Vertex streaming aggregation lost text deltas: {output_msgs}",
    );
    assert_eq!(
        int_attr(&client.attributes, "gen_ai.usage.input_tokens"),
        Some(9),
    );
    assert_eq!(
        int_attr(&client.attributes, "gen_ai.usage.output_tokens"),
        Some(4),
    );
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.provider.name"),
        Some("gcp.vertex_ai"),
    );
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.operation.name"),
        Some("generate_content"),
    );
}

// JSON-array streaming variant: Vertex (and AI Studio) return a JSON
// array body for `streamGenerateContent` when `?alt=sse` is omitted.
// This test pins that the gateway aggregates the same gen_ai attributes
// out of that wire format as it does out of the SSE variant above.
#[tokio::test]
async fn test_otel_gcp_vertex_streaming_json_array_aggregates_into_gen_ai_attributes() {
    let collector = OtlpTestCollector::start().await;
    let traces_url = collector.traces_url();
    let mock_port = start_canned_genai_upstream();
    let config = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        otel_provider_name = "gcp.vertex_ai"
        special_routes = [{{ type = "gcp_vertex_v1_models_stream_generate_content", route = "/v1/projects/my-proj/locations/us-central1/publishers/google/models/gemini-mock-jsonarray:streamGenerateContent" }}]
        "#,
    ));
    let gw = start_gateway(Some(config.path()), collector_env(&collector, &traces_url));

    let resp = crate::helpers::http_client()
        .post(gw.url(
            "/mock/v1/projects/my-proj/locations/us-central1/publishers/google/models/gemini-mock-jsonarray:streamGenerateContent",
        ))
        .json(&serde_json::json!({
            "contents": [{"role": "user", "parts": [{"text": "stream please"}]}],
        }))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
    let _body = resp.bytes().await.expect("read body");

    tokio::task::spawn_blocking(move || gw.shutdown_gracefully(Duration::from_secs(20)))
        .await
        .expect("shutdown task panicked");

    assert!(collector.wait_for_spans(1, Duration::from_secs(5)).await);
    let captured = collector.captured_spans();
    let client = first_client_span(&captured)
        .unwrap_or_else(|| panic!("no CLIENT-kind span in capture: {captured:#?}"));

    let output_msgs = string_attr(&client.attributes, "gen_ai.output.messages")
        .unwrap_or_else(|| panic!("no gen_ai.output.messages: {client:#?}"));
    assert!(
        output_msgs.contains("Hi streaming."),
        "Vertex JSON-array streaming aggregation lost text deltas: {output_msgs}",
    );
    assert_eq!(
        int_attr(&client.attributes, "gen_ai.usage.input_tokens"),
        Some(9),
    );
    assert_eq!(
        int_attr(&client.attributes, "gen_ai.usage.output_tokens"),
        Some(4),
    );
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.provider.name"),
        Some("gcp.vertex_ai"),
    );
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.operation.name"),
        Some("generate_content"),
    );
}

// Bedrock Converse — non-streaming request + response pipeline. Pins
// that the gateway parses the AWS Converse request shape into
// `gen_ai.*` request attributes, dispatches the JSON response through
// the Converse response parser, and lands `gen_ai.usage.*` /
// `gen_ai.response.finish_reasons` on the inner CLIENT span.
//
// `gen_ai.operation.name` is "chat" (per the OTel GenAI spec — the
// AwsBedrockConverse route maps to `chat`, same as OpenAI/Anthropic).
#[tokio::test]
async fn test_otel_aws_bedrock_converse_inference_emits_gen_ai_attributes() {
    let collector = OtlpTestCollector::start().await;
    let traces_url = collector.traces_url();
    let mock_port = start_canned_genai_upstream();
    let config = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        otel_provider_name = "aws.bedrock"
        special_routes = [{{ type = "aws_bedrock_converse", route = "/model/bedrock-mock/converse" }}]
        "#,
    ));
    let gw = start_gateway(Some(config.path()), collector_env(&collector, &traces_url));

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/model/bedrock-mock/converse"))
        .json(&serde_json::json!({
            "messages": [{"role": "user", "content": [{"text": "ping"}]}],
            "system": [{"text": "You are concise."}],
            "inferenceConfig": {"maxTokens": 128, "temperature": 0.5},
        }))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);

    tokio::task::spawn_blocking(move || gw.shutdown_gracefully(Duration::from_secs(20)))
        .await
        .expect("shutdown task panicked");

    assert!(collector.wait_for_spans(1, Duration::from_secs(5)).await);
    let captured = collector.captured_spans();
    let client = first_client_span(&captured)
        .unwrap_or_else(|| panic!("no CLIENT-kind span in capture: {captured:#?}"));

    // Provider + operation tagging. `otel_provider_name = "aws.bedrock"`
    // is the OTel spec-blessed value — operators using the built-in
    // `[providers.aws_bedrock]` TOML key get the same result via
    // `provider_name_for`'s built-in mapping, no override needed.
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.provider.name"),
        Some("aws.bedrock"),
    );
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.operation.name"),
        Some("chat"),
    );

    // Request side: sampling propagated from inferenceConfig, system
    // instructions lifted from the system[].text array.
    assert_eq!(
        int_attr(&client.attributes, "gen_ai.request.max_tokens"),
        Some(128),
    );
    let system = string_attr(&client.attributes, "gen_ai.system_instructions")
        .unwrap_or_else(|| panic!("no gen_ai.system_instructions: {client:#?}"));
    assert!(
        system.contains("You are concise."),
        "system instructions missing: {system}",
    );

    // Response side: canned mock returned inputTokens=11, outputTokens=7,
    // stopReason="end_turn".
    assert_eq!(
        int_attr(&client.attributes, "gen_ai.usage.input_tokens"),
        Some(11),
    );
    assert_eq!(
        int_attr(&client.attributes, "gen_ai.usage.output_tokens"),
        Some(7),
    );
    assert!(
        string_attr(&client.attributes, "gen_ai.response.finish_reasons")
            .map(|s| s.contains("stop"))
            .unwrap_or(false),
        "finish_reasons missing 'stop' (mapped from end_turn): {client:#?}",
    );
}
