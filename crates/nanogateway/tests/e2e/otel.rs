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
    start_slow_mock_upstream, start_slow_streaming_chat_completions_upstream,
    start_status_mock_upstream, write_config, write_mock_provider_config,
};
use nanogateway_otel::test_collector::OtlpTestCollector;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::any_value::Value as AnyValueInner;
use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue};
use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, Span};
use prost::Message;
use std::time::Duration;
use tokio_stream::StreamExt;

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
///
/// Returns the LAST matching entry rather than the first. The OTel SDK
/// (`opentelemetry_sdk::trace::span::Span::set_attribute`) just `push`-es
/// into a `Vec<KeyValue>` without deduping, so repeated `span.record()`
/// calls accumulate duplicate keys in the export. Per the OTel spec
/// attributes are unique with latest-write-wins semantics, which is what
/// `attributes_to_json` in `otel_exact_match.rs` enforces via
/// `serde_json::Map::from_iter`. Mirroring that here keeps these
/// cherry-picked assertions consistent with the exact-match assertions.
pub(crate) fn string_attr<'a>(kvs: &'a [KeyValue], key: &str) -> Option<&'a str> {
    kvs.iter()
        .rev()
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
/// values as `IntValue`. See [`string_attr`] for the rationale behind
/// the `.rev()`.
pub(crate) fn int_attr(kvs: &[KeyValue], key: &str) -> Option<i64> {
    kvs.iter()
        .rev()
        .find(|kv| kv.key == key)
        .and_then(|kv| kv.value.as_ref())
        .and_then(|AnyValue { value }| value.as_ref())
        .and_then(|v| match v {
            AnyValueInner::IntValue(i) => Some(*i),
            _ => None,
        })
}

/// Same as [`string_attr`] but for bool attributes
/// (`nanogateway.otel.body_dropped`, etc.).
fn bool_attr(kvs: &[KeyValue], key: &str) -> Option<bool> {
    kvs.iter()
        .find(|kv| kv.key == key)
        .and_then(|kv| kv.value.as_ref())
        .and_then(|AnyValue { value }| value.as_ref())
        .and_then(|v| match v {
            AnyValueInner::BoolValue(b) => Some(*b),
            _ => None,
        })
}

/// Span-kind enum from the OTLP proto: 0 unspecified, 1 internal,
/// 2 server, 3 client, 4 producer, 5 consumer. We assert on `Client (3)`
/// for the inner inference span and `Server (2)` for the trace-context
/// middleware's outer span.
pub(crate) const SPAN_KIND_CLIENT: i32 = 3;

