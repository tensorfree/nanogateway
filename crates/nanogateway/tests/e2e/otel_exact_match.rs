//! End-to-end *exact match* of the OpenTelemetry span tree emitted for a
//! request driven through the gateway by an external SDK, hitting the
//! real provider (not a canned mock).
//!
//! The other tests in `otel.rs` cherry-pick individual `gen_ai.*` /
//! `http.*` attributes against a canned upstream; this file canonicalizes
//! the full OTLP `ResourceSpans -> ScopeSpans -> Span` structure against
//! the real OpenAI API and asserts on every key and value present (after
//! redacting only framework noise like per-span timings and the SDK's
//! User-Agent). Determinism comes from `temperature=0.0` on the Python
//! side plus the CI caching MITM proxy, which together pin the response
//! id, model snapshot, token counts, finish reason, and output text. The
//! intent is a regression guardrail against silent shape changes —
//! attribute renames, new fields, parent-link breakage, resource-tag
//! changes, response-text drift — that the cherry-picked tests would
//! let through.
//!
//! Each test:
//!
//! 1. Brings up the in-process `OtlpTestCollector` and the gateway
//!    binary pointed at the real OpenAI provider (builtin defaults).
//! 2. Invokes a Python script (path supplied by the caller) which drives
//!    a real SDK call against the gateway. `OPENAI_BASE_URL` is set on
//!    the child so the script doesn't need to know the gateway port.
//! 3. SIGTERMs the gateway so the OTLP exporter flushes its batch, then
//!    canonicalizes the captured spans and compares to the expected tree.
//!
//! Requires `OPENAI_API_KEY` in the env (forwarded to the gateway so it
//! can authenticate against the real OpenAI API) and Python 3 with the
//! `openai` package on `PATH`. In CI the gateway routes outbound
//! provider calls through the caching MITM proxy via
//! `NANOGATEWAY_E2E_PROXY`, which is already plumbed by
//! `helpers::nanogateway_bin`.

use super::helpers::start_gateway;
use nanogateway_otel::test_collector::OtlpTestCollector;
use opentelemetry_proto::tonic::common::v1::any_value::Value as AnyValueInner;
use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue};
use opentelemetry_proto::tonic::trace::v1::span::SpanKind;
use opentelemetry_proto::tonic::trace::v1::status::StatusCode;
use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// Resolve an OTLP span-kind enum (`i32` on the wire) to the proto-blessed
/// name (`SPAN_KIND_SERVER`, etc.). An out-of-range value would indicate
/// a proto-version skew with the gateway; fall back to `UNSPECIFIED`
/// rather than panicking the test.
fn kind_name(kind: i32) -> &'static str {
    SpanKind::try_from(kind)
        .unwrap_or(SpanKind::Unspecified)
        .as_str_name()
}

/// Same as [`kind_name`] for `Status.code` (`STATUS_CODE_OK`, etc.).
fn status_name(code: i32) -> &'static str {
    StatusCode::try_from(code)
        .unwrap_or(StatusCode::Unset)
        .as_str_name()
}

/// Convert an OTLP `AnyValue` to a JSON value. Strings/ints/bools/doubles
/// cover everything the gateway records; unknown variants stringify
/// through `Debug` so a future addition is visible in the diff rather
/// than silently dropped.
fn any_value_to_json(value: &AnyValue) -> Value {
    match value.value.as_ref() {
        Some(AnyValueInner::StringValue(s)) => Value::String(s.clone()),
        Some(AnyValueInner::IntValue(i)) => Value::Number((*i).into()),
        Some(AnyValueInner::BoolValue(b)) => Value::Bool(*b),
        Some(AnyValueInner::DoubleValue(f)) => {
            serde_json::Number::from_f64(*f).map_or(Value::Null, Value::Number)
        }
        Some(other) => Value::String(format!("{other:?}")),
        None => Value::Null,
    }
}

