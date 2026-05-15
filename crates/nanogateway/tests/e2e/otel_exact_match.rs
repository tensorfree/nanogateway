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
//!    binary pointed at the real provider (builtin defaults).
//! 2. Invokes a Python script (path supplied by the caller) which drives
//!    a real SDK call against the gateway. The SDK's `*_BASE_URL` env
//!    var is set on the child so the script doesn't need to know the
//!    gateway port.
//! 3. SIGTERMs the gateway so the OTLP exporter flushes its batch, then
//!    canonicalizes the captured spans and compares to the expected tree.
//!
//! Requires the relevant provider API key in the env (`OPENAI_API_KEY`
//! for the OpenAI test, `ANTHROPIC_API_KEY` for the Anthropic test;
//! forwarded to the gateway so it can authenticate against the real
//! provider) and Python 3 with the corresponding SDK package (`openai`
//! / `anthropic`) on `PATH`. In CI the gateway routes outbound provider
//! calls through the caching MITM proxy via `NANOGATEWAY_E2E_PROXY`,
//! which is already plumbed by `helpers::nanogateway_bin`.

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

/// Inputs to [`run_otel_python_exact_match`]. Bundles the provider-
/// specific pieces — which API key to forward, which subpath of the
/// gateway to hand to the SDK, and which env var the SDK reads for its
/// base URL — so the shared harness stays generic across providers.
struct ExactMatchCase<'a> {
    /// Python script to run against the gateway.
    python_path: &'a Path,
    /// Env var holding the provider API key (e.g. `OPENAI_API_KEY`,
    /// `ANTHROPIC_API_KEY`). Forwarded from the test process into the
    /// gateway subprocess so the resolved credential authenticates the
    /// real upstream call.
    api_key_env: &'a str,
    /// Path appended to the gateway's base URL to form the SDK base URL
    /// (e.g. `/openai/v1` for OpenAI, `/anthropic` for Anthropic — the
    /// Anthropic SDK adds the `/v1/messages` suffix itself).
    gateway_subpath: &'a str,
    /// Env var the Python SDK reads for its base URL (e.g.
    /// `OPENAI_BASE_URL`, `ANTHROPIC_BASE_URL`).
    sdk_base_url_env: &'a str,
    /// Canonicalized span tree to assert against.
    expected: &'a str,
}