fn all_spans(captured: &[ResourceSpans]) -> impl Iterator<Item = (&ResourceSpans, &Span)> {
    captured
        .iter()
        .flat_map(|rs| rs.scope_spans.iter().map(move |ss| (rs, ss)))
        .flat_map(|(rs, ss)| ss.spans.iter().map(move |s| (rs, s)))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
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
            (
                "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
                &collector.traces_url(),
            ),
            ("OTEL_EXPORTER_OTLP_PROTOCOL", "http/protobuf"),
            ("OTEL_SERVICE_NAME", "nanogateway-otel-e2e"),
        ],
    );

    // 4. Drive a request through. /mock/health hits the catch-all on the
    //    mock upstream, returning 200. The gateway opens a SERVER span,
    //    proxies, closes it.
    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/health"))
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
    //    we emit. `http.route` is overwritten by `overhead_tracking_middleware`
    //    to `/v1/proxy/{provider}` (synthesize_route), so the value carries
    //    the provider segment instead of axum's catch-all template. The
    //    underlying URL still lives on `url.path`.
    let mut found_http_span = false;
    for (_rs, span) in all_spans(&captured) {
        let route = string_attr(&span.attributes, "http.route");
        let method = string_attr(&span.attributes, "http.request.method");
        if route == Some("/v1/proxy/mock") && method == Some("GET") {
            found_http_span = true;
            break;
        }
    }
    assert!(
        found_http_span,
        "no SERVER span with http.route=/v1/proxy/mock and http.request.method=GET: {captured:#?}",
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn test_otel_span_still_exported_when_sigint_arrives_during_in_flight_request() {
    // Regression test for the Ctrl-C path: when an operator interrupts the
    // gateway while a request is mid-flight against a slow upstream, the
    // graceful-shutdown drain in `main.rs` should still allow that request
    // to finish, the span machinery should still record the SERVER span,
    // and the OTel batch exporter should still flush before the process
    // exits. The `shutdown_signal()` future treats SIGINT and SIGTERM the
    // same, but covering SIGINT explicitly pins the Ctrl-C branch of the
    // `tokio::select!`.
    let collector = OtlpTestCollector::start().await;

    // 2s upstream sleep is long enough that the 300ms SIGINT delay below
    // lands well inside the in-flight window, but short enough that the
    // whole test still wraps up in a few seconds.
    let mock_port = start_slow_mock_upstream(2_000);
    let config = write_mock_provider_config(mock_port);

    let gw = start_gateway(
        Some(config.path()),
        vec![
            (
                "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
                &collector.traces_url(),
            ),
            ("OTEL_EXPORTER_OTLP_PROTOCOL", "http/protobuf"),
            ("OTEL_SERVICE_NAME", "nanogateway-otel-e2e"),
        ],
    );

    // Drive the request on a background task so we can fire SIGINT while
    // the gateway is still parked on the slow upstream. The mock's `/slow`
    // route sleeps `delay_ms` before responding, then returns `{"ok":true}`.
    let req_url = gw.url("/v1/proxy/mock/slow");
    let req_task = tokio::spawn(async move {
        crate::helpers::http_client()
            .get(req_url)
            .send()
            .await
            .expect("send request")
    });

    // Give the gateway long enough to accept the connection and dispatch
    // the upstream call. The slow upstream's 2s sleep guarantees the
    // request is still in-flight when SIGINT lands.
    tokio::time::sleep(Duration::from_millis(300)).await;

    // SIGINT — same signal handler path as SIGTERM, but explicitly drives
    // the Ctrl-C branch of `shutdown_signal()`. `shutdown_via_sigint`
    // polls the child synchronously, so it runs on a blocking thread to
    // keep the in-process collector's axum task scheduled.
    let shutdown_task =
        tokio::task::spawn_blocking(move || gw.shutdown_via_sigint(Duration::from_secs(20)));

    // The in-flight request must complete during axum's graceful drain —
    // that's the precondition for the span being recorded at all.
    let resp = req_task.await.expect("request task panicked");
    assert_eq!(resp.status(), 200);

    shutdown_task.await.expect("shutdown task panicked");

    assert!(
        collector.wait_for_spans(1, Duration::from_secs(5)).await,
        "no spans received from gateway after SIGINT during in-flight request",
    );

    // Pin the assertion to the specific SERVER span this request would
    // emit. A bare "at least one span" check would also pass on a span
    // the gateway happens to emit during startup; matching on `url.path`
    // proves the in-flight request's span survived shutdown.
    let captured = collector.captured_spans();
    let saw_slow_route = all_spans(&captured).any(|(_rs, span)| {
        string_attr(&span.attributes, "url.path") == Some("/v1/proxy/mock/slow")
    });
    assert!(
        saw_slow_route,
        "expected SERVER span with url.path=/v1/proxy/mock/slow to be exported after SIGINT: {captured:#?}",
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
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
            (
                "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
                &collector.traces_url(),
            ),
            ("OTEL_EXPORTER_OTLP_PROTOCOL", "http/protobuf"),
            ("OTEL_SERVICE_NAME", "nanogateway-otel-e2e"),
        ],
    );

    // W3C traceparent format: `00-<32 hex trace>-<16 hex span>-01`.
    let inbound_traceparent = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/headers"))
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
// Per-request OTLP customization headers
// =============================================================================
//
// The `nanogateway-otlp-traces-extra-{header,resource,attribute}-*` request
// headers are implemented by the upstream `tensorzero-otel` crate, which the
// gateway wires in via `apply_top_level_otel_http_trace_layer`. The base
// prefix is rebranded from upstream's `tensorzero` default to `nanogateway`
// via `ObservabilitySettings::otlp_header_prefix`. They let a caller customize
// how *that one request's* trace is exported:
//
//   - `...-extra-header-<name>: <value>`     → `<name>: <value>` on the OTLP
//     export request (e.g. an Arize/tenant API key). Observable only on the
//     export POST itself, so these tests read `captured_request_headers()`.
//   - `...-extra-resource-<key>: <value>`    → a string resource attribute on
//     the exported `Resource` (`ResourceSpans.resource`).
//   - `...-extra-attribute-<key>: <json>`    → a span attribute on every
//     exported span; the value is parsed as JSON (string / bool supported).
//
// Header names are case-insensitive and lowercased on the wire, so the suffix
// (and thus the resulting key / exported header name) arrives lowercase.

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_otel_extra_header_rides_along_on_export_request() {
    let collector = OtlpTestCollector::start().await;
    let traces_url = collector.traces_url();
    let mock_port = start_mock_upstream();
    let config = write_mock_provider_config(mock_port);
    let gw = start_gateway(Some(config.path()), collector_env(&collector, &traces_url));

    // The suffix after the prefix becomes the exported header name.
    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/health"))
        .header(
            "nanogateway-otlp-traces-extra-header-x-tensorzero-e2e",
            "e2e-header-value",
        )
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);

    tokio::task::spawn_blocking(move || gw.shutdown_gracefully(Duration::from_secs(20)))
        .await
        .expect("shutdown task panicked");

    assert!(
        collector.wait_for_spans(1, Duration::from_secs(5)).await,
        "no spans received from gateway",
    );

    // The export POST carrying our spans must also carry the custom header.
    // Assert on "any" export request to stay robust against extra flushes.
    let headers = collector.captured_request_headers();
    let saw_header = headers.iter().any(|h| {
        h.get("x-tensorzero-e2e").and_then(|v| v.to_str().ok()) == Some("e2e-header-value")
    });
    assert!(
        saw_header,
        "no export request carried x-tensorzero-e2e=e2e-header-value; saw: {headers:#?}",
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_otel_extra_resource_added_to_resource_attributes() {
    let collector = OtlpTestCollector::start().await;
    let traces_url = collector.traces_url();
    let mock_port = start_mock_upstream();
    let config = write_mock_provider_config(mock_port);
    let gw = start_gateway(Some(config.path()), collector_env(&collector, &traces_url));

    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/health"))
        .header(
            "nanogateway-otlp-traces-extra-resource-my-custom-resource",
            "resource-e2e-value",
        )
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);

    tokio::task::spawn_blocking(move || gw.shutdown_gracefully(Duration::from_secs(20)))
        .await
        .expect("shutdown task panicked");

    assert!(collector.wait_for_spans(1, Duration::from_secs(5)).await);

    // The extra resource attribute lands on the exported `Resource`, not on a
    // span.
    let captured = collector.captured_spans();
    let found = captured.iter().any(|rs| {
        rs.resource
            .as_ref()
            .map(|r| string_attr(&r.attributes, "my-custom-resource") == Some("resource-e2e-value"))
            .unwrap_or(false)
    });
    assert!(
        found,
        "no resource carries my-custom-resource=resource-e2e-value: {captured:#?}",
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_otel_extra_attribute_added_to_span_attributes() {
    let collector = OtlpTestCollector::start().await;
    let traces_url = collector.traces_url();
    let mock_port = start_mock_upstream();
    let config = write_mock_provider_config(mock_port);
    let gw = start_gateway(Some(config.path()), collector_env(&collector, &traces_url));

    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/health"))
        // JSON string -> string attribute (note the embedded quotes).
        .header(
            "nanogateway-otlp-traces-extra-attribute-my-custom-attribute",
            "\"attr-e2e-value\"",
        )
        // JSON bool -> bool attribute.
        .header(
            "nanogateway-otlp-traces-extra-attribute-my-custom-flag",
            "true",
        )
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);

    tokio::task::spawn_blocking(move || gw.shutdown_gracefully(Duration::from_secs(20)))
        .await
        .expect("shutdown task panicked");

    assert!(collector.wait_for_spans(1, Duration::from_secs(5)).await);

    // The exporter wrapper appends the extra attributes to *every* exported
    // span, so any captured span carries them.
    let captured = collector.captured_spans();
    let string_ok = all_spans(&captured).any(|(_rs, span)| {
        string_attr(&span.attributes, "my-custom-attribute") == Some("attr-e2e-value")
    });
    assert!(
        string_ok,
        "no span carries my-custom-attribute=attr-e2e-value: {captured:#?}",
    );
    let bool_ok = all_spans(&captured)
        .any(|(_rs, span)| bool_attr(&span.attributes, "my-custom-flag") == Some(true));
    assert!(
        bool_ok,
        "no span carries my-custom-flag=true: {captured:#?}",
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_otel_extra_attribute_rejects_non_json_value() {
    // The attribute header value must be valid JSON. A bare, unquoted string
    // isn't, so the tensorzero-otel middleware rejects the request with 400
    // *before* creating a span — exercising the validation path of the
    // `nanogateway-otlp-traces-extra-attribute-*` header.
    let collector = OtlpTestCollector::start().await;
    let traces_url = collector.traces_url();
    let mock_port = start_mock_upstream();
    let config = write_mock_provider_config(mock_port);
    let gw = start_gateway(Some(config.path()), collector_env(&collector, &traces_url));

    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/health"))
        .header(
            "nanogateway-otlp-traces-extra-attribute-my-custom-attribute",
            "not-json",
        )
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 400);

    // Request was rejected at the middleware, so no span should have been
    // exported. Drop the gateway (killed on `Drop`) without a graceful flush.
    drop(gw);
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
pub(crate) fn collector_env<'a>(
    collector: &'a OtlpTestCollector,
    traces_url: &'a str,
) -> Vec<(&'a str, &'a str)> {
    let _ = collector;
    vec![
        ("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", traces_url),
        ("OTEL_EXPORTER_OTLP_PROTOCOL", "http/protobuf"),
        ("OTEL_SERVICE_NAME", "nanogateway-otel-e2e"),
    ]
}

/// Find the first CLIENT-kind span in the captured payloads. The proxy
/// emits exactly one inference span per request; in tests we only ever
/// drive a single inference, so picking the first match is safe.
pub(crate) fn first_client_span(captured: &[ResourceSpans]) -> Option<&Span> {
    captured
        .iter()
        .flat_map(|rs| rs.scope_spans.iter())
        .flat_map(|ss| ss.spans.iter())
        .find(|s| s.kind == SPAN_KIND_CLIENT)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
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
        .post(gw.url("/v1/proxy/mock/v1/chat/completions"))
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
async fn test_otel_response_body_truncated_when_over_custom_cap() {
    // A user-configured `response_body_cap_bytes` below the size of the
    // upstream response should:
    //   - leave forwarding to the client untouched (the body the client
    //     receives is verbatim, no truncation),
    //   - stop `tee_stream` from accumulating past the cap,
    //   - skip the response-parse pass on the OTel side,
    //   - and land `nanogateway.otel.body_dropped = true` on the inner
    //     CLIENT span so trace consumers can distinguish "parser didn't
    //     run because body too large" from "parser ran and yielded no
    //     content".
    //
    // The canned chat-completions response is ~300 bytes once serialized,
    // so a 64-byte cap is guaranteed to trip the marker.
    let collector = OtlpTestCollector::start().await;
    let traces_url = collector.traces_url();
    let mock_port = start_canned_genai_upstream();
    let config = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        otel_provider_name = "openai"
        special_routes = [{{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }}]

        [observability.otlp.traces]
        response_body_cap_bytes = 64
        "#,
    ));
    let gw = start_gateway(Some(config.path()), collector_env(&collector, &traces_url));

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/proxy/mock/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "gpt-4o-cap-test",
            "messages": [{"role": "user", "content": "Hi."}],
            "max_tokens": 8,
        }))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
    // The forward side is unaffected by the cap; the client must still
    // see the full upstream JSON. Assert this so a future regression
    // that truncates the forward stream surfaces here rather than as a
    // silent client-side parse failure downstream.
    let body = resp.bytes().await.expect("read body");
    assert!(
        body.len() > 64,
        "client-visible body ({} bytes) must exceed the cap (64) for the \
         truncation assertion below to be meaningful",
        body.len(),
    );

    tokio::task::spawn_blocking(move || gw.shutdown_gracefully(Duration::from_secs(20)))
        .await
        .expect("shutdown task panicked");

    assert!(collector.wait_for_spans(1, Duration::from_secs(5)).await);
    let captured = collector.captured_spans();
    let client = first_client_span(&captured)
        .unwrap_or_else(|| panic!("no CLIENT-kind span in capture: {captured:#?}"));

    // --- The assertion target: response capture stopped past the cap. ---
    assert_eq!(
        bool_attr(&client.attributes, "nanogateway.otel.body_dropped"),
        Some(true),
        "expected `nanogateway.otel.body_dropped = true` on truncated \
         response span; got: {client:#?}",
    );

    // --- The request-side parse still runs (request body is tiny), so
    // request attributes land normally. Without this, the test couldn't
    // distinguish "telemetry disabled" from "response-body drop fired".
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.request.model"),
        Some("gpt-4o-cap-test"),
        "request-side attrs should still land even when response is dropped",
    );

    // --- With the response parse skipped, none of the response-derived
    // fields should land. Spot-check the keys the happy-path test above
    // asserts ON, so a regression that runs the parser anyway (or
    // partially) surfaces here.
    for absent in [
        "gen_ai.output.messages",
        "gen_ai.response.id",
        "gen_ai.response.model",
        "gen_ai.response.finish_reasons",
    ] {
        assert!(
            string_attr(&client.attributes, absent).is_none(),
            "attribute `{absent}` should be absent when body_dropped; \
             span: {client:#?}",
        );
    }
    assert!(
        int_attr(&client.attributes, "gen_ai.usage.input_tokens").is_none(),
        "usage attrs should be absent when body_dropped; span: {client:#?}",
    );
}