/// Replace values that vary across runs with a sentinel: framework
/// noise (per-span timings, worker thread id, source line number, SDK
/// User-Agent) and the one live-API field even `temperature=0.0` can't
/// pin — `gen_ai.response.id`, which OpenAI generates fresh per call.
/// Everything else (model snapshot, finish reason, token counts, output
/// text) is deterministic at T=0 and asserted exactly.
fn mask_attribute(key: &str, value: Value) -> Value {
    match key {
        "user_agent.original"
        | "busy_ns"
        | "idle_ns"
        | "thread.id"
        | "code.line.number"
        | "gen_ai.response.id"
        // Resource-level: the OTel SDK auto-generates a fresh UUIDv7 per
        // gateway process.
        | "service.instance.id" => json!("<REDACTED>"),
        _ => value,
    }
}

/// Build a sorted-key attribute map. Sorting is essential because the
/// OTel SDK can emit fields in arbitrary order (and the order is not
/// guaranteed stable across span-record calls).
fn attributes_to_json(attrs: &[KeyValue]) -> Map<String, Value> {
    let mut pairs: Vec<(String, Value)> = attrs
        .iter()
        .map(|kv| {
            let v = kv.value.as_ref().map_or(Value::Null, any_value_to_json);
            (kv.key.clone(), mask_attribute(&kv.key, v))
        })
        .collect();
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    pairs.into_iter().collect()
}

/// Stable child ordering: by kind first (SERVER before CLIENT
/// lexicographically), then span name. Eliminates flake when the OTLP
/// exporter batches siblings in a non-deterministic order.
fn child_sort_key(span: &Span) -> (&'static str, String) {
    (kind_name(span.kind), span.name.clone())
}

/// Render one span as a JSON object with a fixed key order: `name`,
/// `kind`, `status_code`, `attributes`, `children`. `serde_json::Map`
/// preserves insertion order, so the pretty output mirrors this layout.
fn render_span(span: &Span, children_of: &HashMap<Vec<u8>, Vec<&Span>>) -> Value {
    let mut kids: Vec<&Span> = children_of.get(&span.span_id).cloned().unwrap_or_default();
    kids.sort_by_key(|c| child_sort_key(c));
    let rendered_children: Vec<Value> = kids
        .into_iter()
        .map(|c| render_span(c, children_of))
        .collect();

    let mut obj = Map::new();
    obj.insert("name".to_owned(), Value::String(span.name.clone()));
    obj.insert(
        "kind".to_owned(),
        Value::String(kind_name(span.kind).to_owned()),
    );
    obj.insert(
        "status_code".to_owned(),
        Value::String(status_name(span.status.as_ref().map_or(0, |s| s.code)).to_owned()),
    );
    obj.insert(
        "attributes".to_owned(),
        Value::Object(attributes_to_json(&span.attributes)),
    );
    obj.insert("children".to_owned(), Value::Array(rendered_children));
    Value::Object(obj)
}

/// Render one `ScopeSpans` bucket. We still build a parent → children
/// tree *within* the bucket (a span whose parent_span_id points outside
/// becomes a root) — that keeps the random `span_id` / `parent_span_id`
/// bytes out of the asserted output while preserving the relationship.
fn render_scope_spans(ss: &ScopeSpans) -> Value {
    let known_ids: std::collections::HashSet<&[u8]> =
        ss.spans.iter().map(|s| s.span_id.as_slice()).collect();
    let mut children_of: HashMap<Vec<u8>, Vec<&Span>> = HashMap::new();
    let mut roots: Vec<&Span> = Vec::new();
    for s in &ss.spans {
        if s.parent_span_id.is_empty() || !known_ids.contains(s.parent_span_id.as_slice()) {
            roots.push(s);
        } else {
            children_of
                .entry(s.parent_span_id.clone())
                .or_default()
                .push(s);
        }
    }
    roots.sort_by_key(|s| child_sort_key(s));
    let spans: Vec<Value> = roots.iter().map(|r| render_span(r, &children_of)).collect();

    let scope = ss.scope.as_ref();
    let scope_name = scope.map(|s| s.name.as_str()).unwrap_or("");
    let scope_version = scope.map(|s| s.version.as_str()).unwrap_or("");

    let mut obj = Map::new();
    obj.insert(
        "scope_name".to_owned(),
        Value::String(scope_name.to_owned()),
    );
    obj.insert(
        "scope_version".to_owned(),
        Value::String(scope_version.to_owned()),
    );
    obj.insert("spans".to_owned(), Value::Array(spans));
    Value::Object(obj)
}