/// End-to-end harness: bring up the collector + the gateway (pointed at
/// the real upstream API via the builtin provider defaults), run the
/// supplied Python script against the gateway, send SIGTERM so the OTLP
/// exporter flushes, then assert the canonicalized span tree equals
/// `expected`.
async fn run_otel_python_exact_match(case: ExactMatchCase<'_>) {
    // The gateway forwards to the upstream using the credential resolved
    // from the provider's API-key env var (see
    // `nanogateway-config/builtin/defaults.toml`). We forward whatever
    // the test process inherits so CI's secret injection flows through
    // unchanged.
    let api_key = std::env::var(case.api_key_env).unwrap_or_else(|_| {
        panic!(
            "{} must be set for the otel exact-match test",
            case.api_key_env
        )
    });

    let collector = OtlpTestCollector::start().await;
    let traces_url = collector.traces_url();
    let gw = start_gateway(
        None,
        vec![
            ("OTEL_EXPORTER_OTLP_ENDPOINT", &traces_url),
            ("OTEL_EXPORTER_OTLP_PROTOCOL", "http/protobuf"),
            ("OTEL_SERVICE_NAME", "nanogateway-otel-e2e"),
            (case.api_key_env, api_key.as_str()),
        ],
    );

    let base_url = gw.url(case.gateway_subpath);
    let python_path = case.python_path.to_owned();
    let sdk_base_url_env = case.sdk_base_url_env.to_owned();
    let py_output = tokio::task::spawn_blocking(move || {
        Command::new("python3")
            .arg(&python_path)
            .env(&sdk_base_url_env, &base_url)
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
        case.expected.trim(),
        "span tree did not match expected.\n--- actual ---\n{actual}\n--- expected ---\n{expected}",
        expected = case.expected,
    );
}

/// Resolve the GCP project the way the Google SDKs do: shell out to the
/// standard `google.auth.default()` ADC entrypoint, which walks the
/// `GOOGLE_CLOUD_PROJECT` env, ADC JSON (`project_id` / `quota_project_id`),
/// and metadata-server fallback chain. We use the Python library — already
/// required for the e2e harness — rather than reimplementing the chain or
/// reading the credential file directly so the inferred project stays in
/// lockstep with whatever the colocated Vertex SDK call resolves.
fn infer_gcp_project_from_adc() -> String {
    let output = Command::new("python3")
        .arg("-c")
        .arg("import google.auth, sys; _, p = google.auth.default(); sys.stdout.write(p or '')")
        .output()
        .expect("spawn python3 for ADC project lookup");
    assert!(
        output.status.success(),
        "python google.auth.default() failed (status {:?})\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let project = String::from_utf8(output.stdout)
        .expect("ADC project lookup returned non-UTF8")
        .trim()
        .to_owned();
    assert!(
        !project.is_empty(),
        "google.auth.default() returned no project; set GOOGLE_CLOUD_PROJECT or `gcloud auth application-default login` with a project-bound credential",
    );
    project
}

/// GCP Vertex variant of [`run_otel_python_exact_match`]. Forwards the
/// caller's GCP env (ADC / project) to the gateway so it can resolve a
/// real Vertex credential, drives a `:generateContent` call against the
/// configured `region` + `model`, then exact-matches the captured span
/// tree against `expected_template`.
///
/// `expected_template` is a literal `&str` with the project ID stamped
/// out as `<PROJECT>` — the actual project is inferred from ADC via
/// `google.auth.default()` (same fallback chain the Google SDKs use:
/// `GOOGLE_CLOUD_PROJECT` env, then the ADC JSON's `project_id` /
/// `quota_project_id`, then the metadata server) and substituted into
/// the *actual* rendered tree before comparison, so the asserted
/// expectation stays stable across developer machines and CI.
async fn run_otel_vertex_exact_match(region: &str, model: &str, expected_template: &str) {
    // Same env-forwarding set as `providers/gcp_vertex.rs`: ADC file
    // location, project, quota project, and HOME (for the well-known ADC
    // path when GOOGLE_APPLICATION_CREDENTIALS is unset).
    const GCP_ENV_VARS: &[&str] = &[
        "GOOGLE_APPLICATION_CREDENTIALS",
        "GOOGLE_CLOUD_PROJECT",
        "GOOGLE_CLOUD_QUOTA_PROJECT",
        "HOME",
    ];
    let project = infer_gcp_project_from_adc();
    let gcp_env: Vec<(String, String)> = GCP_ENV_VARS
        .iter()
        .filter_map(|k| std::env::var(k).ok().map(|v| ((*k).to_owned(), v)))
        .collect();

    let collector = OtlpTestCollector::start().await;
    let traces_url = collector.traces_url();
    let mut env: Vec<(&str, &str)> = vec![
        ("OTEL_EXPORTER_OTLP_ENDPOINT", traces_url.as_str()),
        ("OTEL_EXPORTER_OTLP_PROTOCOL", "http/protobuf"),
        ("OTEL_SERVICE_NAME", "nanogateway-otel-e2e"),
    ];
    for (k, v) in &gcp_env {
        env.push((k.as_str(), v.as_str()));
    }
    let gw = start_gateway(None, env);

    // The Python script appends `/v1/projects/...:generateContent` onto
    // the base, so the gateway sees `/gcp_vertex/v1/projects/...` and
    // routes it through the builtin `gcp_vertex` provider.
    let base_url = gw.url("/gcp_vertex");
    let python_path = python_dir().join("gcp_vertex_generate_content.py");
    let project_for_py = project.clone();
    let region_for_py = region.to_owned();
    let model_for_py = model.to_owned();
    let py_output = tokio::task::spawn_blocking(move || {
        Command::new("python3")
            .arg(&python_path)
            .env("GATEWAY_BASE_URL", &base_url)
            .env("GCP_PROJECT", &project_for_py)
            .env("GCP_REGION", &region_for_py)
            .env("GCP_MODEL", &model_for_py)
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
    // Replace the test-time project ID with the stable placeholder so the
    // asserted expectation can be a static template.
    let normalized = actual.replace(&project, "<PROJECT>");

    assert_eq!(
        normalized.trim(),
        expected_template.trim(),
        "span tree did not match expected.\n--- actual (project replaced with <PROJECT>) ---\n{normalized}\n--- expected ---\n{expected_template}",
    );
}

#[tokio::test]
async fn test_otel_exact_match_openai_chat() {
    // The OpenAI SDK appends `/chat/completions` to whatever `base_url`
    // we hand it, so we point it at `<gateway>/openai/v1` — the builtin
    // `openai` provider routes `/openai/v1/chat/completions` to
    // `api.openai.com/v1/chat/completions` with the resolved bearer token.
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
    run_otel_python_exact_match(ExactMatchCase {
        python_path: &python_path,
        api_key_env: "OPENAI_API_KEY",
        gateway_subpath: "/openai/v1",
        sdk_base_url_env: "OPENAI_BASE_URL",
        expected,
    })
    .await;
}

#[tokio::test]
async fn test_otel_exact_match_anthropic_messages() {
    // The Anthropic SDK appends `/v1/messages` to its `base_url`, so we
    // point it at `<gateway>/anthropic` — the builtin `anthropic`
    // provider routes `/anthropic/v1/messages` to
    // `api.anthropic.com/v1/messages` with the resolved `X-API-Key` header.
    let python_path = python_dir().join("anthropic_messages_simple.py");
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
              "name": "POST /anthropic",
              "kind": "SPAN_KIND_SERVER",
              "status_code": "STATUS_CODE_OK",
              "attributes": {
                "busy_ns": "<REDACTED>",
                "code.file.path": "nanogateway-otel/src/middleware.rs",
                "code.line.number": "<REDACTED>",
                "code.module.name": "nanogateway_otel::middleware",
                "http.request.method": "POST",
                "http.response.status_code": "200",
                "http.route": "/anthropic",
                "idle_ns": "<REDACTED>",
                "network.protocol.version": "1.1",
                "server.address": "127.0.0.1",
                "target": "nanogateway",
                "thread.id": "<REDACTED>",
                "thread.name": "tokio-rt-worker",
                "url.path": "/anthropic/v1/messages",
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
                    "gen_ai.input.messages": "[{\"role\":\"user\",\"parts\":[{\"type\":\"text\",\"content\":\"Please respond with only the word 'Hello'.\"}]}]",
                    "gen_ai.operation.name": "chat",
                    "gen_ai.output.messages": "[{\"role\":\"assistant\",\"parts\":[{\"type\":\"text\",\"content\":\"Hello\"}],\"finish_reason\":\"stop\"}]",
                    "gen_ai.provider.name": "anthropic",
                    "gen_ai.request.max_tokens": 64,
                    "gen_ai.request.model": "claude-haiku-4-5",
                    "gen_ai.response.finish_reasons": "[\"stop\"]",
                    "gen_ai.response.id": "<REDACTED>",
                    "gen_ai.response.model": "claude-haiku-4-5-20251001",
                    "gen_ai.usage.cache_creation.input_tokens": 0,
                    "gen_ai.usage.cache_read.input_tokens": 0,
                    "gen_ai.usage.input_tokens": 17,
                    "gen_ai.usage.output_tokens": 4,
                    "http.request.method": "POST",
                    "http.response.status_code": "200",
                    "idle_ns": "<REDACTED>",
                    "server.address": "api.anthropic.com",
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
    run_otel_python_exact_match(ExactMatchCase {
        python_path: &python_path,
        api_key_env: "ANTHROPIC_API_KEY",
        gateway_subpath: "/anthropic",
        sdk_base_url_env: "ANTHROPIC_BASE_URL",
        expected,
    })
    .await;
}

// =============================================================================
// GCP Vertex `:generateContent`
// =============================================================================
//
// These two tests exercise the GCP Vertex region-selection path that the
// `aaron/gcp-region` branch adds: the matched special route's
// `region_capture_group` resolves the per-request region, and
// `SpecialRouteGroup::GcpVertex::hostname` rewrites the upstream host
// accordingly. The pair pins both regional shapes:
//
//   - `locations/global` → `aiplatform.googleapis.com` (unprefixed).
//   - `locations/us-central1` → `us-central1-aiplatform.googleapis.com`
//     (region-prefixed).
//
// `server.address` on the inner CLIENT span differs in shape between
// the two; the rest of the inner-span shape (gen_ai.* attributes from
// the Vertex parser in `nanogateway-otel::parsers::mod`) matches except
// where the chosen model itself causes drift — different model
// snapshots respond with different output text / token counts under
// the same `temperature=0.0` + `max_tokens=64` request.

// `locations/global` accepts the preview model the `providers/gcp_vertex.rs`
// tests use; the regional endpoints don't always carry preview SKUs, so the
// us-central1 test pins a separate, broadly-available stable snapshot.
const VERTEX_MODEL_GLOBAL: &str = "gemini-3-flash-preview";
const VERTEX_MODEL_US_CENTRAL1: &str = "gemini-2.5-flash";

#[tokio::test]
async fn test_otel_exact_match_gcp_vertex_generate_content_global() {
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
              "name": "POST /gcp_vertex",
              "kind": "SPAN_KIND_SERVER",
              "status_code": "STATUS_CODE_OK",
              "attributes": {
                "busy_ns": "<REDACTED>",
                "code.file.path": "nanogateway-otel/src/middleware.rs",
                "code.line.number": "<REDACTED>",
                "code.module.name": "nanogateway_otel::middleware",
                "http.request.method": "POST",
                "http.response.status_code": "200",
                "http.route": "/gcp_vertex",
                "idle_ns": "<REDACTED>",
                "network.protocol.version": "1.1",
                "server.address": "127.0.0.1",
                "target": "nanogateway",
                "thread.id": "<REDACTED>",
                "thread.name": "tokio-rt-worker",
                "url.path": "/gcp_vertex/v1/projects/<PROJECT>/locations/global/publishers/google/models/gemini-3-flash-preview:generateContent",
                "url.query": "",
                "url.scheme": "http",
                "user_agent.original": "<REDACTED>"
              },
              "children": [
                {
                  "name": "generate_content gemini-3-flash-preview",
                  "kind": "SPAN_KIND_CLIENT",
                  "status_code": "STATUS_CODE_OK",
                  "attributes": {
                    "busy_ns": "<REDACTED>",
                    "code.file.path": "nanogateway/src/proxy.rs",
                    "code.line.number": "<REDACTED>",
                    "code.module.name": "nanogateway::proxy",
                    "gen_ai.input.messages": "[{\"role\":\"user\",\"parts\":[{\"type\":\"text\",\"content\":\"Output 'Hello'\"}]}]",
                    "gen_ai.operation.name": "generate_content",
                    "gen_ai.output.messages": "[{\"role\":\"assistant\",\"parts\":[{\"type\":\"text\",\"content\":\"Hello\"}],\"finish_reason\":\"stop\"}]",
                    "gen_ai.provider.name": "gcp.vertex_ai",
                    "gen_ai.request.max_tokens": 64,
                    "gen_ai.request.model": "gemini-3-flash-preview",
                    "gen_ai.request.temperature": 0.0,
                    "gen_ai.response.finish_reasons": "[\"stop\"]",
                    "gen_ai.response.id": "<REDACTED>",
                    "gen_ai.response.model": "gemini-3-flash-preview",
                    "gen_ai.usage.input_tokens": 4,
                    "gen_ai.usage.output_tokens": 1,
                    "http.request.method": "POST",
                    "http.response.status_code": "200",
                    "idle_ns": "<REDACTED>",
                    "server.address": "aiplatform.googleapis.com",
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
    run_otel_vertex_exact_match("global", VERTEX_MODEL_GLOBAL, expected).await;
}

#[tokio::test]
async fn test_otel_exact_match_gcp_vertex_generate_content_us_central1() {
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
              "name": "POST /gcp_vertex",
              "kind": "SPAN_KIND_SERVER",
              "status_code": "STATUS_CODE_OK",
              "attributes": {
                "busy_ns": "<REDACTED>",
                "code.file.path": "nanogateway-otel/src/middleware.rs",
                "code.line.number": "<REDACTED>",
                "code.module.name": "nanogateway_otel::middleware",
                "http.request.method": "POST",
                "http.response.status_code": "200",
                "http.route": "/gcp_vertex",
                "idle_ns": "<REDACTED>",
                "network.protocol.version": "1.1",
                "server.address": "127.0.0.1",
                "target": "nanogateway",
                "thread.id": "<REDACTED>",
                "thread.name": "tokio-rt-worker",
                "url.path": "/gcp_vertex/v1/projects/<PROJECT>/locations/us-central1/publishers/google/models/gemini-2.5-flash:generateContent",
                "url.query": "",
                "url.scheme": "http",
                "user_agent.original": "<REDACTED>"
              },
              "children": [
                {
                  "name": "generate_content gemini-2.5-flash",
                  "kind": "SPAN_KIND_CLIENT",
                  "status_code": "STATUS_CODE_OK",
                  "attributes": {
                    "busy_ns": "<REDACTED>",
                    "code.file.path": "nanogateway/src/proxy.rs",
                    "code.line.number": "<REDACTED>",
                    "code.module.name": "nanogateway::proxy",
                    "gen_ai.input.messages": "[{\"role\":\"user\",\"parts\":[{\"type\":\"text\",\"content\":\"Output 'Hello'\"}]}]",
                    "gen_ai.operation.name": "generate_content",
                    "gen_ai.output.messages": "[{\"role\":\"assistant\",\"parts\":[{\"type\":\"text\",\"content\":\"Hello\"}],\"finish_reason\":\"stop\"}]",
                    "gen_ai.provider.name": "gcp.vertex_ai",
                    "gen_ai.request.max_tokens": 64,
                    "gen_ai.request.model": "gemini-2.5-flash",
                    "gen_ai.request.temperature": 0.0,
                    "gen_ai.response.finish_reasons": "[\"stop\"]",
                    "gen_ai.response.id": "<REDACTED>",
                    "gen_ai.response.model": "gemini-2.5-flash",
                    "gen_ai.usage.input_tokens": 4,
                    "gen_ai.usage.output_tokens": 1,
                    "http.request.method": "POST",
                    "http.response.status_code": "200",
                    "idle_ns": "<REDACTED>",
                    "server.address": "us-central1-aiplatform.googleapis.com",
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
    run_otel_vertex_exact_match("us-central1", VERTEX_MODEL_US_CENTRAL1, expected).await;
}