#[tokio::test]
async fn test_otel_request_body_truncated_when_over_custom_cap() {
    // The request-side dual of the response-body-cap test above. With a
    // `request_body_cap_bytes` below the inbound body size, the gateway
    // must:
    //   - forward the body to the upstream verbatim (the cap only governs
    //     the OTel parse pass, not request size — `DefaultBodyLimit` is
    //     what bounds inbound bytes),
    //   - skip the request-side parse entirely (no `gen_ai.request.*`,
    //     no `gen_ai.input.messages`),
    //   - record `nanogateway.otel.request_body_dropped = true` on the
    //     CLIENT span,
    //   - and still run the response-side parse normally so trace
    //     consumers can distinguish "request too big for telemetry" from
    //     "the whole call failed".
    //
    // The chat-completions request below serializes to ~95 bytes, so a
    // 64-byte cap is guaranteed to trip the marker.
    let collector = OtlpTestCollector::start().await;
    let traces_url = collector.traces_url();
    let mock_port = start_canned_genai_upstream();
    let config = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        otel_provider_name = "openai"
        special_routes = [{{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }}]

        [observability.otlp.traces]
        request_body_cap_bytes = 64
        "#,
    ));
    let gw = start_gateway(Some(config.path()), collector_env(&collector, &traces_url));

    let req_body = serde_json::json!({
        "model": "gpt-4o-req-cap",
        "messages": [{"role": "user", "content": "Hello there."}],
        "max_tokens": 8,
    });
    // Pre-flight: confirm the wire size really does exceed the cap. If a
    // future serde tweak makes the body smaller, the assertion below
    // would silently turn into a no-op — fail loudly here instead.
    let serialized = serde_json::to_vec(&req_body).expect("serialize");
    assert!(
        serialized.len() > 64,
        "request body ({} bytes) must exceed the cap (64)",
        serialized.len(),
    );
    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/proxy/mock/v1/chat/completions"))
        .json(&req_body)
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

    // --- The assertion target: request parse skipped past the cap. ---
    assert_eq!(
        bool_attr(&client.attributes, "nanogateway.otel.request_body_dropped"),
        Some(true),
        "expected `nanogateway.otel.request_body_dropped = true` on \
         oversized-request span; got: {client:#?}",
    );

    // --- With the request parse skipped, none of the request-derived
    // fields should land. (Note: `gen_ai.request.model` would also land
    // via URL extraction on routes that embed the model in the path, but
    // OpenAI chat completions doesn't — so it's absent here.)
    for absent in ["gen_ai.request.model", "gen_ai.input.messages"] {
        assert!(
            string_attr(&client.attributes, absent).is_none(),
            "attribute `{absent}` should be absent when \
             `request_body_dropped`; span: {client:#?}",
        );
    }
    assert!(
        int_attr(&client.attributes, "gen_ai.request.max_tokens").is_none(),
        "request sampling-param attrs should be absent when \
         `request_body_dropped`; span: {client:#?}",
    );

    // --- The body still reached the upstream verbatim. The canned mock
    // echoes back `{requested_model}-2024` as the response model, so a
    // present `gen_ai.response.model` with that suffix proves forwarding
    // wasn't truncated. The response-side parse path also still runs.
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.response.model"),
        Some("gpt-4o-req-cap-2024"),
        "upstream must have seen the full request body and replied with \
         the model echo; span: {client:#?}",
    );
    assert_eq!(
        int_attr(&client.attributes, "gen_ai.usage.input_tokens"),
        Some(11),
        "response-side usage attrs should still land; span: {client:#?}",
    );
    let output_msgs = string_attr(&client.attributes, "gen_ai.output.messages")
        .unwrap_or_else(|| panic!("no gen_ai.output.messages: {client:#?}"));
    assert!(
        output_msgs.contains("Hi from the canned mock."),
        "response-side content should still land: {output_msgs}",
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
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
        .post(gw.url("/v1/proxy/mock/v1/chat/completions/stream"))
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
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
        .post(gw.url("/v1/proxy/mock/v1/messages"))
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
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
        .post(gw.url("/v1/proxy/mock/v1/messages"))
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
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
        .post(gw.url("/v1/proxy/mock/v1/chat/completions"))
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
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
        .post(gw.url("/v1/proxy/mock/v1/messages"))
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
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
        special_routes = [{{ type = "google_v1beta_models_generate_content", route = "regex::/v1beta/models/(?<model>[^/:]+):generateContent" }}]
        "#,
    ));
    let gw = start_gateway(Some(config.path()), collector_env(&collector, &traces_url));

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/proxy/mock/v1beta/models/gemini-mock:generateContent"))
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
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
        special_routes = [{{ type = "google_v1beta_models_stream_generate_content", route = "regex::/v1beta/models/(?<model>[^/:]+):streamGenerateContent" }}]
        "#,
    ));
    let gw = start_gateway(Some(config.path()), collector_env(&collector, &traces_url));

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/proxy/mock/v1beta/models/gemini-mock:streamGenerateContent"))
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
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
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
        .post(gw.url("/v1/proxy/mock/v1/messages"))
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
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
        special_routes = [{{ type = "gcp_vertex_v1_models_generate_content", route = "regex::/v1/projects/my-proj/locations/us-central1/publishers/google/models/(?<model>[^/:]+):generateContent" }}]
        "#,
    ));
    let gw = start_gateway(Some(config.path()), collector_env(&collector, &traces_url));

    let resp = crate::helpers::http_client()
        .post(gw.url(
            "/v1/proxy/mock/v1/projects/my-proj/locations/us-central1/publishers/google/models/gemini-mock:generateContent",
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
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
        special_routes = [{{ type = "gcp_vertex_v1_models_stream_generate_content", route = "regex::/v1/projects/my-proj/locations/us-central1/publishers/google/models/(?<model>[^/:]+):streamGenerateContent" }}]
        "#,
    ));
    let gw = start_gateway(Some(config.path()), collector_env(&collector, &traces_url));

    let resp = crate::helpers::http_client()
        .post(gw.url(
            "/v1/proxy/mock/v1/projects/my-proj/locations/us-central1/publishers/google/models/gemini-mock:streamGenerateContent",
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
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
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
        special_routes = [{{ type = "gcp_vertex_v1_models_stream_generate_content", route = "regex::/v1/projects/my-proj/locations/us-central1/publishers/google/models/(?<model>[^/:]+):streamGenerateContent" }}]
        "#,
    ));
    let gw = start_gateway(Some(config.path()), collector_env(&collector, &traces_url));

    let resp = crate::helpers::http_client()
        .post(gw.url(
            "/v1/proxy/mock/v1/projects/my-proj/locations/us-central1/publishers/google/models/gemini-mock-jsonarray:streamGenerateContent",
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
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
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
        special_routes = [{{ type = "aws_bedrock_converse", route = "regex::/model/(?<model>[^/]+)/converse$" }}]
        "#,
    ));
    let gw = start_gateway(Some(config.path()), collector_env(&collector, &traces_url));

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/proxy/mock/model/bedrock-mock/converse"))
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