/// Render one `ResourceSpans` bucket, preserving its `Resource` block
/// alongside its scopes. The collector receives one of these per OTLP
/// export call; for our tiny test that's exactly one, but the
/// serialization handles N to stay honest with the wire shape.
fn render_resource_spans(rs: &ResourceSpans) -> Value {
    let resource_attrs = rs
        .resource
        .as_ref()
        .map(|r| attributes_to_json(&r.attributes))
        .unwrap_or_default();
    let scopes: Vec<Value> = rs.scope_spans.iter().map(render_scope_spans).collect();

    let mut resource_obj = Map::new();
    resource_obj.insert("attributes".to_owned(), Value::Object(resource_attrs));

    let mut obj = Map::new();
    obj.insert("resource".to_owned(), Value::Object(resource_obj));
    obj.insert("scope_spans".to_owned(), Value::Array(scopes));
    Value::Object(obj)
}

/// Top-level serialization: mirror the OTLP `ResourceSpans -> ScopeSpans
/// -> Span` nesting so the resource attributes (service.name, SDK
/// telemetry tags, etc.) are part of what we assert on.
fn build_tree(captured: &[ResourceSpans]) -> Value {
    let buckets: Vec<Value> = captured.iter().map(render_resource_spans).collect();
    json!({ "resource_spans": buckets })
}

/// Directory holding the bundled Python scripts. Resolved at compile
/// time from the manifest dir so the path is independent of the
/// caller's CWD (which `cargo nextest` doesn't pin).
fn python_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("e2e")
        .join("python")
}

/// End-to-end harness: bring up the collector + the gateway (pointed at
/// the real OpenAI API via the builtin provider defaults), run the
/// supplied Python script against the gateway, send SIGTERM so the OTLP
/// exporter flushes, then assert the canonicalized span tree equals
/// `expected`.
async fn run_otel_python_exact_match(python_path: &Path, expected: &str) {
    // The gateway forwards to OpenAI using the credential resolved from
    // `env::OPENAI_API_KEY` (see `nanogateway-config/builtin/defaults.toml`).
    // We forward whatever the test process inherits so CI's secret
    // injection flows through unchanged.
    let openai_api_key = std::env::var("OPENAI_API_KEY")
        .expect("OPENAI_API_KEY must be set for the otel exact-match test");

    let collector = OtlpTestCollector::start().await;
    let traces_url = collector.traces_url();
    let gw = start_gateway(
        None,
        vec![
            ("OTEL_EXPORTER_OTLP_ENDPOINT", &traces_url),
            ("OTEL_EXPORTER_OTLP_PROTOCOL", "http/protobuf"),
            ("OTEL_SERVICE_NAME", "nanogateway-otel-e2e"),
            ("OPENAI_API_KEY", openai_api_key.as_str()),
        ],
    );

    // The OpenAI SDK appends `/chat/completions` to whatever `base_url`
    // we hand it, so we point it at `<gateway>/openai/v1` — the builtin
    // `openai` provider routes `/openai/v1/chat/completions` to
    // `api.openai.com/v1/chat/completions` with the resolved bearer token.
    let base_url = gw.url("/openai/v1");
    let python_path = python_path.to_owned();
    let py_output = tokio::task::spawn_blocking(move || {
        Command::new("python3")
            .arg(&python_path)
            .env("OPENAI_BASE_URL", &base_url)
            .output()
            .expect("spawn python3")
    })
    .await
    .expect("python task panicked");
    assert!(
        py_output.status.success(),
        "python script failed (status {:?})\nstdout: {}\nstderr: {}",
        py_output.status,
        String::from_utf8_lossy(&py_output.stdout),
        String::from_utf8_lossy(&py_output.stderr),
    );

    // SIGTERM the gateway and wait for it to drain the OTLP batch.
    // `spawn_blocking` mirrors the pattern in `otel.rs` — keeps the test
    // runtime alive so the collector task can accept the flushed POST.
    tokio::task::spawn_blocking(move || gw.shutdown_gracefully(Duration::from_secs(20)))
        .await
        .expect("shutdown task panicked");
    assert!(
        collector.wait_for_spans(1, Duration::from_secs(5)).await,
        "no spans received from gateway",
    );

    let captured = collector.captured_spans();
    let tree = build_tree(&captured);
    let actual = serde_json::to_string_pretty(&tree).expect("serialize tree");

    assert_eq!(
        actual.trim(),
        expected.trim(),
        "span tree did not match expected.\n--- actual ---\n{actual}\n--- expected ---\n{expected}",
    );
}