// Azure OpenAI Chat Completions reuses the OpenAI parser pipeline byte-
// for-byte (same request / response / streaming wire format), so the
// dispatch-level coverage lives in `otel_exact_match.rs` against a real
// Azure deployment rather than as a canned-mock duplicate of the OpenAI
// tests above.

// Bedrock ConverseStream end-to-end coverage lives in
// `otel_exact_match.rs::test_otel_exact_match_aws_bedrock_converse_stream`
// — it drives the existing Python `aws_bedrock_converse_simple` client
// with `NANOGATEWAY_STREAM=1` against live Bedrock and asserts on the
// entire span tree, matching the non-streaming variant's pattern.

// =============================================================================
// Proxy edge cases (early errors, upstream errors, client drops)
// =============================================================================
//
// The tests below pin what OTel records when the proxy handler doesn't take
// the happy path. They cover three buckets:
//
//   1. Early errors that fail before the inner CLIENT span is opened —
//      unknown provider (404), invalid JSON body (400). Only the SERVER span
//      from the top-level HTTP trace layer should land; no CLIENT span.
//   2. Upstream non-2xx response on the proxy path — the gateway forwards
//      the status verbatim, but the inner CLIENT span flips to ERROR with
//      `http.response.status_code` set.
//   3. Client disconnect (mid-stream and pre-response) — the response-body
//      tee fires its Drop signal and `nanogateway.otel.client_disconnected`
//      lands on the CLIENT span.

/// OTLP SpanKind for SERVER spans (the top-level HTTP trace layer's span).
/// Mirrors [`SPAN_KIND_CLIENT`] above so SERVER-targeted assertions read the
/// same way.
const SPAN_KIND_SERVER: i32 = 2;

/// Find the first SERVER-kind span in the captured payloads. Mirrors
/// [`first_client_span`] for the trace-context middleware's outer span.
fn first_server_span(captured: &[ResourceSpans]) -> Option<&Span> {
    captured
        .iter()
        .flat_map(|rs| rs.scope_spans.iter())
        .flat_map(|ss| ss.spans.iter())
        .find(|s| s.kind == SPAN_KIND_SERVER)
}

/// Find any CLIENT-kind span in the captured payloads. Used for "no CLIENT
/// span" assertions on early-error paths (where `proxy_handler` returns
/// before `send_attempt` opens the inner inference span).
fn any_client_span_exists(captured: &[ResourceSpans]) -> bool {
    captured
        .iter()
        .flat_map(|rs| rs.scope_spans.iter())
        .flat_map(|ss| ss.spans.iter())
        .any(|s| s.kind == SPAN_KIND_CLIENT)
}

/// POST `/v1/proxy/<unknown_provider>/...` with a JSON body.
///
/// `proxy_handler` looks up the provider name in `state.config.providers`,
/// hits the `UnknownProvider` branch, and returns 404 *before* `send_attempt`
/// ever runs — so the inner CLIENT span (the inference span) is never
/// opened. Only the top-level HTTP trace layer's SERVER span should land in
/// the OTLP export, carrying `http.response.status_code = 404`.
///
/// Body is harmless JSON: `UnknownProvider` fires before `proxy_handler`
/// gets to body parsing, so the body shape is irrelevant on this path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_otel_proxy_unknown_provider_emits_server_span_404_no_client_span() {
    let collector = OtlpTestCollector::start().await;
    let traces_url = collector.traces_url();
    // A bound mock upstream isn't strictly necessary (the gateway never
    // dispatches for an unknown provider), but `start_gateway` doesn't
    // require any provider configuration either — pass `None` for the
    // config file and the gateway boots with only the built-in providers,
    // none of which are named `fake_provider`.
    let gw = start_gateway(None, collector_env(&collector, &traces_url));

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/proxy/fake_provider/12341124341235"))
        .header("Content-Type", "application/json")
        .body(r#"{"foo": "bar"}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 404);
    let body: serde_json::Value = resp.json().await.expect("envelope body must be JSON");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("unknown provider"),
        "error.message should call out the unknown provider: {body}",
    );

    tokio::task::spawn_blocking(move || gw.shutdown_gracefully(Duration::from_secs(20)))
        .await
        .expect("shutdown task panicked");

    assert!(
        collector.wait_for_spans(1, Duration::from_secs(5)).await,
        "no spans received from gateway after unknown-provider request",
    );
    let captured = collector.captured_spans();

    // SERVER span landed with the 404 status_code recorded as i64.
    let server = first_server_span(&captured).unwrap_or_else(|| {
        panic!("no SERVER-kind span in capture: {captured:#?}");
    });
    assert_eq!(
        int_attr(&server.attributes, "http.response.status_code"),
        Some(404),
        "SERVER span must record the 404 it returned: {server:#?}",
    );
    assert_eq!(
        string_attr(&server.attributes, "url.path"),
        Some("/v1/proxy/fake_provider/12341124341235"),
    );
    assert_eq!(
        string_attr(&server.attributes, "http.request.method"),
        Some("POST"),
    );

    // No CLIENT span — `proxy_handler` returned `UnknownProvider` before
    // `send_attempt` opened the inner inference span.
    assert!(
        !any_client_span_exists(&captured),
        "no CLIENT span should be exported when the provider lookup fails: \
         {captured:#?}",
    );
}