#[tokio::test]
async fn test_otel_exact_match_openai_chat() {
    let python_path = python_dir().join("openai_chat_simple.py");
    let expected = r#"{
  "resource_spans": [
    {
      "resource": {
        "attributes": {
          "service.instance.id": "<REDACTED>",
          "service.name": "nanogateway-otel-e2e",
          "service.version": "0.0.0",
          "telemetry.sdk.language": "rust",
          "telemetry.sdk.name": "opentelemetry",
          "telemetry.sdk.version": "0.31.0"
        }
      },
      "scope_spans": [
        {
          "scope_name": "nanogateway-otel",
          "scope_version": "",
          "spans": [
            {
              "name": "POST /openai",
              "kind": "SPAN_KIND_SERVER",
              "status_code": "STATUS_CODE_OK",
              "attributes": {
                "busy_ns": "<REDACTED>",
                "code.file.path": "nanogateway-otel/src/middleware.rs",
                "code.line.number": "<REDACTED>",
                "code.module.name": "nanogateway_otel::middleware",
                "http.request.method": "POST",
                "http.response.status_code": "200",
                "http.route": "/openai",
                "idle_ns": "<REDACTED>",
                "network.protocol.version": "1.1",
                "server.address": "127.0.0.1",
                "target": "nanogateway",
                "thread.id": "<REDACTED>",
                "thread.name": "tokio-rt-worker",
                "url.path": "/openai/v1/chat/completions",
                "url.query": "",
                "url.scheme": "http",
                "user_agent.original": "<REDACTED>"
              },
              "children": [
                {
                  "name": "chat",
                  "kind": "SPAN_KIND_CLIENT",
                  "status_code": "STATUS_CODE_OK",
                  "attributes": {
                    "busy_ns": "<REDACTED>",
                    "code.file.path": "nanogateway/src/proxy.rs",
                    "code.line.number": "<REDACTED>",
                    "code.module.name": "nanogateway::proxy",
                    "gen_ai.input.messages": "[{\"role\":\"user\",\"parts\":[{\"type\":\"text\",\"content\":\"Hello from the exact-match test.\"}]}]",
                    "gen_ai.operation.name": "chat",
                    "gen_ai.output.messages": "[{\"role\":\"assistant\",\"parts\":[{\"type\":\"text\",\"content\":\"Hello! How can I assist you today?\"}],\"finish_reason\":\"stop\"}]",
                    "gen_ai.provider.name": "openai",
                    "gen_ai.request.max_tokens": 64,
                    "gen_ai.request.model": "gpt-4o-mini",
                    "gen_ai.request.temperature": 0.0,
                    "gen_ai.response.finish_reasons": "[\"stop\"]",
                    "gen_ai.response.id": "<REDACTED>",
                    "gen_ai.response.model": "gpt-4o-mini-2024-07-18",
                    "gen_ai.usage.cache_read.input_tokens": 0,
                    "gen_ai.usage.input_tokens": 14,
                    "gen_ai.usage.output_tokens": 9,
                    "gen_ai.usage.reasoning.output_tokens": 0,
                    "http.request.method": "POST",
                    "http.response.status_code": "200",
                    "idle_ns": "<REDACTED>",
                    "server.address": "api.openai.com",
                    "server.port": "443",
                    "target": "nanogateway",
                    "thread.id": "<REDACTED>",
                    "thread.name": "tokio-rt-worker"
                  },
                  "children": []
                }
              ]
            }
          ]
        }
      ]
    }
  ]
}"#;
    run_otel_python_exact_match(&python_path, expected).await;
}