/// POST `/v1/proxy/<known_provider>/...` with a non-JSON garbage body.
///
/// The provider lookup succeeds, but `proxy_handler` tries to parse the
/// body as JSON before dispatching and hits `InvalidJsonBody` → 400.
/// As with the unknown-provider case, this fails before `send_attempt`
/// opens the inner CLIENT span, so only the SERVER span should land.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_otel_proxy_invalid_json_body_emits_server_span_400_no_client_span() {
    let collector = OtlpTestCollector::start().await;
    let traces_url = collector.traces_url();
    let mock_port = start_canned_genai_upstream();
    // Need a configured provider with a special route so `proxy_handler`
    // reaches the body-parse step. Without `special_routes` the request
    // would forward verbatim without invoking JSON parsing.
    let config = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        special_routes = [{{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }}]
        "#,
    ));
    let gw = start_gateway(Some(config.path()), collector_env(&collector, &traces_url));

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/proxy/mock/v1/chat/completions"))
        .header("Content-Type", "application/json")
        // Genuinely not JSON — `serde_json::from_slice` rejects it before
        // the model-allowlist or upstream-dispatch logic runs.
        .body("this is not valid json {{{")
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 400);
    let body: serde_json::Value = resp.json().await.expect("envelope body must be JSON");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("invalid JSON body"),
        "error.message should call out the JSON parse failure: {body}",
    );

    tokio::task::spawn_blocking(move || gw.shutdown_gracefully(Duration::from_secs(20)))
        .await
        .expect("shutdown task panicked");

    assert!(
        collector.wait_for_spans(1, Duration::from_secs(5)).await,
        "no spans received from gateway after invalid-JSON request",
    );
    let captured = collector.captured_spans();

    let server = first_server_span(&captured)
        .unwrap_or_else(|| panic!("no SERVER-kind span in capture: {captured:#?}"));
    assert_eq!(
        int_attr(&server.attributes, "http.response.status_code"),
        Some(400),
        "SERVER span must record the 400 it returned: {server:#?}",
    );
    assert_eq!(
        string_attr(&server.attributes, "url.path"),
        Some("/v1/proxy/mock/v1/chat/completions"),
    );

    // No CLIENT span — the JSON parse fails before `send_attempt` opens
    // the inner inference span.
    assert!(
        !any_client_span_exists(&captured),
        "no CLIENT span should be exported when the request body is not \
         valid JSON: {captured:#?}",
    );
}

/// POST `/v1/proxy/mock/...` against an upstream that always returns
/// 503. The proxy path forwards the upstream status verbatim to the
/// client (no envelope rewrite — that's the gateway path's behavior).
/// The inner CLIENT span must still record `http.response.status_code =
/// 503` and flip to ERROR with `error.type` set, because the §8.1 inner
/// span path does so for any 5xx upstream response.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_otel_proxy_upstream_5xx_records_error_on_client_span() {
    let collector = OtlpTestCollector::start().await;
    let traces_url = collector.traces_url();
    let mock_body = serde_json::json!({"error": "backend exploded"});
    let (mock_port, _) = start_status_mock_upstream(503, vec![], mock_body.clone());
    // `special_routes` + `otel_provider_name` so the matched route opens
    // the inner CLIENT span and tags `gen_ai.provider.name`. Without a
    // matched route the proxy still forwards, but `gen_ai.*` attrs from
    // the parser pipeline never land — pinning them here proves the
    // request-side parse ran before the upstream failure.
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
        .post(gw.url("/v1/proxy/mock/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "gpt-4o-error",
            "messages": [{"role": "user", "content": "ping"}],
        }))
        .send()
        .await
        .expect("request failed");
    // Proxy path: upstream status passes through verbatim. The gateway-
    // surface 503 envelope only fires for network errors, not for non-2xx
    // upstream responses — see `proxy.rs`'s test
    // `test_proxy_network_error_returns_envelope_503`.
    assert_eq!(
        resp.status(),
        503,
        "proxy path must forward the upstream status verbatim",
    );
    let echoed: serde_json::Value = resp.json().await.expect("read body");
    assert_eq!(
        echoed, mock_body,
        "proxy path must forward the upstream body verbatim",
    );

    tokio::task::spawn_blocking(move || gw.shutdown_gracefully(Duration::from_secs(20)))
        .await
        .expect("shutdown task panicked");

    assert!(
        collector.wait_for_spans(1, Duration::from_secs(5)).await,
        "no spans received after upstream 5xx",
    );
    let captured = collector.captured_spans();
    let client = first_client_span(&captured)
        .unwrap_or_else(|| panic!("no CLIENT-kind span in capture: {captured:#?}"));

    // The inner CLIENT span records the upstream status as i64 (matching
    // the SERVER span shape) and is flipped to ERROR for any 5xx.
    assert_eq!(
        int_attr(&client.attributes, "http.response.status_code"),
        Some(503),
        "CLIENT span must record the upstream 503 as i64: {client:#?}",
    );
    // `send_attempt` records `error.type = status.as_str()`; `as_str` on
    // a `StatusCode` is the 3-digit numeric code, not the canonical reason
    // phrase — see http-1.x docs.
    assert_eq!(
        string_attr(&client.attributes, "error.type"),
        Some("503"),
        "CLIENT span must mark `error.type` with the upstream status string: {client:#?}",
    );
    // SDK exports `otel.status_code=ERROR` as the proto Status field rather
    // than a string attribute. Status code 2 == ERROR per OTLP proto.
    assert_eq!(
        client.status.as_ref().map(|s| s.code),
        Some(2),
        "expected status.code=ERROR on CLIENT span for 5xx upstream: {client:#?}",
    );

    // Request-side parse still landed — body was small and JSON-valid, so
    // `gen_ai.request.model` should be on the span even though the upstream
    // call failed.
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.request.model"),
        Some("gpt-4o-error"),
        "request-side parse must populate `gen_ai.request.model` even when \
         the upstream returns 5xx: {client:#?}",
    );
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.provider.name"),
        Some("openai"),
    );

    // Response-side parse should NOT have populated `gen_ai.response.*` —
    // a 503 body isn't a valid provider response. Spot-check the most
    // common keys to catch a regression that runs the response parser on
    // error bodies.
    assert!(
        string_attr(&client.attributes, "gen_ai.response.id").is_none(),
        "response-side attrs must NOT land for a 5xx upstream: {client:#?}",
    );
    assert!(
        int_attr(&client.attributes, "gen_ai.usage.input_tokens").is_none(),
        "usage attrs must NOT land for a 5xx upstream: {client:#?}",
    );
}

/// Client opens a streaming response, reads the first chunk, then drops
/// the response body before the upstream finishes streaming. The gateway's
/// response-body tee observes the drop and fires its oneshot with
/// `client_disconnected: true`, which the spawned parse-and-record task
/// lifts onto the inner CLIENT span.
///
/// Uses [`start_slow_streaming_chat_completions_upstream`] so chunks are
/// spaced out — the client has time to receive one chunk and disconnect
/// before the rest arrive.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_otel_proxy_client_disconnect_mid_stream_marks_client_span() {
    let collector = OtlpTestCollector::start().await;
    let traces_url = collector.traces_url();
    // 200 ms between chunks → plenty of time for the client to drop after
    // the first chunk but still well under the test's overall budget.
    let mock_port = start_slow_streaming_chat_completions_upstream(200);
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
        .post(gw.url("/v1/proxy/mock/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "gpt-4o-disconnect",
            "messages": [{"role": "user", "content": "stream please"}],
            "stream": true,
        }))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);

    // Read the first chunk so we know the gateway has started forwarding,
    // then drop the response body without draining the rest. Dropping
    // `resp` closes the underlying connection on the gateway side — the
    // tee picks that up via its Drop impl and signals `client_disconnected`.
    let mut stream = resp.bytes_stream();
    let first_chunk = stream
        .next()
        .await
        .expect("expected at least one chunk")
        .expect("first chunk read");
    assert!(!first_chunk.is_empty(), "first chunk should not be empty");
    drop(stream);

    // Wait long enough for the gateway to (a) try to send the next chunk,
    // (b) observe the closed connection on the forward side, (c) drop the
    // tee stream, (d) let the spawned record task record on the span.
    // Two chunk-delays is generous.
    tokio::time::sleep(Duration::from_millis(600)).await;

    tokio::task::spawn_blocking(move || gw.shutdown_gracefully(Duration::from_secs(20)))
        .await
        .expect("shutdown task panicked");

    assert!(
        collector.wait_for_spans(1, Duration::from_secs(5)).await,
        "no spans received after client disconnect",
    );
    let captured = collector.captured_spans();
    let client = first_client_span(&captured)
        .unwrap_or_else(|| panic!("no CLIENT-kind span in capture: {captured:#?}"));

    // The tee's Drop fires `client_disconnected: true`, which the spawned
    // record task lifts onto the CLIENT span.
    assert_eq!(
        bool_attr(&client.attributes, "nanogateway.otel.client_disconnected"),
        Some(true),
        "CLIENT span must carry `nanogateway.otel.client_disconnected = true` \
         after a mid-stream client drop: {client:#?}",
    );
    // Request-side parse still ran — body was tiny.
    assert_eq!(
        string_attr(&client.attributes, "gen_ai.request.model"),
        Some("gpt-4o-disconnect"),
    );
    // The upstream succeeded (status 200), so the CLIENT span is NOT
    // marked as ERROR — a client-side disconnect is not an upstream error.
    assert_eq!(
        int_attr(&client.attributes, "http.response.status_code"),
        Some(200),
        "upstream returned 200; CLIENT span must reflect that even if the \
         client dropped mid-stream: {client:#?}",
    );
}
