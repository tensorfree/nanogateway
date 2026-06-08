#![expect(
    clippy::disallowed_methods,
    reason = "e2e test reads per-provider API keys (OPENAI_API_KEY, ANTHROPIC_API_KEY, etc.) to drive the real upstream"
)]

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
//! 2. Spawns the shared `python -m _harness.runner <module>` entrypoint
//!    against the named client module, which drives a real SDK call
//!    against the gateway. `NANOGATEWAY_BASE_URL` is set on the child
//!    so the client doesn't need to know the gateway port; per-module
//!    `Client.DEFAULT_MODEL` / `DEFAULT_PROMPT` defaults preserve the
//!    exact prompts and models these expected span trees are pinned to.
//! 3. SIGTERMs the gateway so the OTLP exporter flushes its batch, then
//!    canonicalizes the captured spans and compares to the expected tree.
//!
//! Requires the relevant provider credentials in the env (`OPENAI_API_KEY`
//! for the OpenAI test, `ANTHROPIC_API_KEY` for the Anthropic test,
//! `OPENROUTER_API_KEY` for the OpenRouter test, `BASETEN_API_KEY` for
//! the Baseten test, `FIREWORKS_API_KEY` for the Fireworks test,
//! `MISTRAL_API_KEY` for the Mistral test, `TOGETHER_API_KEY` for the
//! Together test, `XAI_API_KEY` for the xAI test, an AWS credential
//! triple — `AWS_ACCESS_KEY_ID` /
//! `AWS_SECRET_ACCESS_KEY` (+ optionally `AWS_SESSION_TOKEN` /
//! `AWS_PROFILE`) — for the AWS Bedrock test; forwarded to the gateway
//! so it can authenticate against the real provider) and Python 3 with
//! the corresponding SDK package (`openai`, `anthropic`, `boto3`,
//! `fireworks-ai`, `mistralai`, `together`) on `PATH`. The OpenRouter,
//! Baseten, and xAI tests reuse the `openai` SDK since all three speak
//! the OpenAI wire format. In CI the gateway routes outbound provider
//! calls through the caching MITM proxy via `NANOGATEWAY_E2E_PROXY`,
//! which is already plumbed by `helpers::nanogateway_bin`.
//!
//! The chat-completion / messages / generate-content cases live here in
//! `mod.rs`; the embeddings cases live in the [`embeddings`] submodule
//! so each operation kind has a single, scannable home rather than this
//! file growing per-operation.

mod embeddings;

use super::helpers::{start_gateway, write_config};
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
///
/// `url.path` gets a structured redaction: GCP Vertex URLs embed a
/// caller-supplied project id between `/projects/` and the next `/`,
/// which varies per environment but isn't otherwise dynamic. Replace
/// only that segment so the surrounding path (the
/// `locations/<region>/...` portion that proves the route-driven
/// hostname rewrite) is still asserted exactly. Paths without
/// `/projects/` pass through unchanged.
///
/// `extra` is a per-test list of additional attribute keys to redact —
/// used by providers whose live API leaks state that the CI MITM cache
/// can't pin (e.g. Fireworks' automatic prompt cache, where
/// `gen_ai.usage.cache_read.input_tokens` swings between 0 and N across
/// back-to-back live calls).
fn mask_attribute(key: &str, value: Value, extra: &[&str]) -> Value {
    match key {
        "user_agent.original"
        | "busy_ns"
        | "idle_ns"
        | "thread.id"
        | "code.line.number"
        | "gen_ai.response.id"
        // Resource-level: the OTel SDK auto-generates a fresh UUIDv7 per
        // gateway process.
        | "service.instance.id"
        // `code.file.path` for the SERVER span lives in the upstream
        // `tensorzero-otel` crate. Cargo resolves git deps under
        // `~/.cargo/git/checkouts/<repo>-<hash>/<short-sha>/...`; both the
        // hash and short SHA change when the pinned rev is bumped, so
        // the path isn't a useful invariant. The `code.module.name`
        // attribute on the same span captures the equivalent info more
        // stably.
        | "code.file.path" => json!("<REDACTED>"),
        // Local listener addresses include a fresh OS-assigned port per
        // gateway invocation (`127.0.0.1:0` resolves to `127.0.0.1:NNNN`).
        // Pin only the host portion; upstream provider addresses
        // (e.g. `api.openai.com`) are preserved verbatim.
        "server.address" => match value.as_str() {
            Some(s) if s.starts_with("127.0.0.1") => json!("127.0.0.1:<REDACTED>"),
            _ => value,
        },
        "url.path" => match value.as_str() {
            Some(s) => Value::String(redact_url_path_project(s)),
            None => value,
        },
        // `gen_ai.output.messages` is a JSON-encoded string. For most
        // providers it's deterministic at `temperature=0.0` and asserted
        // exactly; for the Responses-API image-generation case it
        // contains the hosted-tool-call payload — a per-call `ig_*` id,
        // a multi-hundred-kilobyte base64 `result`, the model-rewritten
        // `revised_prompt`, and a natural-language follow-up text part.
        // [`redact_output_messages_image_gen`] structurally redacts just
        // those bits when the payload includes an `image_generation_call`
        // (matched on the inner item's `type`); other tests pass through
        // unchanged. A test whose whole payload is nondeterministic (e.g.
        // a gpt-oss reasoning model, whose chain-of-thought drifts
        // run-to-run even at `temperature=0` — see `together_chat_simple`)
        // opts into blanking it by listing the key in `extra`.
        "gen_ai.output.messages" => match value.as_str() {
            Some(_) if extra.contains(&key) => json!("<REDACTED>"),
            Some(s) => Value::String(redact_output_messages_image_gen(s)),
            None => value,
        },
        other if extra.contains(&other) => json!("<REDACTED>"),
        _ => value,
    }
}

/// Structurally redact the variable bits of an
/// `image_generation_call`-bearing `gen_ai.output.messages` payload.
/// Pass-through for payloads that don't contain an `image_generation_call`
/// item — the redaction is keyed on the inner item's `type` so chat /
/// embeddings cases (which assert exact assistant text) are unaffected.
///
/// Redacted in place:
/// - any `id` field on a `server_tool_call` part or an
///   `image_generation_call` payload (the live API generates a fresh
///   `ig_*` per call);
/// - the `result` field on an `image_generation_call` (the base64 image
///   payload, which varies per call in both content and byte length —
///   well under the default 4 MiB per-attribute cap, so the parser-side
///   truncation in [`nanogateway_otel::report::report_fallible`] does
///   not trip on it);
/// - the `revised_prompt` field on an `image_generation_call` (the model
///   rewrites the user prompt and the phrasing drifts);
/// - the `content` field on any `text` part inside the messages tree
///   (the assistant's natural-language follow-up after the tool call is
///   LLM-variable even at `temperature=0.0`).
///
/// All other fields (status, action, background, output_format, quality,
/// size, finish_reason, the structural shape of the messages tree) flow
/// through verbatim and are asserted exactly. Invalid JSON / serde
/// failures pass the input through unchanged so a malformed value
/// surfaces in the diff rather than silently disappearing.
fn redact_output_messages_image_gen(s: &str) -> String {
    let mut v: Value = match serde_json::from_str(s) {
        Ok(v) => v,
        Err(_) => return s.to_owned(),
    };
    if !contains_image_generation_call(&v) {
        return s.to_owned();
    }
    redact_image_gen_variables(&mut v);
    serde_json::to_string(&v).unwrap_or_else(|_| s.to_owned())
}

/// True if `v` (or any nested value) is a JSON object whose `type` field
/// equals `"image_generation_call"`. Used to gate
/// [`redact_output_messages_image_gen`] — the structural redaction only
/// kicks in for the image-generation case so unrelated tests pass through.
fn contains_image_generation_call(v: &Value) -> bool {
    match v {
        Value::Object(m) => {
            if matches!(
                m.get("type"),
                Some(Value::String(s)) if s == "image_generation_call",
            ) {
                return true;
            }
            m.values().any(contains_image_generation_call)
        }
        Value::Array(arr) => arr.iter().any(contains_image_generation_call),
        _ => false,
    }
}

/// Walk `v` in place and replace the four variable fields documented on
/// [`redact_output_messages_image_gen`] with `"<REDACTED>"`. Other fields
/// (and non-object/non-array values) pass through.
fn redact_image_gen_variables(v: &mut Value) {
    match v {
        Value::Object(m) => {
            let type_tag = m
                .get("type")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_default();
            match type_tag.as_str() {
                "server_tool_call" => {
                    if let Some(slot) = m.get_mut("id") {
                        *slot = json!("<REDACTED>");
                    }
                }
                "image_generation_call" => {
                    for field in ["id", "result", "revised_prompt"] {
                        if let Some(slot) = m.get_mut(field) {
                            *slot = json!("<REDACTED>");
                        }
                    }
                }
                "text" => {
                    if let Some(slot) = m.get_mut("content") {
                        *slot = json!("<REDACTED>");
                    }
                }
                _ => {}
            }
            for vv in m.values_mut() {
                redact_image_gen_variables(vv);
            }
        }
        Value::Array(arr) => {
            for vv in arr.iter_mut() {
                redact_image_gen_variables(vv);
            }
        }
        _ => {}
    }
}

/// Replace the GCP project segment in `url.path` (the substring between
/// `/projects/` and the next `/`) with `<REDACTED>`. Other paths pass
/// through unchanged. Pulled out of [`mask_attribute`] so it can be
/// unit-tested without dragging in the full OTel KeyValue dance.
fn redact_url_path_project(path: &str) -> String {
    let Some(start_offset) = path.find("/projects/") else {
        return path.to_owned();
    };
    let project_start = start_offset + "/projects/".len();
    let Some(end_rel) = path[project_start..].find('/') else {
        // `/projects/<id>` with no trailing segment — still redact the id.
        return format!("{}/projects/<REDACTED>", &path[..start_offset]);
    };
    let project_end = project_start + end_rel;
    format!(
        "{}<REDACTED>{}",
        &path[..project_start],
        &path[project_end..],
    )
}

/// Build a sorted-key attribute map. Sorting is essential because the
/// OTel SDK can emit fields in arbitrary order (and the order is not
/// guaranteed stable across span-record calls).
fn attributes_to_json(attrs: &[KeyValue], extra_masks: &[&str]) -> Map<String, Value> {
    let mut pairs: Vec<(String, Value)> = attrs
        .iter()
        .map(|kv| {
            let v = kv.value.as_ref().map_or(Value::Null, any_value_to_json);
            (kv.key.clone(), mask_attribute(&kv.key, v, extra_masks))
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
fn render_span(
    span: &Span,
    children_of: &HashMap<Vec<u8>, Vec<&Span>>,
    extra_masks: &[&str],
) -> Value {
    let mut kids: Vec<&Span> = children_of.get(&span.span_id).cloned().unwrap_or_default();
    kids.sort_by_key(|c| child_sort_key(c));
    let rendered_children: Vec<Value> = kids
        .into_iter()
        .map(|c| render_span(c, children_of, extra_masks))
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
        Value::Object(attributes_to_json(&span.attributes, extra_masks)),
    );
    obj.insert("children".to_owned(), Value::Array(rendered_children));
    Value::Object(obj)
}

/// Render one `ScopeSpans` bucket. We still build a parent → children
/// tree *within* the bucket (a span whose parent_span_id points outside
/// becomes a root) — that keeps the random `span_id` / `parent_span_id`
/// bytes out of the asserted output while preserving the relationship.
fn render_scope_spans(ss: &ScopeSpans, extra_masks: &[&str]) -> Value {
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
    let spans: Vec<Value> = roots
        .iter()
        .map(|r| render_span(r, &children_of, extra_masks))
        .collect();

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
fn render_resource_spans(rs: &ResourceSpans, extra_masks: &[&str]) -> Value {
    let resource_attrs = rs
        .resource
        .as_ref()
        .map(|r| attributes_to_json(&r.attributes, extra_masks))
        .unwrap_or_default();
    let scopes: Vec<Value> = rs
        .scope_spans
        .iter()
        .map(|ss| render_scope_spans(ss, extra_masks))
        .collect();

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
fn build_tree(captured: &[ResourceSpans], extra_masks: &[&str]) -> Value {
    let buckets: Vec<Value> = captured
        .iter()
        .map(|rs| render_resource_spans(rs, extra_masks))
        .collect();
    json!({ "resource_spans": buckets })
}

/// Which language harness owns the client module — used to pick the
/// runner subprocess (`python3 -m _harness.runner` vs. `npx tsx
/// _harness/runner.ts`) and the cwd (`tests/e2e/python/` vs.
/// `tests/e2e/typescript/`). Both runners satisfy the same protocol:
/// `runner <client_module>` with `NANOGATEWAY_BASE_URL` set, exit code
/// 0 on success.
#[derive(Clone, Copy)]
enum Harness {
    Python,
    TypeScript,
}

impl Harness {
    /// Directory holding the bundled scripts for this harness language.
    /// Resolved at compile time from the manifest dir so the path is
    /// independent of the caller's CWD (which `cargo nextest` doesn't pin).
    fn cwd(self) -> PathBuf {
        let e2e = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("e2e");
        match self {
            Harness::Python => e2e.join("python"),
            Harness::TypeScript => e2e.join("typescript"),
        }
    }

    /// Build the runner command for this harness pointed at `client_module`.
    /// `current_dir` and `NANOGATEWAY_BASE_URL` are layered on by the caller.
    fn runner_command(self, client_module: &str) -> Command {
        match self {
            Harness::Python => {
                let mut cmd = Command::new("python3");
                cmd.arg("-m").arg("_harness.runner").arg(client_module);
                cmd
            }
            // `--no-install` makes a missing `tsx` (or its devDep) fail
            // fast with a clear error instead of triggering an online
            // install during the test. The Dockerfile preinstalls
            // `node_modules/` against the lockfile; local devs run
            // `npm install` once in `tests/e2e/typescript/`.
            Harness::TypeScript => {
                let mut cmd = Command::new("npx");
                cmd.arg("--no-install")
                    .arg("tsx")
                    .arg("_harness/runner.ts")
                    .arg(client_module);
                cmd
            }
        }
    }

    /// Human-readable name used in failure messages so a panicked test
    /// dump labels its captured streams as "python" or "typescript"
    /// rather than the generic "client".
    fn label(self) -> &'static str {
        match self {
            Harness::Python => "python",
            Harness::TypeScript => "typescript",
        }
    }
}

/// Inputs to [`run_otel_exact_match`]. Bundles the provider-specific
/// pieces — which env vars to forward and which subpath of the gateway
/// to hand to the SDK — so the shared harness stays generic across
/// providers.
struct ExactMatchCase<'a> {
    /// Which language harness drives this case (see [`Harness`]).
    harness: Harness,
    /// Module name passed to the runner entrypoint (e.g.
    /// `"openai_chat_simple"` for Python, `"openai_chat_langchain"` for
    /// TypeScript). The module lives under the harness's cwd and exposes
    /// a `Client` class implementing the `GatewayClientTest` protocol.
    client_module: &'a str,
    /// Env vars whose values are forwarded into the gateway subprocess
    /// and whose absence panics the test up front. Use for per-provider
    /// API keys (e.g. `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`) — failing
    /// fast gives a clearer error than the SDK's downstream auth failure.
    required_env_vars: &'a [&'a str],
    /// Env vars whose values are forwarded if set, silently skipped
    /// otherwise. Use for credential schemes that fall through to
    /// alternative sources — e.g. AWS, where the gateway resolves
    /// `AWS_ACCESS_KEY_ID`/`AWS_SECRET_ACCESS_KEY` (+ optional
    /// `AWS_SESSION_TOKEN`) but can also pull from `AWS_PROFILE` /
    /// `~/.aws/credentials` / IMDS.
    optional_env_vars: &'a [&'a str],
    /// Path appended to the gateway's base URL to form the SDK base URL
    /// (e.g. `/v1/proxy/openai/v1` for OpenAI, `/v1/proxy/anthropic` for
    /// Anthropic — the Anthropic SDK adds the `/v1/messages` suffix itself).
    gateway_subpath: &'a str,
    /// Extra env vars passed to the client subprocess only (not
    /// forwarded to the gateway). Use this for test-side knobs the
    /// script needs to parameterize one shared client across multiple
    /// cases (e.g. region + model id for the GCP Vertex global vs.
    /// regional tests).
    client_extra_env: &'a [(&'a str, &'a str)],
    /// Additional attribute keys to redact when canonicalizing the
    /// captured span tree. Use for provider-specific fields whose values
    /// vary across live calls in a way the CI MITM cache can't pin —
    /// e.g. Fireworks' `gen_ai.usage.cache_read.input_tokens`, which
    /// reflects automatic prompt-prefix caching that warms across runs.
    extra_masked_attributes: &'a [&'a str],
    /// Optional inline gateway config TOML. Providers without a builtin
    /// (e.g. Azure OpenAI, whose resource hostname varies per tenant)
    /// use this to plumb hostname + api-key credential at start time.
    /// `None` falls back to the builtin defaults, used by the OpenAI /
    /// Anthropic cases.
    config_toml: Option<&'a str>,
    /// Canonicalized span tree to assert against.
    expected: &'a str,
}

/// Which OTLP transport the gateway uses to ship spans to the collector.
/// Nearly every per-provider case pins HTTP/protobuf (the transport the
/// collector first served); [`OtlpExport::Grpc`] exercises the gRPC-over-HTTP/2
/// path the gateway uses by default in production (no protocol env var set),
/// covered by exactly one case ([`test_otel_exact_match_openai_chat_grpc`]).
#[derive(Clone, Copy)]
enum OtlpExport {
    HttpProtobuf,
    Grpc,
}

/// End-to-end harness for one transport: bring up the collector + the gateway
/// (pointed at the real upstream API via the builtin provider defaults), run
/// the supplied client script against the gateway, send SIGTERM so the OTLP
/// exporter flushes, then assert the canonicalized span tree equals
/// `expected`. Most callers go through [`run_otel_exact_match`], which pins
/// HTTP/protobuf; the `export` knob is here only so the lone gRPC case can
/// reuse the whole harness unchanged.
async fn run_otel_exact_match_with_protocol(case: ExactMatchCase<'_>, export: OtlpExport) {
    // The gateway forwards to the upstream using the credential resolved
    // from the provider's env vars (see
    // `nanogateway-config/builtin/defaults.toml`). We forward whatever
    // the test process inherits so CI's secret injection flows through
    // unchanged. Required vars panic up front (clearer error than the
    // SDK's downstream auth failure); optional vars are skipped if unset
    // so AWS credential resolution can fall through to profile/IMDS.
    let mut forwarded: Vec<(String, String)> = Vec::new();
    for &name in case.required_env_vars {
        let val = std::env::var(name)
            .unwrap_or_else(|_| panic!("{name} must be set for the otel exact-match test"));
        forwarded.push((name.to_owned(), val));
    }
    for &name in case.optional_env_vars {
        if let Ok(val) = std::env::var(name) {
            forwarded.push((name.to_owned(), val));
        }
    }

    // Start only the collector server for the transport under test (binding
    // the other would waste a port we'd never dial), then point the gateway at
    // its endpoint with the matching protocol. The captured span tree is
    // identical either way; `endpoint` is the full per-signal HTTP URL or the
    // gRPC base URL.
    let collector = match export {
        OtlpExport::HttpProtobuf => OtlpTestCollector::start().await,
        OtlpExport::Grpc => OtlpTestCollector::start_grpc().await,
    };
    let (endpoint, protocol): (String, &str) = match export {
        OtlpExport::HttpProtobuf => (collector.traces_url(), "http/protobuf"),
        OtlpExport::Grpc => (collector.grpc_endpoint().to_owned(), "grpc"),
    };
    // `tempfile::NamedTempFile` must outlive `start_gateway` (the gateway
    // re-reads the path) — bind it here so it isn't dropped early.
    let config_file = case.config_toml.map(write_config);
    let mut env_pairs: Vec<(&str, &str)> = vec![
        ("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", &endpoint),
        ("OTEL_EXPORTER_OTLP_PROTOCOL", protocol),
        ("OTEL_SERVICE_NAME", "nanogateway-otel-e2e"),
    ];
    env_pairs.extend(forwarded.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    let gw = start_gateway(config_file.as_ref().map(|f| f.path()), env_pairs);

    let base_url = gw.url(case.gateway_subpath);
    let client_module = case.client_module.to_owned();
    let harness = case.harness;
    let cwd = harness.cwd();
    let client_extra_env: Vec<(String, String)> = case
        .client_extra_env
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    // Also forward whatever values the harness already forwarded to the
    // gateway — the client SDKs sometimes need the same creds (e.g.
    // `google-genai` reads `GOOGLE_APPLICATION_CREDENTIALS` to resolve
    // ADC for client-side bearer tokens, separately from the gateway's
    // own ADC resolution). Forwarding once on each side keeps the env
    // surface symmetric.
    let forwarded_for_client = forwarded.clone();
    let client_output = tokio::task::spawn_blocking(move || {
        // Invoke the shared runner entrypoint with the named client
        // module. `current_dir` lets the runner resolve sibling modules
        // and (for TypeScript) a local `node_modules/` without any
        // sys.path / NODE_PATH munging. The runner reads
        // `NANOGATEWAY_BASE_URL`; other env-var inputs (model, prompt)
        // fall back to per-Client defaults so this helper stays uniform
        // across providers.
        let mut cmd = harness.runner_command(&client_module);
        cmd.current_dir(&cwd).env("NANOGATEWAY_BASE_URL", &base_url);
        for (key, value) in &forwarded_for_client {
            cmd.env(key, value);
        }
        for (key, value) in &client_extra_env {
            cmd.env(key, value);
        }
        cmd.output()
            .unwrap_or_else(|err| panic!("spawn {} runner failed: {err}", harness.label()))
    })
    .await
    .expect("client task panicked");
    if !client_output.status.success() {
        // Dump the gateway subprocess's captured logs so panics show the
        // server-side context (e.g. why a route 404'd) instead of just the
        // SDK's terse status code.
        let (gw_stdout, gw_stderr) = gw.captured_output();
        let label = harness.label();
        panic!(
            "{label} script failed (status {:?})\n\
             --- {label} stdout ---\n{}\n\
             --- {label} stderr ---\n{}\n\
             --- gateway stdout ---\n{}\n\
             --- gateway stderr ---\n{}",
            client_output.status,
            String::from_utf8_lossy(&client_output.stdout),
            String::from_utf8_lossy(&client_output.stderr),
            gw_stdout.join("\n"),
            gw_stderr.join("\n"),
        );
    }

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
    let tree = build_tree(&captured, case.extra_masked_attributes);
    let actual = serde_json::to_string_pretty(&tree).expect("serialize tree");

    assert_eq!(
        actual.trim(),
        case.expected.trim(),
        "span tree did not match expected.\n--- actual ---\n{actual}\n--- expected ---\n{expected}",
        expected = case.expected,
    );
}

/// HTTP/protobuf shorthand for [`run_otel_exact_match_with_protocol`]. The
/// per-provider exact-match tests don't vary the transport, so they call this
/// and never name [`OtlpExport`].
async fn run_otel_exact_match(case: ExactMatchCase<'_>) {
    run_otel_exact_match_with_protocol(case, OtlpExport::HttpProtobuf).await;
}

/// Expected canonical span tree for the OpenAI chat exact-match case. Shared by
/// the HTTP/protobuf test ([`test_otel_exact_match_openai_chat`]) and its gRPC
/// twin ([`test_otel_exact_match_openai_chat_grpc`]): span content is identical
/// across transports, so a single literal keeps the two from drifting.
const OPENAI_CHAT_EXPECTED_TREE: &str = r#"{
  "resource_spans": [
    {
      "resource": {
        "attributes": {
          "service.name": "nanogateway-otel-e2e",
          "telemetry.sdk.language": "rust",
          "telemetry.sdk.name": "opentelemetry",
          "telemetry.sdk.version": "0.32.0"
        }
      },
      "scope_spans": [
        {
          "scope_name": "nanogateway",
          "scope_version": "",
          "spans": [
            {
              "name": "POST /v1/proxy/openai",
              "kind": "SPAN_KIND_SERVER",
              "status_code": "STATUS_CODE_OK",
              "attributes": {
                "busy_ns": "<REDACTED>",
                "code.file.path": "<REDACTED>",
                "code.line.number": "<REDACTED>",
                "code.module.name": "tensorzero_otel",
                "http.request.method": "POST",
                "http.response.status_code": 200,
                "http.route": "/v1/proxy/openai",
                "idle_ns": "<REDACTED>",
                "level": "INFO",
                "network.protocol.version": "1.1",
                "server.address": "127.0.0.1:<REDACTED>",
                "span.type": "web",
                "target": "tensorzero_otel",
                "thread.id": "<REDACTED>",
                "thread.name": "tokio-rt-worker",
                "url.path": "/v1/proxy/openai/v1/chat/completions",
                "url.scheme": "",
                "user_agent.original": "<REDACTED>"
              },
              "children": [
                {
                  "name": "chat",
                  "kind": "SPAN_KIND_CLIENT",
                  "status_code": "STATUS_CODE_OK",
                  "attributes": {
                    "busy_ns": "<REDACTED>",
                    "code.file.path": "<REDACTED>",
                    "code.line.number": "<REDACTED>",
                    "code.module.name": "nanogateway::upstream",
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
                    "http.response.status_code": 200,
                    "idle_ns": "<REDACTED>",
                    "level": "INFO",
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

/// The OpenAI SDK appends `/chat/completions` to whatever `base_url` we hand
/// it, so we point it at `<gateway>/v1/proxy/openai/v1` — the builtin `openai`
/// provider routes `/v1/proxy/openai/v1/chat/completions` to
/// `api.openai.com/v1/chat/completions` with the resolved bearer token.
#[tokio::test]
async fn test_otel_exact_match_openai_chat() {
    run_otel_exact_match(ExactMatchCase {
        harness: Harness::Python,
        client_module: "openai_chat_simple",
        required_env_vars: &["OPENAI_API_KEY"],
        optional_env_vars: &[],
        gateway_subpath: "/v1/proxy/openai/v1",
        client_extra_env: &[],
        extra_masked_attributes: &[],
        config_toml: None,
        expected: OPENAI_CHAT_EXPECTED_TREE,
    })
    .await;
}

/// Same proxy route as [`test_otel_exact_match_openai_chat`], but driven by
/// an *audio-output* request to `gpt-audio-1.5` — a text prompt with
/// `modalities=["text","audio"]` and an `audio` config, mirroring the
/// audio-output example from
/// <https://developers.openai.com/api/docs/guides/audio>. The CLIENT-span
/// `gen_ai.*` attributes are the regression guard for two audio-specific
/// shapes the chat test can't reach:
///
/// - `gen_ai.output.messages` carries an assistant turn with *empty*
///   `parts`: the audio answer (a base64 WAV plus its transcript) lives on
///   the response's `message.audio`, and `message.content` is null. The
///   chat-completions parser reads only `content` + `tool_calls`, so the
///   spoken payload is intentionally absent from the span — pinning that
///   keeps the audio bytes out of telemetry and flags any future change
///   that would start capturing them.
/// - `gen_ai.usage.output_tokens` is masked: `completion_tokens` folds in
///   the audio tokens (here ~46 = 6 text + 40 audio), which drift with the
///   generated waveform's length even at `temperature=0.0` (one run in
///   several even runs away to the 16384 audio-token ceiling), so the live
///   API and the CI MITM cache can't pin it. `input_tokens` (the fixed text
///   prompt) stays deterministic and is asserted exactly.
#[tokio::test]
async fn test_otel_exact_match_openai_audio() {
    let expected = r#"{
  "resource_spans": [
    {
      "resource": {
        "attributes": {
          "service.name": "nanogateway-otel-e2e",
          "telemetry.sdk.language": "rust",
          "telemetry.sdk.name": "opentelemetry",
          "telemetry.sdk.version": "0.32.0"
        }
      },
      "scope_spans": [
        {
          "scope_name": "nanogateway",
          "scope_version": "",
          "spans": [
            {
              "name": "POST /v1/proxy/openai",
              "kind": "SPAN_KIND_SERVER",
              "status_code": "STATUS_CODE_OK",
              "attributes": {
                "busy_ns": "<REDACTED>",
                "code.file.path": "<REDACTED>",
                "code.line.number": "<REDACTED>",
                "code.module.name": "tensorzero_otel",
                "http.request.method": "POST",
                "http.response.status_code": 200,
                "http.route": "/v1/proxy/openai",
                "idle_ns": "<REDACTED>",
                "level": "INFO",
                "network.protocol.version": "1.1",
                "server.address": "127.0.0.1:<REDACTED>",
                "span.type": "web",
                "target": "tensorzero_otel",
                "thread.id": "<REDACTED>",
                "thread.name": "tokio-rt-worker",
                "url.path": "/v1/proxy/openai/v1/chat/completions",
                "url.scheme": "",
                "user_agent.original": "<REDACTED>"
              },
              "children": [
                {
                  "name": "chat",
                  "kind": "SPAN_KIND_CLIENT",
                  "status_code": "STATUS_CODE_OK",
                  "attributes": {
                    "busy_ns": "<REDACTED>",
                    "code.file.path": "<REDACTED>",
                    "code.line.number": "<REDACTED>",
                    "code.module.name": "nanogateway::upstream",
                    "gen_ai.input.messages": "[{\"role\":\"user\",\"parts\":[{\"type\":\"text\",\"content\":\"Just say the word 'Hello'\"}]}]",
                    "gen_ai.operation.name": "chat",
                    "gen_ai.output.messages": "[{\"role\":\"assistant\",\"parts\":[],\"finish_reason\":\"stop\"}]",
                    "gen_ai.provider.name": "openai",
                    "gen_ai.request.model": "gpt-audio-1.5",
                    "gen_ai.request.temperature": 0.0,
                    "gen_ai.response.finish_reasons": "[\"stop\"]",
                    "gen_ai.response.id": "<REDACTED>",
                    "gen_ai.response.model": "gpt-audio-1.5",
                    "gen_ai.usage.cache_read.input_tokens": 0,
                    "gen_ai.usage.input_tokens": 14,
                    "gen_ai.usage.output_tokens": "<REDACTED>",
                    "gen_ai.usage.reasoning.output_tokens": 0,
                    "http.request.method": "POST",
                    "http.response.status_code": 200,
                    "idle_ns": "<REDACTED>",
                    "level": "INFO",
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
    run_otel_exact_match(ExactMatchCase {
        harness: Harness::Python,
        client_module: "openai_audio_simple",
        required_env_vars: &["OPENAI_API_KEY"],
        optional_env_vars: &[],
        gateway_subpath: "/v1/proxy/openai/v1",
        client_extra_env: &[],
        // `completion_tokens` includes the audio output tokens, which vary
        // with the generated waveform run-to-run; mask just that one field.
        extra_masked_attributes: &["gen_ai.usage.output_tokens"],
        config_toml: None,
        expected,
    })
    .await;
}

/// gRPC twin of [`test_otel_exact_match_openai_chat`]: same OpenAI chat call
/// and the same expected span tree, but the gateway ships the batch to the
/// collector over OTLP/gRPC (`OTEL_EXPORTER_OTLP_PROTOCOL=grpc`) instead of
/// HTTP/protobuf. This is the suite's only gRPC-transport case — it guards the
/// `grpc-tonic` exporter wiring and the `resolve_otlp_protocol` `"grpc"` arm,
/// which the HTTP-pinned rest of these tests never touch. The captured tree is
/// transport-independent, hence the shared [`OPENAI_CHAT_EXPECTED_TREE`].
#[tokio::test]
async fn test_otel_exact_match_openai_chat_grpc() {
    run_otel_exact_match_with_protocol(
        ExactMatchCase {
            harness: Harness::Python,
            client_module: "openai_chat_simple",
            required_env_vars: &["OPENAI_API_KEY"],
            optional_env_vars: &[],
            gateway_subpath: "/v1/proxy/openai/v1",
            client_extra_env: &[],
            extra_masked_attributes: &[],
            config_toml: None,
            expected: OPENAI_CHAT_EXPECTED_TREE,
        },
        OtlpExport::Grpc,
    )
    .await;
}

/// Same shape as [`test_otel_exact_match_openai_chat`], but driven through
/// the `/v1/gateway/openai/v1/chat/completions` surface instead of the
/// `/v1/proxy/openai/...` passthrough. The gateway route is a SERVER-span
/// ingress just like the proxy route, so the captured tree must carry the
/// top-level SERVER span (kind, route synthesis, `url.path`) — this test
/// is the regression guard for the upstream OTel layer's
/// `proxy_otel_routes` list including the `/v1/gateway/{*path}` template
/// and for [`synthesize_route`] recognizing gateway paths. We pass the
/// direct-dispatch model token `openai::gpt-4o-mini` in the request body
/// so this works against the builtin defaults config without needing a
/// `[routing]` entry; `rewrite_body_model` strips the `openai::` prefix
/// before forwarding upstream, so the OpenAI API still sees
/// `model = "gpt-4o-mini"` and the CLIENT-span `gen_ai.*` attributes
/// match the proxy-route test verbatim.
#[tokio::test]
async fn test_otel_exact_match_gateway_openai_chat() {
    let expected = r#"{
  "resource_spans": [
    {
      "resource": {
        "attributes": {
          "service.name": "nanogateway-otel-e2e",
          "telemetry.sdk.language": "rust",
          "telemetry.sdk.name": "opentelemetry",
          "telemetry.sdk.version": "0.32.0"
        }
      },
      "scope_spans": [
        {
          "scope_name": "nanogateway",
          "scope_version": "",
          "spans": [
            {
              "name": "POST /v1/gateway/openai",
              "kind": "SPAN_KIND_SERVER",
              "status_code": "STATUS_CODE_OK",
              "attributes": {
                "busy_ns": "<REDACTED>",
                "code.file.path": "<REDACTED>",
                "code.line.number": "<REDACTED>",
                "code.module.name": "tensorzero_otel",
                "http.request.method": "POST",
                "http.response.status_code": 200,
                "http.route": "/v1/gateway/openai",
                "idle_ns": "<REDACTED>",
                "level": "INFO",
                "network.protocol.version": "1.1",
                "server.address": "127.0.0.1:<REDACTED>",
                "span.type": "web",
                "target": "tensorzero_otel",
                "thread.id": "<REDACTED>",
                "thread.name": "tokio-rt-worker",
                "url.path": "/v1/gateway/openai/v1/chat/completions",
                "url.scheme": "",
                "user_agent.original": "<REDACTED>"
              },
              "children": [
                {
                  "name": "chat",
                  "kind": "SPAN_KIND_CLIENT",
                  "status_code": "STATUS_CODE_OK",
                  "attributes": {
                    "busy_ns": "<REDACTED>",
                    "code.file.path": "<REDACTED>",
                    "code.line.number": "<REDACTED>",
                    "code.module.name": "nanogateway::upstream",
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
                    "http.response.status_code": 200,
                    "idle_ns": "<REDACTED>",
                    "level": "INFO",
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
    run_otel_exact_match(ExactMatchCase {
        harness: Harness::Python,
        client_module: "openai_chat_simple",
        required_env_vars: &["OPENAI_API_KEY"],
        optional_env_vars: &[],
        // Drive the gateway-route ingress, not the proxy-passthrough one.
        // The OpenAI SDK appends `/chat/completions` to its `base_url`, so
        // the final URL is `<gw>/v1/gateway/openai/v1/chat/completions` —
        // exactly the literal pattern registered in `GATEWAY_ROUTES` for
        // `SpecialRouteKind::OpenaiV1ChatCompletions`.
        gateway_subpath: "/v1/gateway/openai/v1",
        // Direct-dispatch token: the gateway parses `openai::gpt-4o-mini`
        // as `ModelRef::Direct { provider: "openai", model: "gpt-4o-mini" }`
        // (see `parse_model_token`), so we don't need a `[routing]` entry
        // in a custom config to exercise this path under the builtin
        // defaults. `rewrite_body_model` strips the `openai::` prefix
        // before forwarding upstream.
        client_extra_env: &[("NANOGATEWAY_MODEL", "openai::gpt-4o-mini")],
        extra_masked_attributes: &[],
        config_toml: None,
        expected,
    })
    .await;
}

#[tokio::test]
async fn test_otel_exact_match_openai_responses_image() {
    // The OpenAI SDK appends `/responses` to whatever `base_url` we hand
    // it, so we point it at `<gateway>/v1/proxy/openai/v1` — the builtin
    // `openai` provider routes `/v1/proxy/openai/v1/responses` to
    // `api.openai.com/v1/responses` with the resolved bearer token.
    //
    // The client (Python `openai_responses_image`) hits the Responses API
    // with the built-in `image_generation` hosted tool. The Responses
    // parser maps `image_generation_call` output items to
    // `GenAiPart::ServerToolCall` and preserves the raw item verbatim.
    // The variable bits of that payload (the per-call `ig_*` id, the
    // >900 KB base64 `result`, the model-rewritten `revised_prompt`, and
    // the assistant's natural-language follow-up text) are redacted
    // structurally via [`redact_output_messages_image_gen`] in
    // [`mask_attribute`] — so `gen_ai.output.messages` is asserted
    // exactly on the deterministic structure (parts ordering, item type
    // tags, status, action, output_format, quality, size, background,
    // finish_reason) while the variable fields collapse to `<REDACTED>`.
    // Token counters (`gen_ai.usage.{input,output,reasoning.output,
    // cache_read.input}_tokens`) still swing per call (image generation
    // is stochastic; even orchestration tokens vary), and
    // `gen_ai.response.model` carries a dated snapshot
    // (`gpt-4.1-mini-YYYY-MM-DD`) that drifts across model refreshes —
    // both are redacted via `extra_masked_attributes`.
    //
    // The request-side parser surfaces the `image_generation` tool as a
    // `GenAiToolDefinition::Generic { type, name, extra }` (synthesizing
    // `name = "image_generation"` since the wire schema has no `name`
    // field), preserving the operator-supplied knobs (`quality`, `size`,
    // `output_format`) verbatim under `extra`. That definition surfaces
    // here as the `gen_ai.tool.definitions` attribute and is asserted
    // exactly — it's the load-bearing signal that the parser learned
    // about the hosted tool rather than dropping it with an
    // `UnknownContentBlock`.
    //
    // What this test pins, then, is the structural shape: the route,
    // operation, provider, request model id, finish reason, the exact
    // user prompt under `gen_ai.input.messages`, the captured tool
    // definition, and the deterministic skeleton of
    // `gen_ai.output.messages` (the hosted-tool-call envelope plus its
    // configuration knobs). The ids/result/revised_prompt/follow-up text
    // and the variable usage counters are recorded-but-redacted because
    // the live image API gives us no determinism handle for those.
    let expected = r#"{
  "resource_spans": [
    {
      "resource": {
        "attributes": {
          "service.name": "nanogateway-otel-e2e",
          "telemetry.sdk.language": "rust",
          "telemetry.sdk.name": "opentelemetry",
          "telemetry.sdk.version": "0.32.0"
        }
      },
      "scope_spans": [
        {
          "scope_name": "nanogateway",
          "scope_version": "",
          "spans": [
            {
              "name": "POST /v1/proxy/openai",
              "kind": "SPAN_KIND_SERVER",
              "status_code": "STATUS_CODE_OK",
              "attributes": {
                "busy_ns": "<REDACTED>",
                "code.file.path": "<REDACTED>",
                "code.line.number": "<REDACTED>",
                "code.module.name": "tensorzero_otel",
                "http.request.method": "POST",
                "http.response.status_code": 200,
                "http.route": "/v1/proxy/openai",
                "idle_ns": "<REDACTED>",
                "level": "INFO",
                "network.protocol.version": "1.1",
                "server.address": "127.0.0.1:<REDACTED>",
                "span.type": "web",
                "target": "tensorzero_otel",
                "thread.id": "<REDACTED>",
                "thread.name": "tokio-rt-worker",
                "url.path": "/v1/proxy/openai/v1/responses",
                "url.scheme": "",
                "user_agent.original": "<REDACTED>"
              },
              "children": [
                {
                  "name": "chat",
                  "kind": "SPAN_KIND_CLIENT",
                  "status_code": "STATUS_CODE_OK",
                  "attributes": {
                    "busy_ns": "<REDACTED>",
                    "code.file.path": "<REDACTED>",
                    "code.line.number": "<REDACTED>",
                    "code.module.name": "nanogateway::upstream",
                    "gen_ai.input.messages": "[{\"role\":\"user\",\"parts\":[{\"type\":\"text\",\"content\":\"Generate a small image of a red circle on a white background.\"}]}]",
                    "gen_ai.operation.name": "chat",
                    "gen_ai.output.messages": "[{\"role\":\"assistant\",\"parts\":[{\"type\":\"server_tool_call\",\"id\":\"<REDACTED>\",\"name\":\"image_generation_call\",\"server_tool_call\":{\"id\":\"<REDACTED>\",\"type\":\"image_generation_call\",\"status\":\"completed\",\"action\":\"generate\",\"background\":\"opaque\",\"output_format\":\"webp\",\"quality\":\"low\",\"result\":\"<REDACTED>\",\"revised_prompt\":\"<REDACTED>\",\"size\":\"1024x1024\"}},{\"type\":\"text\",\"content\":\"<REDACTED>\"}],\"finish_reason\":\"stop\"}]",
                    "gen_ai.provider.name": "openai",
                    "gen_ai.request.model": "gpt-4.1-mini",
                    "gen_ai.response.finish_reasons": "[\"stop\"]",
                    "gen_ai.response.id": "<REDACTED>",
                    "gen_ai.response.model": "<REDACTED>",
                    "gen_ai.tool.definitions": "[{\"type\":\"image_generation\",\"name\":\"image_generation\",\"output_compression\":0,\"quality\":\"low\",\"size\":\"1024x1024\",\"output_format\":\"webp\"}]",
                    "gen_ai.usage.cache_read.input_tokens": "<REDACTED>",
                    "gen_ai.usage.input_tokens": "<REDACTED>",
                    "gen_ai.usage.output_tokens": "<REDACTED>",
                    "gen_ai.usage.reasoning.output_tokens": "<REDACTED>",
                    "http.request.method": "POST",
                    "http.response.status_code": 200,
                    "idle_ns": "<REDACTED>",
                    "level": "INFO",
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
    run_otel_exact_match(ExactMatchCase {
        harness: Harness::Python,
        client_module: "openai_responses_image",
        required_env_vars: &["OPENAI_API_KEY"],
        optional_env_vars: &[],
        gateway_subpath: "/v1/proxy/openai/v1",
        client_extra_env: &[],
        // See the comment above the expected tree: the base64 image result,
        // the response model snapshot, and every usage counter vary per
        // call, so we record-but-redact them. The user-visible structural
        // shape (route, operation, request model, finish reason, prompt,
        // unknown-tool warning) is asserted exactly.
        extra_masked_attributes: &[
            "gen_ai.response.model",
            "gen_ai.usage.cache_read.input_tokens",
            "gen_ai.usage.input_tokens",
            "gen_ai.usage.output_tokens",
            "gen_ai.usage.reasoning.output_tokens",
        ],
        config_toml: None,
        expected,
    })
    .await;
}

#[tokio::test]
async fn test_otel_exact_match_anthropic_messages() {
    // The Anthropic SDK appends `/v1/messages` to its `base_url`, so we
    // point it at `<gateway>/v1/proxy/anthropic` — the builtin `anthropic`
    // provider routes `/v1/proxy/anthropic/v1/messages` to
    // `api.anthropic.com/v1/messages` with the resolved `X-API-Key` header.
    let expected = r#"{
  "resource_spans": [
    {
      "resource": {
        "attributes": {
          "service.name": "nanogateway-otel-e2e",
          "telemetry.sdk.language": "rust",
          "telemetry.sdk.name": "opentelemetry",
          "telemetry.sdk.version": "0.32.0"
        }
      },
      "scope_spans": [
        {
          "scope_name": "nanogateway",
          "scope_version": "",
          "spans": [
            {
              "name": "POST /v1/proxy/anthropic",
              "kind": "SPAN_KIND_SERVER",
              "status_code": "STATUS_CODE_OK",
              "attributes": {
                "busy_ns": "<REDACTED>",
                "code.file.path": "<REDACTED>",
                "code.line.number": "<REDACTED>",
                "code.module.name": "tensorzero_otel",
                "http.request.method": "POST",
                "http.response.status_code": 200,
                "http.route": "/v1/proxy/anthropic",
                "idle_ns": "<REDACTED>",
                "level": "INFO",
                "network.protocol.version": "1.1",
                "server.address": "127.0.0.1:<REDACTED>",
                "span.type": "web",
                "target": "tensorzero_otel",
                "thread.id": "<REDACTED>",
                "thread.name": "tokio-rt-worker",
                "url.path": "/v1/proxy/anthropic/v1/messages",
                "url.scheme": "",
                "user_agent.original": "<REDACTED>"
              },
              "children": [
                {
                  "name": "chat",
                  "kind": "SPAN_KIND_CLIENT",
                  "status_code": "STATUS_CODE_OK",
                  "attributes": {
                    "busy_ns": "<REDACTED>",
                    "code.file.path": "<REDACTED>",
                    "code.line.number": "<REDACTED>",
                    "code.module.name": "nanogateway::upstream",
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
                    "http.response.status_code": 200,
                    "idle_ns": "<REDACTED>",
                    "level": "INFO",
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
    run_otel_exact_match(ExactMatchCase {
        harness: Harness::Python,
        client_module: "anthropic_messages_simple",
        required_env_vars: &["ANTHROPIC_API_KEY"],
        optional_env_vars: &[],
        gateway_subpath: "/v1/proxy/anthropic",
        client_extra_env: &[],
        extra_masked_attributes: &[],
        config_toml: None,
        expected,
    })
    .await;
}

/// Azure OSS / Foundry models inference — same wire format as OpenAI
/// Chat Completions but served from Foundry's `/models/chat/completions`
/// surface with body-based `model` selection. Targets the
/// `t0-dev-eastus2-resource` Foundry resource where Kimi-K2.5 is
/// deployed alongside the Claude deployment that the Anthropic surface of
/// the same `azure` provider uses; both surfaces share the per-resource
/// `AZURE_EAST2_API_KEY`, distinct from the `t0-azure-openai-east`
/// resource that hosts the Azure OpenAI deployment above.
///
/// The expected span tree below was captured against the live Foundry
/// deployment. `output_tokens` is masked (see `extra_masked_attributes`):
/// Kimi-K2.5 is a reasoning model whose hidden reasoning tokens make
/// `completion_tokens` vary run-to-run, and this request hits a live
/// upstream call whenever the provider-proxy cache doesn't already hold
/// it (see the note at `extra_masked_attributes` for why it often
/// didn't).
#[tokio::test]
async fn test_otel_exact_match_azure_oss_chat() {
    fn required_env(name: &str) -> String {
        let val = std::env::var(name).unwrap_or_else(|_| {
            panic!("{name} must be set for the Azure OSS otel exact-match test")
        });
        assert!(
            !val.is_empty(),
            "{name} must be non-empty for the Azure OSS otel exact-match test",
        );
        val
    }
    let _api_key = required_env("AZURE_EAST2_API_KEY");

    // Foundry resource + model id. Hardcoded rather than env-driven
    // because they're part of the test's deployment contract —
    // Kimi-K2.5 lives only on this resource (same one the `azure`
    // provider's Anthropic/Claude deployment uses), so the test isn't
    // meant to work across tenants (unlike the OpenAI-on-Foundry surface,
    // whose resource/deployment names are read from env per-tenant).
    const HOSTNAME: &str = "t0-dev-eastus2-resource.services.ai.azure.com";
    const MODEL: &str = "Kimi-K2.5";

    let config = format!(
        r#"
        [providers.azure]
        hostname = "{HOSTNAME}"
        credentials = [{{ type = "header", header = "api-key", source = "env::AZURE_EAST2_API_KEY" }}]
        special_routes = [
            {{ type = "openai_v1_chat_completions", route = "/models/chat/completions" }},
        ]
    "#
    );

    // Captured against the live Foundry `t0-dev-eastus2-resource`
    // Kimi-K2.5 deployment. When the provider-proxy cache holds this
    // request the recorded response replays verbatim; on a cache miss
    // the call goes live and `output_tokens` varies (Kimi folds hidden
    // reasoning tokens into `completion_tokens`), which is why that
    // field is masked below.
    //
    // `__HOSTNAME__` / `__MODEL__` are interpolated from the consts
    // above so a hostname or model-id repoint only requires updating
    // them once. `gen_ai.response.model` is identical to the request
    // model here (Foundry doesn't surface a separate snapshot id for
    // Kimi like Azure OpenAI does for `gpt-5-mini`).
    let expected = r#"{
  "resource_spans": [
    {
      "resource": {
        "attributes": {
          "service.name": "nanogateway-otel-e2e",
          "telemetry.sdk.language": "rust",
          "telemetry.sdk.name": "opentelemetry",
          "telemetry.sdk.version": "0.32.0"
        }
      },
      "scope_spans": [
        {
          "scope_name": "nanogateway",
          "scope_version": "",
          "spans": [
            {
              "name": "POST /v1/proxy/azure",
              "kind": "SPAN_KIND_SERVER",
              "status_code": "STATUS_CODE_OK",
              "attributes": {
                "busy_ns": "<REDACTED>",
                "code.file.path": "<REDACTED>",
                "code.line.number": "<REDACTED>",
                "code.module.name": "tensorzero_otel",
                "http.request.method": "POST",
                "http.response.status_code": 200,
                "http.route": "/v1/proxy/azure",
                "idle_ns": "<REDACTED>",
                "level": "INFO",
                "network.protocol.version": "1.1",
                "server.address": "127.0.0.1:<REDACTED>",
                "span.type": "web",
                "target": "tensorzero_otel",
                "thread.id": "<REDACTED>",
                "thread.name": "tokio-rt-worker",
                "url.path": "/v1/proxy/azure/models/chat/completions",
                "url.query": "api-version=2024-05-01-preview",
                "url.scheme": "",
                "user_agent.original": "<REDACTED>"
              },
              "children": [
                {
                  "name": "chat",
                  "kind": "SPAN_KIND_CLIENT",
                  "status_code": "STATUS_CODE_OK",
                  "attributes": {
                    "busy_ns": "<REDACTED>",
                    "code.file.path": "<REDACTED>",
                    "code.line.number": "<REDACTED>",
                    "code.module.name": "nanogateway::upstream",
                    "gen_ai.input.messages": "[{\"role\":\"user\",\"parts\":[{\"type\":\"text\",\"content\":\"Please respond with only the word 'Hello'.\"}]}]",
                    "gen_ai.operation.name": "chat",
                    "gen_ai.output.messages": "[{\"role\":\"assistant\",\"parts\":[{\"type\":\"text\",\"content\":\"Hello\"}],\"finish_reason\":\"stop\"}]",
                    "gen_ai.provider.name": "azure.ai.inference",
                    "gen_ai.request.max_tokens": 1024,
                    "gen_ai.request.model": "__MODEL__",
                    "gen_ai.request.temperature": 0.0,
                    "gen_ai.response.finish_reasons": "[\"stop\"]",
                    "gen_ai.response.id": "<REDACTED>",
                    "gen_ai.response.model": "__MODEL__",
                    "gen_ai.usage.cache_read.input_tokens": "<REDACTED>",
                    "gen_ai.usage.input_tokens": 17,
                    "gen_ai.usage.output_tokens": "<REDACTED>",
                    "http.request.method": "POST",
                    "http.response.status_code": 200,
                    "idle_ns": "<REDACTED>",
                    "level": "INFO",
                    "server.address": "__HOSTNAME__",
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
}"#
    .replace("__HOSTNAME__", HOSTNAME)
    .replace("__MODEL__", MODEL);
    run_otel_exact_match(ExactMatchCase {
        harness: Harness::Python,
        client_module: "azure_oss_chat_simple",
        required_env_vars: &["AZURE_EAST2_API_KEY"],
        optional_env_vars: &[],
        // The Python smoke wraps `cfg.base_url` with `/models` before
        // handing it to the OpenAI SDK, which then appends
        // `/chat/completions`, so anchor the subpath at the bare
        // `/v1/proxy/azure` provider root.
        gateway_subpath: "/v1/proxy/azure",
        client_extra_env: &[],
        // This request was never seeded into the provider-proxy cache, so
        // every CI run goes live (CI logs show `Cache miss ... file_mtime
        // =None` for this request hash): cache uploads run only on
        // merge_group/daily jobs and only on `success()`, so the flaky
        // assertion failed the very runs that would have recorded it — a
        // self-perpetuating miss. Two usage fields are therefore
        // nondeterministic across those live calls and are masked:
        //   - `output_tokens`: Kimi-K2.5 is a reasoning model, so
        //     `completion_tokens` fold in a variable number of hidden
        //     reasoning tokens (observed 94 vs 108) even at
        //     `temperature = 0`.
        //   - `cache_read.input_tokens`: reflects Foundry's server-side
        //     prompt-cache warmth, which varies run-to-run (observed 2 vs
        //     15) independent of our request.
        // Masking them lets the merge_group/daily run reach `success()` and
        // seed the cache, and keeps the always-live daily refresh
        // (`use_provider_proxy_cache: false`) green. `input_tokens` (fixed
        // prompt) and the visible "Hello" output stay asserted exactly.
        // Mirrors the `openai_audio` exact-match test.
        extra_masked_attributes: &[
            "gen_ai.usage.output_tokens",
            "gen_ai.usage.cache_read.input_tokens",
        ],
        config_toml: Some(&config),
        expected: &expected,
    })
    .await;
}

/// Azure Anthropic (Microsoft Foundry) Messages — native Anthropic wire
/// format served from Foundry's `/anthropic/v1/messages` surface, behind
/// an `x-api-key` header. Targets the `t0-dev-eastus2-resource` Foundry
/// resource where Claude is deployed alongside Kimi-K2.5 (the OSS surface
/// of the same `azure` provider); both surfaces share the per-resource
/// `AZURE_EAST2_API_KEY`, distinct from the `t0-azure-openai-east`
/// resource that hosts the Azure OpenAI deployment.
///
/// The expected span tree below was captured against the live Foundry
/// Claude deployment and is pinned by the provider-proxy cache.
#[tokio::test]
async fn test_otel_exact_match_azure_anthropic_messages() {
    fn required_env(name: &str) -> String {
        let val = std::env::var(name).unwrap_or_else(|_| {
            panic!("{name} must be set for the Azure Anthropic otel exact-match test")
        });
        assert!(
            !val.is_empty(),
            "{name} must be non-empty for the Azure Anthropic otel exact-match test",
        );
        val
    }
    let _api_key = required_env("AZURE_EAST2_API_KEY");

    // Foundry resource + model id. Hardcoded rather than env-driven
    // because they're part of the test's deployment contract — the
    // Anthropic deployment lives only on this resource, so the test
    // isn't meant to work across tenants (unlike the OpenAI-on-Foundry
    // surface, whose resource/deployment names are read from env per-tenant).
    const HOSTNAME: &str = "t0-dev-eastus2-resource.services.ai.azure.com";
    const MODEL: &str = "claude-haiku-4-5";

    let config = format!(
        r#"
        [providers.azure]
        hostname = "{HOSTNAME}"
        credentials = [{{ type = "header", header = "x-api-key", source = "env::AZURE_EAST2_API_KEY" }}]
        special_routes = [
            {{ type = "anthropic_v1_messages", route = "/anthropic/v1/messages" }},
        ]
    "#
    );

    // Captured against the live Foundry `t0-dev-eastus2-resource` Claude
    // deployment; the response is stable across reruns because the
    // provider-proxy caches it (4-token reply to "Please respond with
    // only the word 'Hello'.").
    //
    // `__HOSTNAME__` / `__MODEL__` are interpolated from the consts
    // above so a hostname or model-id repoint only requires updating
    // them once. `gen_ai.response.model` (the underlying snapshot
    // Foundry returns) stays pinned to the specific Anthropic snapshot
    // — change here if Foundry starts serving a newer claude-haiku-4-5
    // snapshot.
    let expected = r#"{
  "resource_spans": [
    {
      "resource": {
        "attributes": {
          "service.name": "nanogateway-otel-e2e",
          "telemetry.sdk.language": "rust",
          "telemetry.sdk.name": "opentelemetry",
          "telemetry.sdk.version": "0.32.0"
        }
      },
      "scope_spans": [
        {
          "scope_name": "nanogateway",
          "scope_version": "",
          "spans": [
            {
              "name": "POST /v1/proxy/azure",
              "kind": "SPAN_KIND_SERVER",
              "status_code": "STATUS_CODE_OK",
              "attributes": {
                "busy_ns": "<REDACTED>",
                "code.file.path": "<REDACTED>",
                "code.line.number": "<REDACTED>",
                "code.module.name": "tensorzero_otel",
                "http.request.method": "POST",
                "http.response.status_code": 200,
                "http.route": "/v1/proxy/azure",
                "idle_ns": "<REDACTED>",
                "level": "INFO",
                "network.protocol.version": "1.1",
                "server.address": "127.0.0.1:<REDACTED>",
                "span.type": "web",
                "target": "tensorzero_otel",
                "thread.id": "<REDACTED>",
                "thread.name": "tokio-rt-worker",
                "url.path": "/v1/proxy/azure/anthropic/v1/messages",
                "url.scheme": "",
                "user_agent.original": "<REDACTED>"
              },
              "children": [
                {
                  "name": "chat",
                  "kind": "SPAN_KIND_CLIENT",
                  "status_code": "STATUS_CODE_OK",
                  "attributes": {
                    "busy_ns": "<REDACTED>",
                    "code.file.path": "<REDACTED>",
                    "code.line.number": "<REDACTED>",
                    "code.module.name": "nanogateway::upstream",
                    "gen_ai.input.messages": "[{\"role\":\"user\",\"parts\":[{\"type\":\"text\",\"content\":\"Please respond with only the word 'Hello'.\"}]}]",
                    "gen_ai.operation.name": "chat",
                    "gen_ai.output.messages": "[{\"role\":\"assistant\",\"parts\":[{\"type\":\"text\",\"content\":\"Hello\"}],\"finish_reason\":\"stop\"}]",
                    "gen_ai.provider.name": "azure.ai.inference",
                    "gen_ai.request.max_tokens": 64,
                    "gen_ai.request.model": "__MODEL__",
                    "gen_ai.response.finish_reasons": "[\"stop\"]",
                    "gen_ai.response.id": "<REDACTED>",
                    "gen_ai.response.model": "claude-haiku-4-5-20251001",
                    "gen_ai.usage.cache_creation.input_tokens": 0,
                    "gen_ai.usage.cache_read.input_tokens": 0,
                    "gen_ai.usage.input_tokens": 17,
                    "gen_ai.usage.output_tokens": 4,
                    "http.request.method": "POST",
                    "http.response.status_code": 200,
                    "idle_ns": "<REDACTED>",
                    "level": "INFO",
                    "server.address": "__HOSTNAME__",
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
}"#
    .replace("__HOSTNAME__", HOSTNAME)
    .replace("__MODEL__", MODEL);
    run_otel_exact_match(ExactMatchCase {
        harness: Harness::Python,
        client_module: "azure_anthropic_messages_simple",
        required_env_vars: &["AZURE_EAST2_API_KEY"],
        optional_env_vars: &[],
        // The Anthropic SDK appends `/v1/messages` to its `base_url`, so
        // anchor the subpath at the provider's `/anthropic` root under
        // `/v1/proxy/`.
        gateway_subpath: "/v1/proxy/azure/anthropic",
        client_extra_env: &[],
        extra_masked_attributes: &[],
        config_toml: Some(&config),
        expected: &expected,
    })
    .await;
}

/// Azure OpenAI Chat Completions on Foundry — same wire format as OpenAI,
/// configured as the OpenAI surface of the unified `azure` provider so it
/// resolves to `gen_ai.provider.name = "azure.ai.inference"` (same Foundry
/// inference endpoint as the OSS and Anthropic surfaces). The resource
/// hostname / deployment name vary per tenant, so the test reads them from
/// the environment and synthesizes a config rather than relying on a
/// builtin provider:
///
/// - `AZURE_AI_FOUNDRY_API_KEY`    — api-key forwarded for credential resolution
/// - `AZURE_AI_FOUNDRY_HOSTNAME`   — per-tenant Foundry resource host
/// - `AZURE_AI_FOUNDRY_DEPLOYMENT` — deployment name (= SDK `model` param)
///
/// Targets Azure's v1 OpenAI surface — no `api-version` query parameter,
/// `/openai/v1/chat/completions` path. All three vars are required; the
/// test panics with a clear message when any is missing so the failure
/// mode is obvious in CI logs. Wiring the caching MITM proxy to a fixture
/// Azure deployment is a follow-up.
#[tokio::test]
async fn test_otel_exact_match_azure_openai_chat() {
    fn required_env(name: &str) -> String {
        let val = std::env::var(name).unwrap_or_else(|_| {
            panic!("{name} must be set for the Azure OpenAI otel exact-match test")
        });
        assert!(
            !val.is_empty(),
            "{name} must be non-empty for the Azure OpenAI otel exact-match test",
        );
        val
    }
    // Hostname / deployment go into the synthesized TOML and the Python
    // env respectively, so we read them here. The api-key is forwarded
    // into the gateway subprocess by the harness via `required_env_vars`
    // (which also panics up front when unset).
    let hostname = required_env("AZURE_AI_FOUNDRY_HOSTNAME");
    let deployment = required_env("AZURE_AI_FOUNDRY_DEPLOYMENT");

    // Inline provider config. The OpenAI Python SDK's v1 base_url for
    // Azure is `<endpoint>/openai/v1/`, so the gateway sees
    // `/openai/v1/chat/completions` — match that with a literal
    // special-route and route it through the OpenAI chat-completions
    // parser (Azure's wire format is byte-identical). The route must
    // be literal: body-based parsers like `openai_v1_chat_completions`
    // pull the model out of the JSON body, so there's no URL slice
    // for a regex capture to substitute. The OpenAI v1 surface is one
    // of the Foundry inference endpoint's surfaces, so it's configured
    // under the unified `azure` provider key and resolves to
    // `gen_ai.provider.name = "azure.ai.inference"` like the OSS and
    // Anthropic surfaces — this test guards that mapping.
    let config = format!(
        r#"
        [providers.azure]
        hostname = "{hostname}"
        credentials = [{{ type = "header", header = "api-key", source = "env::AZURE_AI_FOUNDRY_API_KEY" }}]
        special_routes = [
            {{ type = "openai_v1_chat_completions", route = "/openai/v1/chat/completions" }},
        ]
        "#,
    );

    // gpt-5-mini is a reasoning model: with `max_completion_tokens=64`
    // and a tiny prompt the model spends every output token reasoning,
    // so the visible assistant content is empty and `finish_reason` is
    // `"length"`. That's stable across reruns because the provider-proxy
    // caches the response.
    //
    // `__HOSTNAME__` / `__DEPLOYMENT__` are interpolated from the env
    // vars so the assertion isn't tied to one Azure tenant's resource
    // name or deployment alias. `gen_ai.response.model` (the underlying
    // snapshot Azure returns) is still pinned to whatever this
    // deployment's backing model is — change here if the CI deployment
    // is repointed at a different model.
    let expected = r#"{
  "resource_spans": [
    {
      "resource": {
        "attributes": {
          "service.name": "nanogateway-otel-e2e",
          "telemetry.sdk.language": "rust",
          "telemetry.sdk.name": "opentelemetry",
          "telemetry.sdk.version": "0.32.0"
        }
      },
      "scope_spans": [
        {
          "scope_name": "nanogateway",
          "scope_version": "",
          "spans": [
            {
              "name": "POST /v1/proxy/azure",
              "kind": "SPAN_KIND_SERVER",
              "status_code": "STATUS_CODE_OK",
              "attributes": {
                "busy_ns": "<REDACTED>",
                "code.file.path": "<REDACTED>",
                "code.line.number": "<REDACTED>",
                "code.module.name": "tensorzero_otel",
                "http.request.method": "POST",
                "http.response.status_code": 200,
                "http.route": "/v1/proxy/azure",
                "idle_ns": "<REDACTED>",
                "level": "INFO",
                "network.protocol.version": "1.1",
                "server.address": "127.0.0.1:<REDACTED>",
                "span.type": "web",
                "target": "tensorzero_otel",
                "thread.id": "<REDACTED>",
                "thread.name": "tokio-rt-worker",
                "url.path": "/v1/proxy/azure/openai/v1/chat/completions",
                "url.scheme": "",
                "user_agent.original": "<REDACTED>"
              },
              "children": [
                {
                  "name": "chat",
                  "kind": "SPAN_KIND_CLIENT",
                  "status_code": "STATUS_CODE_OK",
                  "attributes": {
                    "busy_ns": "<REDACTED>",
                    "code.file.path": "<REDACTED>",
                    "code.line.number": "<REDACTED>",
                    "code.module.name": "nanogateway::upstream",
                    "gen_ai.input.messages": "[{\"role\":\"user\",\"parts\":[{\"type\":\"text\",\"content\":\"Hello from the exact-match test.\"}]}]",
                    "gen_ai.operation.name": "chat",
                    "gen_ai.output.messages": "[{\"role\":\"assistant\",\"parts\":[{\"type\":\"text\",\"content\":\"\"}],\"finish_reason\":\"length\"}]",
                    "gen_ai.provider.name": "azure.ai.inference",
                    "gen_ai.request.max_tokens": 64,
                    "gen_ai.request.model": "__DEPLOYMENT__",
                    "gen_ai.response.finish_reasons": "[\"length\"]",
                    "gen_ai.response.id": "<REDACTED>",
                    "gen_ai.response.model": "gpt-5-mini-2025-08-07",
                    "gen_ai.usage.cache_read.input_tokens": 0,
                    "gen_ai.usage.input_tokens": 13,
                    "gen_ai.usage.output_tokens": 64,
                    "gen_ai.usage.reasoning.output_tokens": 64,
                    "http.request.method": "POST",
                    "http.response.status_code": 200,
                    "idle_ns": "<REDACTED>",
                    "level": "INFO",
                    "server.address": "__HOSTNAME__",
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
}"#
    .replace("__HOSTNAME__", &hostname)
    .replace("__DEPLOYMENT__", &deployment);
    run_otel_exact_match(ExactMatchCase {
        harness: Harness::Python,
        client_module: "azure_openai_chat_simple",
        required_env_vars: &["AZURE_AI_FOUNDRY_API_KEY"],
        optional_env_vars: &[],
        // The plain OpenAI client (v1 Azure surface) appends
        // `chat/completions` to its base URL, so anchor the subpath at
        // the provider's `/openai/v1` root under `/v1/proxy/`.
        gateway_subpath: "/v1/proxy/azure/openai/v1",
        // The deployment name is per-tenant, so pass it as the SDK
        // `model` via the runner's `NANOGATEWAY_MODEL` env var rather
        // than baking a `DEFAULT_MODEL` into the Python client.
        client_extra_env: &[("NANOGATEWAY_MODEL", deployment.as_str())],
        extra_masked_attributes: &[],
        config_toml: Some(&config),
        expected: &expected,
    })
    .await;
}

#[tokio::test]
async fn test_otel_exact_match_aws_bedrock_converse() {
    // boto3's `bedrock-runtime` client appends `/model/<modelId>/converse`
    // to its `endpoint_url`, so we point it at `<gateway>/v1/proxy/aws_bedrock`
    // — the builtin `aws_bedrock` provider routes
    // `/v1/proxy/aws_bedrock/model/<modelId>/converse` to
    // `bedrock-runtime.<region>.amazonaws.com/model/<modelId>/converse`,
    // re-signing with the gateway's resolved AWS credentials.
    //
    // boto3 SigV4-signs the request with the inline fake creds + the
    // inline `us-east-1` region; the gateway parses the region out of
    // the `Authorization` header (the signature is discarded, since the
    // gateway re-signs with its own creds), so this script needs no real
    // AWS creds — the gateway subprocess does.
    //
    // The modelId is the same Claude Haiku snapshot used by the
    // Anthropic test (`claude-haiku-4-5-20251001`), routed through
    // Bedrock's `global.anthropic.*-v1:0` alias. boto3 URL-encodes `:`
    // as `%3A` in the path component, so `url.path` and
    // `gen_ai.request.model` carry the encoded form.
    let expected = r#"{
  "resource_spans": [
    {
      "resource": {
        "attributes": {
          "service.name": "nanogateway-otel-e2e",
          "telemetry.sdk.language": "rust",
          "telemetry.sdk.name": "opentelemetry",
          "telemetry.sdk.version": "0.32.0"
        }
      },
      "scope_spans": [
        {
          "scope_name": "nanogateway",
          "scope_version": "",
          "spans": [
            {
              "name": "POST /v1/proxy/aws_bedrock",
              "kind": "SPAN_KIND_SERVER",
              "status_code": "STATUS_CODE_OK",
              "attributes": {
                "busy_ns": "<REDACTED>",
                "code.file.path": "<REDACTED>",
                "code.line.number": "<REDACTED>",
                "code.module.name": "tensorzero_otel",
                "http.request.method": "POST",
                "http.response.status_code": 200,
                "http.route": "/v1/proxy/aws_bedrock",
                "idle_ns": "<REDACTED>",
                "level": "INFO",
                "network.protocol.version": "1.1",
                "server.address": "127.0.0.1:<REDACTED>",
                "span.type": "web",
                "target": "tensorzero_otel",
                "thread.id": "<REDACTED>",
                "thread.name": "tokio-rt-worker",
                "url.path": "/v1/proxy/aws_bedrock/model/global.anthropic.claude-haiku-4-5-20251001-v1%3A0/converse",
                "url.scheme": "",
                "user_agent.original": "<REDACTED>"
              },
              "children": [
                {
                  "name": "chat global.anthropic.claude-haiku-4-5-20251001-v1%3A0",
                  "kind": "SPAN_KIND_CLIENT",
                  "status_code": "STATUS_CODE_OK",
                  "attributes": {
                    "busy_ns": "<REDACTED>",
                    "code.file.path": "<REDACTED>",
                    "code.line.number": "<REDACTED>",
                    "code.module.name": "nanogateway::upstream",
                    "gen_ai.input.messages": "[{\"role\":\"user\",\"parts\":[{\"type\":\"text\",\"content\":\"Please respond with only the word 'Hello'.\"}]}]",
                    "gen_ai.operation.name": "chat",
                    "gen_ai.output.messages": "[{\"role\":\"assistant\",\"parts\":[{\"type\":\"text\",\"content\":\"Hello\"}],\"finish_reason\":\"stop\"}]",
                    "gen_ai.provider.name": "aws.bedrock",
                    "gen_ai.request.max_tokens": 64,
                    "gen_ai.request.model": "global.anthropic.claude-haiku-4-5-20251001-v1%3A0",
                    "gen_ai.request.temperature": 0.0,
                    "gen_ai.response.finish_reasons": "[\"stop\"]",
                    "gen_ai.usage.cache_creation.input_tokens": 0,
                    "gen_ai.usage.cache_read.input_tokens": 0,
                    "gen_ai.usage.input_tokens": 17,
                    "gen_ai.usage.output_tokens": 4,
                    "http.request.method": "POST",
                    "http.response.status_code": 200,
                    "idle_ns": "<REDACTED>",
                    "level": "INFO",
                    "server.address": "bedrock-runtime.us-east-1.amazonaws.com",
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
    run_otel_exact_match(ExactMatchCase {
        harness: Harness::Python,
        client_module: "aws_bedrock_converse_simple",
        // AWS creds resolve through several sources (env vars, profile,
        // IMDS) — `required_env_vars` would panic if the caller is using
        // a profile or instance role instead of static keys. The Rust
        // `aws_bedrock` e2e tests use the same forward-if-present
        // pattern (`AWS_ENV_VARS`).
        required_env_vars: &[],
        optional_env_vars: &[
            "AWS_ACCESS_KEY_ID",
            "AWS_CREDENTIAL_EXPIRATION",
            "AWS_PROFILE",
            "AWS_REGION",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
            // HOME is needed so the AWS SDK in the gateway can find
            // `~/.aws/credentials`.
            "HOME",
        ],
        gateway_subpath: "/v1/proxy/aws_bedrock",
        client_extra_env: &[],
        extra_masked_attributes: &[],
        config_toml: None,
        expected,
    })
    .await;
}

/// Bedrock `ConverseStream` end-to-end span-tree assertion. Drives the
/// same Python client (`aws_bedrock_converse_simple.send_streaming`)
/// against live Bedrock, with `NANOGATEWAY_STREAM=1` flipping the
/// harness from `send_request` → `send_streaming`. boto3's
/// `converse_stream` POSTs to `/model/<modelId>/converse-stream`, the
/// gateway's `aws_bedrock` provider routes it to
/// `bedrock-runtime.<region>.amazonaws.com`, and the response body is
/// `application/vnd.amazon.eventstream` binary frames that the
/// streaming parser aggregates into `gen_ai.output.messages` + usage.
///
/// The expected attributes mirror the non-streaming `..._converse`
/// variant — same model + prompt + temperature pin the output, same
/// per-attribute redactions — modulo the route suffix (`-stream`) and
/// `gen_ai.request.model`, which carries the streaming endpoint. The
/// `:` in the model id is URL-encoded as `%3A` by boto3's path
/// builder, same as the non-streaming variant.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_otel_exact_match_aws_bedrock_converse_stream() {
    let expected = r#"{
  "resource_spans": [
    {
      "resource": {
        "attributes": {
          "service.name": "nanogateway-otel-e2e",
          "telemetry.sdk.language": "rust",
          "telemetry.sdk.name": "opentelemetry",
          "telemetry.sdk.version": "0.32.0"
        }
      },
      "scope_spans": [
        {
          "scope_name": "nanogateway",
          "scope_version": "",
          "spans": [
            {
              "name": "POST /v1/proxy/aws_bedrock",
              "kind": "SPAN_KIND_SERVER",
              "status_code": "STATUS_CODE_OK",
              "attributes": {
                "busy_ns": "<REDACTED>",
                "code.file.path": "<REDACTED>",
                "code.line.number": "<REDACTED>",
                "code.module.name": "tensorzero_otel",
                "http.request.method": "POST",
                "http.response.status_code": 200,
                "http.route": "/v1/proxy/aws_bedrock",
                "idle_ns": "<REDACTED>",
                "level": "INFO",
                "network.protocol.version": "1.1",
                "server.address": "127.0.0.1:<REDACTED>",
                "span.type": "web",
                "target": "tensorzero_otel",
                "thread.id": "<REDACTED>",
                "thread.name": "tokio-rt-worker",
                "url.path": "/v1/proxy/aws_bedrock/model/global.anthropic.claude-haiku-4-5-20251001-v1%3A0/converse-stream",
                "url.scheme": "",
                "user_agent.original": "<REDACTED>"
              },
              "children": [
                {
                  "name": "chat global.anthropic.claude-haiku-4-5-20251001-v1%3A0",
                  "kind": "SPAN_KIND_CLIENT",
                  "status_code": "STATUS_CODE_OK",
                  "attributes": {
                    "busy_ns": "<REDACTED>",
                    "code.file.path": "<REDACTED>",
                    "code.line.number": "<REDACTED>",
                    "code.module.name": "nanogateway::upstream",
                    "gen_ai.input.messages": "[{\"role\":\"user\",\"parts\":[{\"type\":\"text\",\"content\":\"Please respond with only the word 'Hello'.\"}]}]",
                    "gen_ai.operation.name": "chat",
                    "gen_ai.output.messages": "[{\"role\":\"assistant\",\"parts\":[{\"type\":\"text\",\"content\":\"Hello\"}],\"finish_reason\":\"stop\"}]",
                    "gen_ai.provider.name": "aws.bedrock",
                    "gen_ai.request.max_tokens": 64,
                    "gen_ai.request.model": "global.anthropic.claude-haiku-4-5-20251001-v1%3A0",
                    "gen_ai.request.temperature": 0.0,
                    "gen_ai.response.finish_reasons": "[\"stop\"]",
                    "gen_ai.usage.input_tokens": 17,
                    "gen_ai.usage.output_tokens": 4,
                    "http.request.method": "POST",
                    "http.response.status_code": 200,
                    "idle_ns": "<REDACTED>",
                    "level": "INFO",
                    "server.address": "bedrock-runtime.us-east-1.amazonaws.com",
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
    // Unlike the non-streaming variant, `ConverseStream`'s
    // `metadata.usage` for this prompt doesn't include
    // `cacheReadInputTokens` / `cacheWriteInputTokens` at all, so
    // those fields stay `None` on the parsed `BedrockUsage` and the
    // span omits `gen_ai.usage.cache_{read,creation}.input_tokens`
    // rather than carrying explicit zeros (as the non-streaming
    // `Converse` span does). The two payloads differ in shape, not
    // just values.
    run_otel_exact_match(ExactMatchCase {
        harness: Harness::Python,
        client_module: "aws_bedrock_converse_simple",
        required_env_vars: &[],
        optional_env_vars: &[
            "AWS_ACCESS_KEY_ID",
            "AWS_CREDENTIAL_EXPIRATION",
            "AWS_PROFILE",
            "AWS_REGION",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
            "HOME",
        ],
        gateway_subpath: "/v1/proxy/aws_bedrock",
        // Flip the Python runner from `send_request` to `send_streaming`,
        // which calls boto3's `converse_stream` and consumes the
        // `application/vnd.amazon.eventstream` frames.
        client_extra_env: &[("NANOGATEWAY_STREAM", "1")],
        extra_masked_attributes: &[],
        config_toml: None,
        expected,
    })
    .await;
}

/// AWS Bedrock **mantle** end-to-end span-tree assertion for the
/// OpenAI-on-AWS surface: `gpt-oss` driven through Bedrock's
/// `bedrock-mantle` endpoint via the OpenAI **Responses API**.
///
/// Unlike the `bedrock-runtime` Converse tests (which derive
/// `bedrock-runtime.<region>.amazonaws.com` from the inbound SigV4
/// region), the mantle endpoint lives on a hardcoded regional host —
/// `bedrock-mantle.us-east-1.api.aws` (note `.api.aws`, not
/// `.amazonaws.com`) — and authenticates with a Bedrock **API key**
/// (`bearer`), not SigV4. So this test plumbs an inline config that
/// overrides the builtin `aws_bedrock` provider with the mantle host, a
/// bearer credential resolved from `AWS_MANTLE_API_KEY`, and a single
/// `openai_v1_responses` route. Because the credential is `bearer` (not
/// `aws`), there's no `{subdomain}.{region}` host rewriting — the
/// hardcoded host forwards verbatim, so `server.address` is exactly
/// `bedrock-mantle.us-east-1.api.aws`. The provider key stays
/// `aws_bedrock`, so `gen_ai.provider.name` resolves to `aws.bedrock`.
///
/// The OpenAI Python SDK appends `/responses` to its `base_url`, so we
/// anchor the subpath at `/v1/proxy/aws_bedrock/v1`; the gateway sees
/// `/v1/proxy/aws_bedrock/v1/responses` and matches the `/v1/responses`
/// route.
///
/// NOTE: `gpt-oss` is a reasoning model whose `gen_ai.output.messages`
/// (chain-of-thought + final text) and usage counters drift run-to-run
/// even at `temperature=0` — the same nondeterminism that pushed
/// `together_chat_simple` off gpt-oss onto a non-reasoning model. Mantle's
/// OpenAI surface is gpt-oss-only, so there's no non-reasoning escape
/// here; instead we apply the same `temperature=0` + redact-the-drift
/// strategy and blank the output + usage counters + response model/id via
/// `extra_masked_attributes`. The rest of the shape (route, operation,
/// request model, temperature, prompt, host, `cache_read.input_tokens = 0`)
/// is asserted exactly.
#[tokio::test]
async fn test_otel_exact_match_aws_bedrock_mantle_openai_responses() {
    let config = r#"
        [providers.aws_bedrock]
        hostname = "bedrock-mantle.us-east-1.api.aws"
        credentials = [{ type = "bearer", source = "env::AWS_MANTLE_API_KEY" }]
        special_routes = [
            { type = "openai_v1_responses", route = "/v1/responses" },
        ]
        "#;
    let expected = r#"{
  "resource_spans": [
    {
      "resource": {
        "attributes": {
          "service.name": "nanogateway-otel-e2e",
          "telemetry.sdk.language": "rust",
          "telemetry.sdk.name": "opentelemetry",
          "telemetry.sdk.version": "0.32.0"
        }
      },
      "scope_spans": [
        {
          "scope_name": "nanogateway",
          "scope_version": "",
          "spans": [
            {
              "name": "POST /v1/proxy/aws_bedrock",
              "kind": "SPAN_KIND_SERVER",
              "status_code": "STATUS_CODE_OK",
              "attributes": {
                "busy_ns": "<REDACTED>",
                "code.file.path": "<REDACTED>",
                "code.line.number": "<REDACTED>",
                "code.module.name": "tensorzero_otel",
                "http.request.method": "POST",
                "http.response.status_code": 200,
                "http.route": "/v1/proxy/aws_bedrock",
                "idle_ns": "<REDACTED>",
                "level": "INFO",
                "network.protocol.version": "1.1",
                "server.address": "127.0.0.1:<REDACTED>",
                "span.type": "web",
                "target": "tensorzero_otel",
                "thread.id": "<REDACTED>",
                "thread.name": "tokio-rt-worker",
                "url.path": "/v1/proxy/aws_bedrock/v1/responses",
                "url.scheme": "",
                "user_agent.original": "<REDACTED>"
              },
              "children": [
                {
                  "name": "chat",
                  "kind": "SPAN_KIND_CLIENT",
                  "status_code": "STATUS_CODE_OK",
                  "attributes": {
                    "busy_ns": "<REDACTED>",
                    "code.file.path": "<REDACTED>",
                    "code.line.number": "<REDACTED>",
                    "code.module.name": "nanogateway::upstream",
                    "gen_ai.input.messages": "[{\"role\":\"user\",\"parts\":[{\"type\":\"text\",\"content\":\"Please respond with only the word 'Hello'.\"}]}]",
                    "gen_ai.operation.name": "chat",
                    "gen_ai.output.messages": "<REDACTED>",
                    "gen_ai.provider.name": "aws.bedrock",
                    "gen_ai.request.max_tokens": 64,
                    "gen_ai.request.model": "openai.gpt-oss-120b",
                    "gen_ai.request.temperature": 0.0,
                    "gen_ai.response.finish_reasons": "[\"stop\"]",
                    "gen_ai.response.id": "<REDACTED>",
                    "gen_ai.response.model": "<REDACTED>",
                    "gen_ai.usage.cache_read.input_tokens": 0,
                    "gen_ai.usage.input_tokens": "<REDACTED>",
                    "gen_ai.usage.output_tokens": "<REDACTED>",
                    "gen_ai.usage.reasoning.output_tokens": "<REDACTED>",
                    "http.request.method": "POST",
                    "http.response.status_code": 200,
                    "idle_ns": "<REDACTED>",
                    "level": "INFO",
                    "server.address": "bedrock-mantle.us-east-1.api.aws",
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
    run_otel_exact_match(ExactMatchCase {
        harness: Harness::Python,
        client_module: "bedrock_mantle_responses_simple",
        // The gateway re-authenticates upstream with the Bedrock mantle
        // API key (`bearer` credential). It's required up front so the
        // failure mode is a clear panic, not a downstream 401.
        required_env_vars: &["AWS_MANTLE_API_KEY"],
        optional_env_vars: &[],
        gateway_subpath: "/v1/proxy/aws_bedrock/v1",
        client_extra_env: &[],
        // gpt-oss is a reasoning model: the output (chain-of-thought +
        // text), usage counters, and response model snapshot vary per call
        // even at T=0, so record-but-redact via the standard
        // `extra_masked_attributes` knob (same strategy `together_chat_simple`
        // documents for gpt-oss). `cache_read.input_tokens` stays 0 and is
        // asserted exactly.
        extra_masked_attributes: &[
            "gen_ai.output.messages",
            "gen_ai.response.model",
            "gen_ai.usage.input_tokens",
            "gen_ai.usage.output_tokens",
            "gen_ai.usage.reasoning.output_tokens",
        ],
        config_toml: Some(config),
        expected,
    })
    .await;
}

/// AWS Bedrock **mantle** end-to-end span-tree assertion for the
/// Anthropic-on-AWS surface: Claude driven through Bedrock's
/// `bedrock-mantle` endpoint via the Anthropic **Messages API**.
///
/// Same mantle wiring as the OpenAI-Responses variant above — hardcoded
/// `bedrock-mantle.us-east-1.api.aws` host, `bearer` Bedrock-API-key
/// credential from `AWS_MANTLE_API_KEY`, provider key `aws_bedrock`
/// (`gen_ai.provider.name = "aws.bedrock"`) — but with a single
/// `anthropic_v1_messages` route. On mantle, Claude is reachable via the
/// Messages interface (the OpenAI Chat Completions / Responses surfaces
/// are gpt-oss-only); the separate Converse surface on `bedrock-runtime`
/// is covered by `test_otel_exact_match_aws_bedrock_converse`.
///
/// On mantle the Anthropic Messages surface lives at
/// `/anthropic/v1/messages` (not `/v1/messages`). The Anthropic Python
/// SDK appends `/v1/messages` to its `base_url`, so we anchor the subpath
/// at `/v1/proxy/aws_bedrock/anthropic`; the gateway sees
/// `/v1/proxy/aws_bedrock/anthropic/v1/messages` and matches the
/// `/anthropic/v1/messages` route. The reused `anthropic_messages_simple`
/// client sends a
/// placeholder `x-api-key` (ignored in builtin mode) — the gateway
/// re-authenticates upstream with the bearer mantle key. The model id
/// (`anthropic.claude-haiku-4-5`, mantle's catalog alias — not the
/// `bedrock-runtime` `global.anthropic.*-v1:0` form) is passed via
/// `NANOGATEWAY_MODEL` rather than baked into the client.
///
/// The response model snapshot and the per-call token counts are
/// recorded-but-redacted via `extra_masked_attributes`; the rest of the
/// shape (route, operation, request model, prompt, host, cache counters)
/// is asserted exactly.
#[tokio::test]
async fn test_otel_exact_match_aws_bedrock_mantle_anthropic_messages() {
    let config = r#"
        [providers.aws_bedrock]
        hostname = "bedrock-mantle.us-east-1.api.aws"
        credentials = [{ type = "bearer", source = "env::AWS_MANTLE_API_KEY" }]
        special_routes = [
            { type = "anthropic_v1_messages", route = "/anthropic/v1/messages" },
        ]
        "#;
    let expected = r#"{
  "resource_spans": [
    {
      "resource": {
        "attributes": {
          "service.name": "nanogateway-otel-e2e",
          "telemetry.sdk.language": "rust",
          "telemetry.sdk.name": "opentelemetry",
          "telemetry.sdk.version": "0.32.0"
        }
      },
      "scope_spans": [
        {
          "scope_name": "nanogateway",
          "scope_version": "",
          "spans": [
            {
              "name": "POST /v1/proxy/aws_bedrock",
              "kind": "SPAN_KIND_SERVER",
              "status_code": "STATUS_CODE_OK",
              "attributes": {
                "busy_ns": "<REDACTED>",
                "code.file.path": "<REDACTED>",
                "code.line.number": "<REDACTED>",
                "code.module.name": "tensorzero_otel",
                "http.request.method": "POST",
                "http.response.status_code": 200,
                "http.route": "/v1/proxy/aws_bedrock",
                "idle_ns": "<REDACTED>",
                "level": "INFO",
                "network.protocol.version": "1.1",
                "server.address": "127.0.0.1:<REDACTED>",
                "span.type": "web",
                "target": "tensorzero_otel",
                "thread.id": "<REDACTED>",
                "thread.name": "tokio-rt-worker",
                "url.path": "/v1/proxy/aws_bedrock/anthropic/v1/messages",
                "url.scheme": "",
                "user_agent.original": "<REDACTED>"
              },
              "children": [
                {
                  "name": "chat",
                  "kind": "SPAN_KIND_CLIENT",
                  "status_code": "STATUS_CODE_OK",
                  "attributes": {
                    "busy_ns": "<REDACTED>",
                    "code.file.path": "<REDACTED>",
                    "code.line.number": "<REDACTED>",
                    "code.module.name": "nanogateway::upstream",
                    "gen_ai.input.messages": "[{\"role\":\"user\",\"parts\":[{\"type\":\"text\",\"content\":\"Please respond with only the word 'Hello'.\"}]}]",
                    "gen_ai.operation.name": "chat",
                    "gen_ai.output.messages": "[{\"role\":\"assistant\",\"parts\":[{\"type\":\"text\",\"content\":\"Hello\"}],\"finish_reason\":\"stop\"}]",
                    "gen_ai.provider.name": "aws.bedrock",
                    "gen_ai.request.max_tokens": 64,
                    "gen_ai.request.model": "anthropic.claude-haiku-4-5",
                    "gen_ai.response.finish_reasons": "[\"stop\"]",
                    "gen_ai.response.id": "<REDACTED>",
                    "gen_ai.response.model": "<REDACTED>",
                    "gen_ai.usage.cache_creation.input_tokens": 0,
                    "gen_ai.usage.cache_read.input_tokens": 0,
                    "gen_ai.usage.input_tokens": "<REDACTED>",
                    "gen_ai.usage.output_tokens": "<REDACTED>",
                    "http.request.method": "POST",
                    "http.response.status_code": 200,
                    "idle_ns": "<REDACTED>",
                    "level": "INFO",
                    "server.address": "bedrock-mantle.us-east-1.api.aws",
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
    run_otel_exact_match(ExactMatchCase {
        harness: Harness::Python,
        client_module: "anthropic_messages_simple",
        required_env_vars: &["AWS_MANTLE_API_KEY"],
        optional_env_vars: &[],
        gateway_subpath: "/v1/proxy/aws_bedrock/anthropic",
        // The mantle Messages model id isn't the same alias the direct
        // Anthropic test uses, so pass it explicitly rather than via the
        // client's `DEFAULT_MODEL`.
        client_extra_env: &[("NANOGATEWAY_MODEL", "anthropic.claude-haiku-4-5")],
        // The response model snapshot varies; the token counts are pinned
        // by the MITM cache but recorded-but-redacted here until the live
        // capture confirms exact values.
        extra_masked_attributes: &[
            "gen_ai.response.model",
            "gen_ai.usage.input_tokens",
            "gen_ai.usage.output_tokens",
        ],
        config_toml: Some(config),
        expected,
    })
    .await;
}

#[tokio::test]
async fn test_otel_exact_match_fireworks_chat() {
    // Fireworks's Chat Completions API is rooted at `/inference/v1` on
    // `api.fireworks.ai`. The native `fireworks-ai` SDK appends
    // `/v1/chat/completions` to its `base_url` when the override is set
    // (vs. defaulting to the full `api.fireworks.ai/inference/v1/chat/completions`
    // URL), so we point it at `<gateway>/v1/proxy/fireworks/inference` —
    // the builtin `fireworks` provider routes the resulting
    // `/v1/proxy/fireworks/inference/v1/chat/completions` to
    // `api.fireworks.ai/inference/v1/chat/completions` with the resolved
    // bearer token.
    //
    // `gen_ai.provider.name` falls through to the TOML key (`fireworks`)
    // since Fireworks is not in the built-in mapping in `genai_attrs.rs`.
    // `gen_ai.usage.cache_read.input_tokens` is redacted via
    // `extra_masked_attributes` — see the comment on that field below.
    let expected = r#"{
  "resource_spans": [
    {
      "resource": {
        "attributes": {
          "service.name": "nanogateway-otel-e2e",
          "telemetry.sdk.language": "rust",
          "telemetry.sdk.name": "opentelemetry",
          "telemetry.sdk.version": "0.32.0"
        }
      },
      "scope_spans": [
        {
          "scope_name": "nanogateway",
          "scope_version": "",
          "spans": [
            {
              "name": "POST /v1/proxy/fireworks",
              "kind": "SPAN_KIND_SERVER",
              "status_code": "STATUS_CODE_OK",
              "attributes": {
                "busy_ns": "<REDACTED>",
                "code.file.path": "<REDACTED>",
                "code.line.number": "<REDACTED>",
                "code.module.name": "tensorzero_otel",
                "http.request.method": "POST",
                "http.response.status_code": 200,
                "http.route": "/v1/proxy/fireworks",
                "idle_ns": "<REDACTED>",
                "level": "INFO",
                "network.protocol.version": "1.1",
                "server.address": "127.0.0.1:<REDACTED>",
                "span.type": "web",
                "target": "tensorzero_otel",
                "thread.id": "<REDACTED>",
                "thread.name": "tokio-rt-worker",
                "url.path": "/v1/proxy/fireworks/inference/v1/chat/completions",
                "url.scheme": "",
                "user_agent.original": "<REDACTED>"
              },
              "children": [
                {
                  "name": "chat",
                  "kind": "SPAN_KIND_CLIENT",
                  "status_code": "STATUS_CODE_OK",
                  "attributes": {
                    "busy_ns": "<REDACTED>",
                    "code.file.path": "<REDACTED>",
                    "code.line.number": "<REDACTED>",
                    "code.module.name": "nanogateway::upstream",
                    "gen_ai.input.messages": "[{\"role\":\"user\",\"parts\":[{\"type\":\"text\",\"content\":\"Please respond with only the word 'Hello'.\"}]}]",
                    "gen_ai.operation.name": "chat",
                    "gen_ai.output.messages": "[{\"role\":\"assistant\",\"parts\":[{\"type\":\"text\",\"content\":\"Hello\"}],\"finish_reason\":\"stop\"}]",
                    "gen_ai.provider.name": "fireworks",
                    "gen_ai.request.max_tokens": 64,
                    "gen_ai.request.model": "accounts/fireworks/models/deepseek-v4-pro",
                    "gen_ai.request.temperature": 0.0,
                    "gen_ai.response.finish_reasons": "[\"stop\"]",
                    "gen_ai.response.id": "<REDACTED>",
                    "gen_ai.response.model": "accounts/fireworks/models/deepseek-v4-pro",
                    "gen_ai.usage.cache_read.input_tokens": "<REDACTED>",
                    "gen_ai.usage.input_tokens": 13,
                    "gen_ai.usage.output_tokens": 2,
                    "http.request.method": "POST",
                    "http.response.status_code": 200,
                    "idle_ns": "<REDACTED>",
                    "level": "INFO",
                    "server.address": "api.fireworks.ai",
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
    run_otel_exact_match(ExactMatchCase {
        harness: Harness::Python,
        client_module: "fireworks_chat_simple",
        required_env_vars: &["FIREWORKS_API_KEY"],
        optional_env_vars: &[],
        gateway_subpath: "/v1/proxy/fireworks/inference",
        client_extra_env: &[],
        // Fireworks' automatic prompt-prefix cache warms across runs, so
        // `gen_ai.usage.cache_read.input_tokens` is non-deterministic on
        // direct live calls (cold-cache reads 0; a follow-up within the
        // TTL window reads a non-zero value). The CI MITM cache pins the
        // exact bytes, but for portability across recordings we redact
        // this single attribute rather than asserting on it.
        extra_masked_attributes: &["gen_ai.usage.cache_read.input_tokens"],
        config_toml: None,
        expected,
    })
    .await;
}

/// Render the expected GCP Vertex `generateContent` span tree for one
/// (region, model) pair. Used by both the global and regional
/// `gcp_vertex` exact-match tests so the structural shape stays in one
/// place — only the region-derived `server.address` + the per-model
/// usage counters / response text differ between the two cases.
///
/// `server.address` is the load-bearing field for the route-driven
/// hostname refactor: regional locations get the `{region}-`-prefixed
/// hostname, `global` keeps the bare `aiplatform.googleapis.com`.
fn gcp_vertex_expected_span_tree(
    region: &str,
    model: &str,
    server_address: &str,
    response_text: &str,
    input_tokens: u32,
    output_tokens: u32,
) -> String {
    let output_messages = format!(
        "[{{\\\"role\\\":\\\"assistant\\\",\\\"parts\\\":[{{\\\"type\\\":\\\"text\\\",\\\"content\\\":\\\"{response_text}\\\"}}],\\\"finish_reason\\\":\\\"stop\\\"}}]",
    );
    // The `google-genai` SDK pins its Vertex path prefix at `v1beta1`
    // (not `v1`) — the gateway's special routes match on suffix so both
    // work, but the captured span records whatever the SDK actually
    // sent. `url.path` keeps `<REDACTED>` in the project slot because
    // `mask_attribute` redacts `/projects/<id>/` at canonicalization
    // time. Region and model stay literal so the regional rewrite is
    // verifiable. `gen_ai.response.id` is generated fresh per call by
    // Vertex (even at `temperature=0.0`); like the OpenAI test it gets
    // masked to `<REDACTED>`.
    format!(
        r#"{{
  "resource_spans": [
    {{
      "resource": {{
        "attributes": {{
          "service.name": "nanogateway-otel-e2e",
          "telemetry.sdk.language": "rust",
          "telemetry.sdk.name": "opentelemetry",
          "telemetry.sdk.version": "0.32.0"
        }}
      }},
      "scope_spans": [
        {{
          "scope_name": "nanogateway",
          "scope_version": "",
          "spans": [
            {{
              "name": "POST /v1/proxy/gcp_vertex",
              "kind": "SPAN_KIND_SERVER",
              "status_code": "STATUS_CODE_OK",
              "attributes": {{
                "busy_ns": "<REDACTED>",
                "code.file.path": "<REDACTED>",
                "code.line.number": "<REDACTED>",
                "code.module.name": "tensorzero_otel",
                "http.request.method": "POST",
                "http.response.status_code": 200,
                "http.route": "/v1/proxy/gcp_vertex",
                "idle_ns": "<REDACTED>",
                "level": "INFO",
                "network.protocol.version": "1.1",
                "server.address": "127.0.0.1:<REDACTED>",
                "span.type": "web",
                "target": "tensorzero_otel",
                "thread.id": "<REDACTED>",
                "thread.name": "tokio-rt-worker",
                "url.path": "/v1/proxy/gcp_vertex/v1beta1/projects/<REDACTED>/locations/{region}/publishers/google/models/{model}:generateContent",
                "url.scheme": "",
                "user_agent.original": "<REDACTED>"
              }},
              "children": [
                {{
                  "name": "generate_content {model}",
                  "kind": "SPAN_KIND_CLIENT",
                  "status_code": "STATUS_CODE_OK",
                  "attributes": {{
                    "busy_ns": "<REDACTED>",
                    "code.file.path": "<REDACTED>",
                    "code.line.number": "<REDACTED>",
                    "code.module.name": "nanogateway::upstream",
                    "gen_ai.input.messages": "[{{\"role\":\"user\",\"parts\":[{{\"type\":\"text\",\"content\":\"Please respond with only the word 'Hello'.\"}}]}}]",
                    "gen_ai.operation.name": "generate_content",
                    "gen_ai.output.messages": "{output_messages}",
                    "gen_ai.provider.name": "gcp.vertex_ai",
                    "gen_ai.request.max_tokens": 64,
                    "gen_ai.request.model": "{model}",
                    "gen_ai.request.temperature": 0.0,
                    "gen_ai.response.finish_reasons": "[\"stop\"]",
                    "gen_ai.response.id": "<REDACTED>",
                    "gen_ai.response.model": "{model}",
                    "gen_ai.usage.input_tokens": {input_tokens},
                    "gen_ai.usage.output_tokens": {output_tokens},
                    "http.request.method": "POST",
                    "http.response.status_code": 200,
                    "idle_ns": "<REDACTED>",
                    "level": "INFO",
                    "server.address": "{server_address}",
                    "server.port": "443",
                    "target": "nanogateway",
                    "thread.id": "<REDACTED>",
                    "thread.name": "tokio-rt-worker"
                  }},
                  "children": []
                }}
              ]
            }}
          ]
        }}
      ]
    }}
  ]
}}"#,
    )
}

/// Run one GCP Vertex `generateContent` exact-match test. Shared by the
/// global and regional cases — they differ only in which region/model
/// the SDK targets and what the expected span tree looks like.
async fn run_gcp_vertex_exact_match(
    region: &str,
    model: &str,
    server_address: &str,
    response_text: &str,
    input_tokens: u32,
    output_tokens: u32,
) {
    let expected = gcp_vertex_expected_span_tree(
        region,
        model,
        server_address,
        response_text,
        input_tokens,
        output_tokens,
    );
    run_otel_exact_match(ExactMatchCase {
        harness: Harness::Python,
        client_module: "gcp_vertex_generate_simple",
        // Project id is *not* threaded through env vars: `google-genai`
        // discovers it from ADC's quota project on the Python side, and
        // the gateway never needs it (Vertex puts it in the URL path,
        // which the SDK fills in from that same discovery).
        //
        // The ADC env vars below (`GOOGLE_APPLICATION_CREDENTIALS`,
        // `HOME` so the SDK can find the well-known ADC file) flow
        // through the same forward-if-present channel as AWS uses; they
        // are also forwarded to the Python child so `google-genai` can
        // resolve its own client-side bearer token (the gateway
        // re-signs on the upstream hop with its own ADC token).
        required_env_vars: &[],
        optional_env_vars: &[
            "GOOGLE_APPLICATION_CREDENTIALS",
            "GOOGLE_CLOUD_QUOTA_PROJECT",
            "HOME",
        ],
        gateway_subpath: "/v1/proxy/gcp_vertex",
        // The runner reads `NANOGATEWAY_MODEL` for the model id, so pass
        // it through here rather than via `Client.DEFAULT_MODEL` —
        // global and regional cases target different models. The region
        // is provider-specific and read directly by the Python client.
        client_extra_env: &[("NANOGATEWAY_MODEL", model), ("GCP_VERTEX_REGION", region)],
        extra_masked_attributes: &[],
        config_toml: None,
        expected: &expected,
    })
    .await;
}

#[tokio::test]
async fn test_otel_exact_match_gcp_vertex_global() {
    // `locations/global` is the Vertex sentinel that the route-driven
    // hostname construction handles as a special case: it keeps the
    // bare `aiplatform.googleapis.com` rather than prefixing with the
    // region. Pinning the `server.address` to the bare hostname here
    // guards against a regression where the `global == bare` branch
    // gets removed or reordered.
    //
    // `gemini-3-flash-preview` is the global-only model the rest of
    // our GCP e2e suite uses; matching that keeps both suites pinned
    // to the same MITM cache entry.
    run_gcp_vertex_exact_match(
        "global",
        "gemini-3-flash-preview",
        "aiplatform.googleapis.com",
        "Hello",
        9,
        1,
    )
    .await;
}

#[tokio::test]
async fn test_otel_exact_match_gcp_vertex_regional() {
    // `generateContent` against a real regional Vertex endpoint
    // (`us-central1`, not `global`) is the load-bearing case for the
    // route-driven hostname construction: the gateway rewrites the
    // upstream hostname to `us-central1-aiplatform.googleapis.com` based
    // on the `region_capture_group` in the matched `gcp_vertex_v1_models_
    // generate_content` route, not on the GCP credential type.
    //
    // `gemini-2.5-flash` is broadly available on regional endpoints; the
    // `gemini-3-*-preview` family used by the global test currently only
    // serves from `locations/global`.
    //
    // Token counts, response model snapshot, and output text are pinned
    // by `temperature=0.0` + the caching MITM proxy `NANOGATEWAY_E2E_PROXY`.
    // Like the other exact-match tests, the first run after a model or
    // proxy-cache refresh may surface a small diff to update.
    run_gcp_vertex_exact_match(
        "us-central1",
        "gemini-2.5-flash",
        "us-central1-aiplatform.googleapis.com",
        "Hello",
        9,
        1,
    )
    .await;
}

#[tokio::test]
async fn test_otel_exact_match_together_chat() {
    // Together's Chat Completions API is OpenAI-compatible and rooted at
    // `/v1/chat/completions` on `api.together.xyz`. The native `together`
    // SDK appends `/chat/completions` to its `base_url`, so we point it at
    // `<gateway>/v1/proxy/together/v1` — the builtin `together` provider
    // routes `/v1/proxy/together/v1/chat/completions` to
    // `api.together.xyz/v1/chat/completions` with the resolved bearer
    // token.
    //
    // `gen_ai.provider.name` falls through to the TOML key (`together`)
    // since Together is not in the built-in mapping in `genai_attrs.rs`.
    let expected = r#"{
  "resource_spans": [
    {
      "resource": {
        "attributes": {
          "service.name": "nanogateway-otel-e2e",
          "telemetry.sdk.language": "rust",
          "telemetry.sdk.name": "opentelemetry",
          "telemetry.sdk.version": "0.32.0"
        }
      },
      "scope_spans": [
        {
          "scope_name": "nanogateway",
          "scope_version": "",
          "spans": [
            {
              "name": "POST /v1/proxy/together",
              "kind": "SPAN_KIND_SERVER",
              "status_code": "STATUS_CODE_OK",
              "attributes": {
                "busy_ns": "<REDACTED>",
                "code.file.path": "<REDACTED>",
                "code.line.number": "<REDACTED>",
                "code.module.name": "tensorzero_otel",
                "http.request.method": "POST",
                "http.response.status_code": 200,
                "http.route": "/v1/proxy/together",
                "idle_ns": "<REDACTED>",
                "level": "INFO",
                "network.protocol.version": "1.1",
                "server.address": "127.0.0.1:<REDACTED>",
                "span.type": "web",
                "target": "tensorzero_otel",
                "thread.id": "<REDACTED>",
                "thread.name": "tokio-rt-worker",
                "url.path": "/v1/proxy/together/v1/chat/completions",
                "url.scheme": "",
                "user_agent.original": "<REDACTED>"
              },
              "children": [
                {
                  "name": "chat",
                  "kind": "SPAN_KIND_CLIENT",
                  "status_code": "STATUS_CODE_OK",
                  "attributes": {
                    "busy_ns": "<REDACTED>",
                    "code.file.path": "<REDACTED>",
                    "code.line.number": "<REDACTED>",
                    "code.module.name": "nanogateway::upstream",
                    "gen_ai.input.messages": "[{\"role\":\"user\",\"parts\":[{\"type\":\"text\",\"content\":\"Please respond with only the word 'Hello'.\"}]}]",
                    "gen_ai.operation.name": "chat",
                    "gen_ai.output.messages": "[{\"role\":\"assistant\",\"parts\":[{\"type\":\"text\",\"content\":\"Hello\"}],\"finish_reason\":\"stop\"}]",
                    "gen_ai.provider.name": "together",
                    "gen_ai.request.max_tokens": 64,
                    "gen_ai.request.model": "Qwen/Qwen3-235B-A22B-Instruct-2507-tput",
                    "gen_ai.request.stream": false,
                    "gen_ai.request.temperature": 0.0,
                    "gen_ai.response.finish_reasons": "[\"stop\"]",
                    "gen_ai.response.id": "<REDACTED>",
                    "gen_ai.response.model": "Qwen/Qwen3-235B-A22B-Instruct-2507-tput",
                    "gen_ai.usage.input_tokens": 17,
                    "gen_ai.usage.output_tokens": 2,
                    "http.request.method": "POST",
                    "http.response.status_code": 200,
                    "idle_ns": "<REDACTED>",
                    "level": "INFO",
                    "server.address": "api.together.xyz",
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
    run_otel_exact_match(ExactMatchCase {
        harness: Harness::Python,
        client_module: "together_chat_simple",
        required_env_vars: &["TOGETHER_API_KEY"],
        optional_env_vars: &[],
        gateway_subpath: "/v1/proxy/together/v1",
        client_extra_env: &[],
        extra_masked_attributes: &[],
        config_toml: None,
        expected,
    })
    .await;
}

#[tokio::test]
async fn test_otel_exact_match_baseten_chat() {
    // Baseten's Model APIs are OpenAI-compatible and rooted at
    // `/v1/chat/completions` on `inference.baseten.co` (see
    // https://docs.baseten.co/quickstart). The OpenAI SDK appends
    // `/chat/completions` to its `base_url`, so we point it at
    // `<gateway>/v1/proxy/baseten/v1` — the builtin `baseten` provider
    // routes `/v1/proxy/baseten/v1/chat/completions` to
    // `inference.baseten.co/v1/chat/completions` with the resolved bearer
    // token.
    //
    // `gen_ai.provider.name` falls through to the TOML key (`baseten`)
    // since Baseten is not in the built-in mapping in `genai_attrs.rs`.
    let expected = r#"{
  "resource_spans": [
    {
      "resource": {
        "attributes": {
          "service.name": "nanogateway-otel-e2e",
          "telemetry.sdk.language": "rust",
          "telemetry.sdk.name": "opentelemetry",
          "telemetry.sdk.version": "0.32.0"
        }
      },
      "scope_spans": [
        {
          "scope_name": "nanogateway",
          "scope_version": "",
          "spans": [
            {
              "name": "POST /v1/proxy/baseten",
              "kind": "SPAN_KIND_SERVER",
              "status_code": "STATUS_CODE_OK",
              "attributes": {
                "busy_ns": "<REDACTED>",
                "code.file.path": "<REDACTED>",
                "code.line.number": "<REDACTED>",
                "code.module.name": "tensorzero_otel",
                "http.request.method": "POST",
                "http.response.status_code": 200,
                "http.route": "/v1/proxy/baseten",
                "idle_ns": "<REDACTED>",
                "level": "INFO",
                "network.protocol.version": "1.1",
                "server.address": "127.0.0.1:<REDACTED>",
                "span.type": "web",
                "target": "tensorzero_otel",
                "thread.id": "<REDACTED>",
                "thread.name": "tokio-rt-worker",
                "url.path": "/v1/proxy/baseten/v1/chat/completions",
                "url.scheme": "",
                "user_agent.original": "<REDACTED>"
              },
              "children": [
                {
                  "name": "chat",
                  "kind": "SPAN_KIND_CLIENT",
                  "status_code": "STATUS_CODE_OK",
                  "attributes": {
                    "busy_ns": "<REDACTED>",
                    "code.file.path": "<REDACTED>",
                    "code.line.number": "<REDACTED>",
                    "code.module.name": "nanogateway::upstream",
                    "gen_ai.input.messages": "[{\"role\":\"user\",\"parts\":[{\"type\":\"text\",\"content\":\"Please respond with only the word 'Hello'.\"}]}]",
                    "gen_ai.operation.name": "chat",
                    "gen_ai.output.messages": "[{\"role\":\"assistant\",\"parts\":[{\"type\":\"text\",\"content\":\"Hello\"}],\"finish_reason\":\"stop\"}]",
                    "gen_ai.provider.name": "baseten",
                    "gen_ai.request.max_tokens": 64,
                    "gen_ai.request.model": "moonshotai/Kimi-K2.6",
                    "gen_ai.request.temperature": 0.0,
                    "gen_ai.response.finish_reasons": "[\"stop\"]",
                    "gen_ai.response.id": "<REDACTED>",
                    "gen_ai.response.model": "moonshotai/Kimi-K2.6",
                    "gen_ai.usage.cache_read.input_tokens": 0,
                    "gen_ai.usage.input_tokens": 19,
                    "gen_ai.usage.output_tokens": 1,
                    "gen_ai.usage.reasoning.output_tokens": 0,
                    "http.request.method": "POST",
                    "http.response.status_code": 200,
                    "idle_ns": "<REDACTED>",
                    "level": "INFO",
                    "server.address": "inference.baseten.co",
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
    run_otel_exact_match(ExactMatchCase {
        harness: Harness::Python,
        client_module: "baseten_chat_simple",
        required_env_vars: &["BASETEN_API_KEY"],
        optional_env_vars: &[],
        gateway_subpath: "/v1/proxy/baseten/v1",
        extra_masked_attributes: &[],
        config_toml: None,
        expected,
        client_extra_env: &[],
    })
    .await;
}

#[tokio::test]
async fn test_otel_exact_match_openrouter_chat() {
    // OpenRouter speaks the OpenAI chat-completions wire format, so the
    // `openai` Python SDK works unchanged — we just point it at the
    // gateway. The OpenAI SDK appends `/chat/completions` to its
    // `base_url`, and OpenRouter's route sits under `/api/v1/` (not
    // `/v1/` like OpenAI), so the base URL is
    // `<gateway>/v1/proxy/openrouter/api/v1`. The `/v1/proxy/` prefix is
    // the public-router scope introduced by #205; the builtin
    // `openrouter` provider routes
    // `/v1/proxy/openrouter/api/v1/chat/completions` to
    // `openrouter.ai/api/v1/chat/completions` with the resolved bearer
    // token.
    //
    // The model is supplied as `openai/gpt-4o-mini` — OpenRouter's
    // namespaced identifier for OpenAI's gpt-4o-mini. `gen_ai.provider.name`
    // falls through to the TOML key (`openrouter`) since there's no entry
    // in the built-in `provider_name_for` mapping for it.
    //
    // The Python script pins OpenRouter to the OpenAI backend via the
    // request body's `provider` field (see the script's comment). Without
    // pinning, OpenRouter routes the same request between multiple
    // OpenAI-compatible hosts whose tokenizers disagree by ±1 on
    // `output_tokens` even at T=0, which would flake the exact-match
    // assertion locally without the CI MITM cache.
    let expected = r#"{
  "resource_spans": [
    {
      "resource": {
        "attributes": {
          "service.name": "nanogateway-otel-e2e",
          "telemetry.sdk.language": "rust",
          "telemetry.sdk.name": "opentelemetry",
          "telemetry.sdk.version": "0.32.0"
        }
      },
      "scope_spans": [
        {
          "scope_name": "nanogateway",
          "scope_version": "",
          "spans": [
            {
              "name": "POST /v1/proxy/openrouter",
              "kind": "SPAN_KIND_SERVER",
              "status_code": "STATUS_CODE_OK",
              "attributes": {
                "busy_ns": "<REDACTED>",
                "code.file.path": "<REDACTED>",
                "code.line.number": "<REDACTED>",
                "code.module.name": "tensorzero_otel",
                "http.request.method": "POST",
                "http.response.status_code": 200,
                "http.route": "/v1/proxy/openrouter",
                "idle_ns": "<REDACTED>",
                "level": "INFO",
                "network.protocol.version": "1.1",
                "server.address": "127.0.0.1:<REDACTED>",
                "span.type": "web",
                "target": "tensorzero_otel",
                "thread.id": "<REDACTED>",
                "thread.name": "tokio-rt-worker",
                "url.path": "/v1/proxy/openrouter/api/v1/chat/completions",
                "url.scheme": "",
                "user_agent.original": "<REDACTED>"
              },
              "children": [
                {
                  "name": "chat",
                  "kind": "SPAN_KIND_CLIENT",
                  "status_code": "STATUS_CODE_OK",
                  "attributes": {
                    "busy_ns": "<REDACTED>",
                    "code.file.path": "<REDACTED>",
                    "code.line.number": "<REDACTED>",
                    "code.module.name": "nanogateway::upstream",
                    "gen_ai.input.messages": "[{\"role\":\"user\",\"parts\":[{\"type\":\"text\",\"content\":\"Hello from the exact-match test.\"}]}]",
                    "gen_ai.operation.name": "chat",
                    "gen_ai.output.messages": "[{\"role\":\"assistant\",\"parts\":[{\"type\":\"text\",\"content\":\"Hello! How can I assist you today?\"}],\"finish_reason\":\"stop\"}]",
                    "gen_ai.provider.name": "openrouter",
                    "gen_ai.request.max_tokens": 64,
                    "gen_ai.request.model": "openai/gpt-4o-mini",
                    "gen_ai.request.temperature": 0.0,
                    "gen_ai.response.finish_reasons": "[\"stop\"]",
                    "gen_ai.response.id": "<REDACTED>",
                    "gen_ai.response.model": "openai/gpt-4o-mini",
                    "gen_ai.usage.cache_read.input_tokens": 0,
                    "gen_ai.usage.input_tokens": 14,
                    "gen_ai.usage.output_tokens": 9,
                    "gen_ai.usage.reasoning.output_tokens": 0,
                    "http.request.method": "POST",
                    "http.response.status_code": 200,
                    "idle_ns": "<REDACTED>",
                    "level": "INFO",
                    "server.address": "openrouter.ai",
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
    run_otel_exact_match(ExactMatchCase {
        harness: Harness::Python,
        client_module: "openrouter_chat_simple",
        required_env_vars: &["OPENROUTER_API_KEY"],
        optional_env_vars: &[],
        gateway_subpath: "/v1/proxy/openrouter/api/v1",
        client_extra_env: &[],
        extra_masked_attributes: &[],
        config_toml: None,
        expected,
    })
    .await;
}

#[tokio::test]
async fn test_otel_exact_match_openai_chat_langchain() {
    // Same gateway path as `test_otel_exact_match_openai_chat`, but the
    // SDK is `@langchain/openai`'s `ChatOpenAI` (driven from
    // `tests/e2e/typescript/openai_chat_langchain.ts`) rather than the
    // Python `openai` package. LangChain wraps OpenAI's official Node
    // SDK under the hood, so the on-the-wire request is the same
    // `POST /chat/completions` JSON body — with the same prompt at
    // `temperature=0` and `max_tokens=64`, the gateway's captured
    // spans should match the Python OpenAI test byte-for-byte aside
    // from the redacted `gen_ai.response.id`.
    let expected = r#"{
  "resource_spans": [
    {
      "resource": {
        "attributes": {
          "service.name": "nanogateway-otel-e2e",
          "telemetry.sdk.language": "rust",
          "telemetry.sdk.name": "opentelemetry",
          "telemetry.sdk.version": "0.32.0"
        }
      },
      "scope_spans": [
        {
          "scope_name": "nanogateway",
          "scope_version": "",
          "spans": [
            {
              "name": "POST /v1/proxy/openai",
              "kind": "SPAN_KIND_SERVER",
              "status_code": "STATUS_CODE_OK",
              "attributes": {
                "busy_ns": "<REDACTED>",
                "code.file.path": "<REDACTED>",
                "code.line.number": "<REDACTED>",
                "code.module.name": "tensorzero_otel",
                "http.request.method": "POST",
                "http.response.status_code": 200,
                "http.route": "/v1/proxy/openai",
                "idle_ns": "<REDACTED>",
                "level": "INFO",
                "network.protocol.version": "1.1",
                "server.address": "127.0.0.1:<REDACTED>",
                "span.type": "web",
                "target": "tensorzero_otel",
                "thread.id": "<REDACTED>",
                "thread.name": "tokio-rt-worker",
                "url.path": "/v1/proxy/openai/v1/chat/completions",
                "url.scheme": "",
                "user_agent.original": "<REDACTED>"
              },
              "children": [
                {
                  "name": "chat",
                  "kind": "SPAN_KIND_CLIENT",
                  "status_code": "STATUS_CODE_OK",
                  "attributes": {
                    "busy_ns": "<REDACTED>",
                    "code.file.path": "<REDACTED>",
                    "code.line.number": "<REDACTED>",
                    "code.module.name": "nanogateway::upstream",
                    "gen_ai.input.messages": "[{\"role\":\"user\",\"parts\":[{\"type\":\"text\",\"content\":\"Hello from the exact-match test.\"}]}]",
                    "gen_ai.operation.name": "chat",
                    "gen_ai.output.messages": "[{\"role\":\"assistant\",\"parts\":[{\"type\":\"text\",\"content\":\"Hello! How can I assist you today?\"}],\"finish_reason\":\"stop\"}]",
                    "gen_ai.provider.name": "openai",
                    "gen_ai.request.max_tokens": 64,
                    "gen_ai.request.model": "gpt-4o-mini",
                    "gen_ai.request.stream": false,
                    "gen_ai.request.temperature": 0.0,
                    "gen_ai.response.finish_reasons": "[\"stop\"]",
                    "gen_ai.response.id": "<REDACTED>",
                    "gen_ai.response.model": "gpt-4o-mini-2024-07-18",
                    "gen_ai.usage.cache_read.input_tokens": 0,
                    "gen_ai.usage.input_tokens": 14,
                    "gen_ai.usage.output_tokens": 9,
                    "gen_ai.usage.reasoning.output_tokens": 0,
                    "http.request.method": "POST",
                    "http.response.status_code": 200,
                    "idle_ns": "<REDACTED>",
                    "level": "INFO",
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
    run_otel_exact_match(ExactMatchCase {
        harness: Harness::TypeScript,
        client_module: "openai_chat_langchain",
        required_env_vars: &["OPENAI_API_KEY"],
        optional_env_vars: &[],
        gateway_subpath: "/v1/proxy/openai/v1",
        client_extra_env: &[],
        extra_masked_attributes: &[],
        config_toml: None,
        expected,
    })
    .await;
}

#[tokio::test]
async fn test_otel_exact_match_mistral_chat() {
    // The Mistral SDK appends `/v1/chat/completions` to its `server_url`,
    // so we point it at `<gateway>/v1/proxy/mistral` — the builtin
    // `mistral` provider routes `/v1/proxy/mistral/v1/chat/completions`
    // to `api.mistral.ai/v1/chat/completions` with the resolved bearer
    // token. The TOML key `mistral` maps to `gen_ai.provider.name =
    // "mistral_ai"` per the OTel GenAI semconv (see `provider_name_for`
    // in `nanogateway-otel`). Mistral's chat-completions response carries
    // the OpenAI-shaped `prompt_tokens_details.cached_tokens` (always 0
    // here), so `gen_ai.usage.cache_read.input_tokens` appears; it omits
    // `completion_tokens_details.reasoning_tokens`, so the reasoning
    // attribute is absent. The Mistral Python SDK always sets `stream`
    // on the wire (even for non-streaming calls), so
    // `gen_ai.request.stream = false` is captured too.
    let expected = r#"{
  "resource_spans": [
    {
      "resource": {
        "attributes": {
          "service.name": "nanogateway-otel-e2e",
          "telemetry.sdk.language": "rust",
          "telemetry.sdk.name": "opentelemetry",
          "telemetry.sdk.version": "0.32.0"
        }
      },
      "scope_spans": [
        {
          "scope_name": "nanogateway",
          "scope_version": "",
          "spans": [
            {
              "name": "POST /v1/proxy/mistral",
              "kind": "SPAN_KIND_SERVER",
              "status_code": "STATUS_CODE_OK",
              "attributes": {
                "busy_ns": "<REDACTED>",
                "code.file.path": "<REDACTED>",
                "code.line.number": "<REDACTED>",
                "code.module.name": "tensorzero_otel",
                "http.request.method": "POST",
                "http.response.status_code": 200,
                "http.route": "/v1/proxy/mistral",
                "idle_ns": "<REDACTED>",
                "level": "INFO",
                "network.protocol.version": "1.1",
                "server.address": "127.0.0.1:<REDACTED>",
                "span.type": "web",
                "target": "tensorzero_otel",
                "thread.id": "<REDACTED>",
                "thread.name": "tokio-rt-worker",
                "url.path": "/v1/proxy/mistral/v1/chat/completions",
                "url.scheme": "",
                "user_agent.original": "<REDACTED>"
              },
              "children": [
                {
                  "name": "chat",
                  "kind": "SPAN_KIND_CLIENT",
                  "status_code": "STATUS_CODE_OK",
                  "attributes": {
                    "busy_ns": "<REDACTED>",
                    "code.file.path": "<REDACTED>",
                    "code.line.number": "<REDACTED>",
                    "code.module.name": "nanogateway::upstream",
                    "gen_ai.input.messages": "[{\"role\":\"user\",\"parts\":[{\"type\":\"text\",\"content\":\"Please respond with only the word 'Hello'.\"}]}]",
                    "gen_ai.operation.name": "chat",
                    "gen_ai.output.messages": "[{\"role\":\"assistant\",\"parts\":[{\"type\":\"text\",\"content\":\"Hello\"}],\"finish_reason\":\"stop\"}]",
                    "gen_ai.provider.name": "mistral_ai",
                    "gen_ai.request.max_tokens": 64,
                    "gen_ai.request.model": "mistral-small-latest",
                    "gen_ai.request.stream": false,
                    "gen_ai.request.temperature": 0.0,
                    "gen_ai.response.finish_reasons": "[\"stop\"]",
                    "gen_ai.response.id": "<REDACTED>",
                    "gen_ai.response.model": "mistral-small-latest",
                    "gen_ai.usage.cache_read.input_tokens": 0,
                    "gen_ai.usage.input_tokens": 24,
                    "gen_ai.usage.output_tokens": 2,
                    "http.request.method": "POST",
                    "http.response.status_code": 200,
                    "idle_ns": "<REDACTED>",
                    "level": "INFO",
                    "server.address": "api.mistral.ai",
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
    run_otel_exact_match(ExactMatchCase {
        harness: Harness::Python,
        client_module: "mistral_chat_simple",
        required_env_vars: &["MISTRAL_API_KEY"],
        optional_env_vars: &[],
        gateway_subpath: "/v1/proxy/mistral",
        client_extra_env: &[],
        extra_masked_attributes: &[],
        config_toml: None,
        expected,
    })
    .await;
}

#[tokio::test]
async fn test_otel_exact_match_xai_chat() {
    // xAI's Chat Completions API is OpenAI-compatible and rooted at
    // `/v1/chat/completions` on `api.x.ai` (see
    // https://docs.x.ai/developers/quickstart). xAI also publishes a
    // native `xai-sdk` Python package, but it's gRPC-based — the gateway
    // is an HTTP/1.1 reverse proxy and can't route gRPC traffic — so the
    // Python script uses the `openai` SDK pointed at xAI's REST endpoint,
    // the same pattern as the Baseten and OpenRouter tests. The OpenAI
    // SDK appends `/chat/completions` to its `base_url`, so we point it
    // at `<gateway>/v1/proxy/xai/v1` — the builtin `xai` provider routes
    // `/v1/proxy/xai/v1/chat/completions` to
    // `api.x.ai/v1/chat/completions` with the resolved bearer token.
    //
    // `gen_ai.provider.name` falls through to the TOML key (`xai`) since
    // xAI is not in the built-in mapping in `genai_attrs.rs`.
    //
    // `gen_ai.usage.cache_read.input_tokens` is redacted via
    // `extra_masked_attributes`: xAI's API auto-caches the system prompt
    // prefix it prepends server-side, and the cached-token count swings
    // between cold-cache (0) and warm-cache (non-zero) reads across
    // back-to-back live calls. The CI MITM cache pins the exact bytes,
    // but for portability we redact the single attribute rather than
    // asserting on it.
    let expected = r#"{
  "resource_spans": [
    {
      "resource": {
        "attributes": {
          "service.name": "nanogateway-otel-e2e",
          "telemetry.sdk.language": "rust",
          "telemetry.sdk.name": "opentelemetry",
          "telemetry.sdk.version": "0.32.0"
        }
      },
      "scope_spans": [
        {
          "scope_name": "nanogateway",
          "scope_version": "",
          "spans": [
            {
              "name": "POST /v1/proxy/xai",
              "kind": "SPAN_KIND_SERVER",
              "status_code": "STATUS_CODE_OK",
              "attributes": {
                "busy_ns": "<REDACTED>",
                "code.file.path": "<REDACTED>",
                "code.line.number": "<REDACTED>",
                "code.module.name": "tensorzero_otel",
                "http.request.method": "POST",
                "http.response.status_code": 200,
                "http.route": "/v1/proxy/xai",
                "idle_ns": "<REDACTED>",
                "level": "INFO",
                "network.protocol.version": "1.1",
                "server.address": "127.0.0.1:<REDACTED>",
                "span.type": "web",
                "target": "tensorzero_otel",
                "thread.id": "<REDACTED>",
                "thread.name": "tokio-rt-worker",
                "url.path": "/v1/proxy/xai/v1/chat/completions",
                "url.scheme": "",
                "user_agent.original": "<REDACTED>"
              },
              "children": [
                {
                  "name": "chat",
                  "kind": "SPAN_KIND_CLIENT",
                  "status_code": "STATUS_CODE_OK",
                  "attributes": {
                    "busy_ns": "<REDACTED>",
                    "code.file.path": "<REDACTED>",
                    "code.line.number": "<REDACTED>",
                    "code.module.name": "nanogateway::upstream",
                    "gen_ai.input.messages": "[{\"role\":\"user\",\"parts\":[{\"type\":\"text\",\"content\":\"Please respond with only the word 'Hello'.\"}]}]",
                    "gen_ai.operation.name": "chat",
                    "gen_ai.output.messages": "[{\"role\":\"assistant\",\"parts\":[{\"type\":\"text\",\"content\":\"Hello\"}],\"finish_reason\":\"stop\"}]",
                    "gen_ai.provider.name": "xai",
                    "gen_ai.request.max_tokens": 64,
                    "gen_ai.request.model": "grok-4.20-0309-non-reasoning",
                    "gen_ai.request.temperature": 0.0,
                    "gen_ai.response.finish_reasons": "[\"stop\"]",
                    "gen_ai.response.id": "<REDACTED>",
                    "gen_ai.response.model": "grok-4.20-0309-non-reasoning",
                    "gen_ai.usage.cache_read.input_tokens": "<REDACTED>",
                    "gen_ai.usage.input_tokens": 131,
                    "gen_ai.usage.output_tokens": 1,
                    "gen_ai.usage.reasoning.output_tokens": 0,
                    "http.request.method": "POST",
                    "http.response.status_code": 200,
                    "idle_ns": "<REDACTED>",
                    "level": "INFO",
                    "server.address": "api.x.ai",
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
    run_otel_exact_match(ExactMatchCase {
        harness: Harness::Python,
        client_module: "xai_chat_simple",
        required_env_vars: &["XAI_API_KEY"],
        optional_env_vars: &[],
        gateway_subpath: "/v1/proxy/xai/v1",
        client_extra_env: &[],
        extra_masked_attributes: &["gen_ai.usage.cache_read.input_tokens"],
        config_toml: None,
        expected,
    })
    .await;
}

/// vLLM Chat Completions — pins the OTel span tree for the
/// TensorZero-hosted vLLM Qwen3 deployment on Modal. Wire format is
/// OpenAI Chat Completions, so the parser dispatch reuses
/// `openai_chat::parse_response`; this test guards the
/// `vllm` → fallthrough OTel attribute mapping against regressions
/// (no built-in `provider_name_for` entry, so `gen_ai.provider.name`
/// resolves to the bare TOML key `"vllm"`).
///
/// The `expected` span tree below is a placeholder, so this test will
/// fail its first CI run on real infra. That's intentional: the
/// comparator dumps the actual tree on mismatch, so we capture it from
/// the CI logs (or the provider proxy cache) and paste it into
/// `expected`. Mirrors the bootstrapping pattern we used for the
/// `azure_oss_chat` / `azure_anthropic_messages` Python smoke tests.
#[tokio::test]
async fn test_otel_exact_match_vllm_chat() {
    fn required_env(name: &str) -> String {
        let val = std::env::var(name)
            .unwrap_or_else(|_| panic!("{name} must be set for the vLLM otel exact-match test"));
        assert!(
            !val.is_empty(),
            "{name} must be non-empty for the vLLM otel exact-match test",
        );
        val
    }
    let _api_key = required_env("VLLM_API_KEY");
    let _modal_key = required_env("MODAL_KEY");
    let _modal_secret = required_env("MODAL_SECRET");

    // Modal-hosted TensorZero vLLM deployment + Qwen3 model id.
    // Hardcoded because they're part of the test's deployment contract
    // (matching `providers/vllm.rs` and `configs/proxy-vllm.toml`); the
    // `vllm` provider is intentionally not a builtin to avoid the
    // collision risk with self-hosted user `[providers.vllm]` configs.
    const HOSTNAME: &str = "tensorzero--vllm-qwen3-inference-vllm-inference.modal.run";
    const MODEL: &str = "Qwen/Qwen3-1.7B";

    let config = format!(
        r#"
        [providers.vllm]
        hostname = "{HOSTNAME}"
        credentials = [
            {{ type = "bearer", source = "env::VLLM_API_KEY" }},
            {{ type = "header", header = "Modal-Key", source = "env::MODAL_KEY" }},
            {{ type = "header", header = "Modal-Secret", source = "env::MODAL_SECRET" }},
        ]
        special_routes = [
            {{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }},
        ]
    "#
    );

    // Captured against the live Modal vLLM Qwen3 deployment; stable
    // across reruns via the provider-proxy cache (`temperature = 0`).
    // `__HOSTNAME__` / `__MODEL__` are interpolated from the consts
    // above. `gen_ai.provider.name` is the bare `vllm` TOML key (no
    // builtin `provider_name_for` mapping) — pinning it guards the
    // fallthrough path.
    let expected = r#"{
  "resource_spans": [
    {
      "resource": {
        "attributes": {
          "service.name": "nanogateway-otel-e2e",
          "telemetry.sdk.language": "rust",
          "telemetry.sdk.name": "opentelemetry",
          "telemetry.sdk.version": "0.32.0"
        }
      },
      "scope_spans": [
        {
          "scope_name": "nanogateway",
          "scope_version": "",
          "spans": [
            {
              "name": "POST /v1/proxy/vllm",
              "kind": "SPAN_KIND_SERVER",
              "status_code": "STATUS_CODE_OK",
              "attributes": {
                "busy_ns": "<REDACTED>",
                "code.file.path": "<REDACTED>",
                "code.line.number": "<REDACTED>",
                "code.module.name": "tensorzero_otel",
                "http.request.method": "POST",
                "http.response.status_code": 200,
                "http.route": "/v1/proxy/vllm",
                "idle_ns": "<REDACTED>",
                "level": "INFO",
                "network.protocol.version": "1.1",
                "server.address": "127.0.0.1:<REDACTED>",
                "span.type": "web",
                "target": "tensorzero_otel",
                "thread.id": "<REDACTED>",
                "thread.name": "tokio-rt-worker",
                "url.path": "/v1/proxy/vllm/v1/chat/completions",
                "url.scheme": "",
                "user_agent.original": "<REDACTED>"
              },
              "children": [
                {
                  "name": "chat",
                  "kind": "SPAN_KIND_CLIENT",
                  "status_code": "STATUS_CODE_OK",
                  "attributes": {
                    "busy_ns": "<REDACTED>",
                    "code.file.path": "<REDACTED>",
                    "code.line.number": "<REDACTED>",
                    "code.module.name": "nanogateway::upstream",
                    "gen_ai.input.messages": "[{\"role\":\"user\",\"parts\":[{\"type\":\"text\",\"content\":\"Hello from the exact-match test.\"}]}]",
                    "gen_ai.operation.name": "chat",
                    "gen_ai.output.messages": "[{\"role\":\"assistant\",\"parts\":[{\"type\":\"text\",\"content\":\"Hello! I'm ready to help you with your questions. How can I assist you today?\"}],\"finish_reason\":\"stop\"}]",
                    "gen_ai.provider.name": "vllm",
                    "gen_ai.request.max_tokens": 64,
                    "gen_ai.request.model": "__MODEL__",
                    "gen_ai.request.temperature": 0.0,
                    "gen_ai.response.finish_reasons": "[\"stop\"]",
                    "gen_ai.response.id": "<REDACTED>",
                    "gen_ai.response.model": "__MODEL__",
                    "gen_ai.usage.input_tokens": 19,
                    "gen_ai.usage.output_tokens": 20,
                    "http.request.method": "POST",
                    "http.response.status_code": 200,
                    "idle_ns": "<REDACTED>",
                    "level": "INFO",
                    "server.address": "__HOSTNAME__",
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
}"#
    .replace("__HOSTNAME__", HOSTNAME)
    .replace("__MODEL__", MODEL);
    run_otel_exact_match(ExactMatchCase {
        harness: Harness::Python,
        client_module: "vllm_chat_simple",
        required_env_vars: &["VLLM_API_KEY", "MODAL_KEY", "MODAL_SECRET"],
        optional_env_vars: &[],
        // The OpenAI SDK appends `/chat/completions` to its `base_url`,
        // so anchor the subpath at the provider's `/v1` root under
        // `/v1/proxy/`.
        gateway_subpath: "/v1/proxy/vllm/v1",
        client_extra_env: &[],
        extra_masked_attributes: &[],
        config_toml: Some(&config),
        expected: &expected,
    })
    .await;
}

/// SGLang Chat Completions — pins the OTel span tree for the
/// TensorZero-hosted SGLang Qwen3 deployment on Modal. Wire format is
/// OpenAI Chat Completions, so the parser dispatch reuses
/// `openai_chat::parse_response`; this test guards the
/// `sglang` → fallthrough OTel attribute mapping against regressions
/// (no built-in `provider_name_for` entry, so `gen_ai.provider.name`
/// resolves to the bare TOML key `"sglang"`).
///
/// The `expected` span tree below was captured from a real run against
/// the Modal SGLang deployment, the same bootstrapping flow used for
/// the `azure_oss_chat` / `azure_anthropic_messages` Python smoke tests.
#[tokio::test]
async fn test_otel_exact_match_sglang_chat() {
    fn required_env(name: &str) -> String {
        let val = std::env::var(name)
            .unwrap_or_else(|_| panic!("{name} must be set for the SGLang otel exact-match test"));
        assert!(
            !val.is_empty(),
            "{name} must be non-empty for the SGLang otel exact-match test",
        );
        val
    }
    let _api_key = required_env("SGLANG_API_KEY");
    let _modal_key = required_env("MODAL_KEY");
    let _modal_secret = required_env("MODAL_SECRET");

    // Modal-hosted TensorZero SGLang deployment + Qwen3 model id.
    // Hardcoded because they're part of the test's deployment contract
    // (matching `providers/sglang.rs` and `configs/proxy-sglang.toml`);
    // the `sglang` provider is intentionally not a builtin to avoid the
    // collision risk with self-hosted user `[providers.sglang]` configs.
    const HOSTNAME: &str = "tensorzero--sglang-qwen3-inference-sglang-inference.modal.run";

    let config = format!(
        r#"
        [providers.sglang]
        hostname = "{HOSTNAME}"
        credentials = [
            {{ type = "bearer", source = "env::SGLANG_API_KEY" }},
            {{ type = "header", header = "Modal-Key", source = "env::MODAL_KEY" }},
            {{ type = "header", header = "Modal-Secret", source = "env::MODAL_SECRET" }},
        ]
        special_routes = [
            {{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }},
        ]
    "#
    );

    let expected = r#"{
  "resource_spans": [
    {
      "resource": {
        "attributes": {
          "service.name": "nanogateway-otel-e2e",
          "telemetry.sdk.language": "rust",
          "telemetry.sdk.name": "opentelemetry",
          "telemetry.sdk.version": "0.32.0"
        }
      },
      "scope_spans": [
        {
          "scope_name": "nanogateway",
          "scope_version": "",
          "spans": [
            {
              "name": "POST /v1/proxy/sglang",
              "kind": "SPAN_KIND_SERVER",
              "status_code": "STATUS_CODE_OK",
              "attributes": {
                "busy_ns": "<REDACTED>",
                "code.file.path": "<REDACTED>",
                "code.line.number": "<REDACTED>",
                "code.module.name": "tensorzero_otel",
                "http.request.method": "POST",
                "http.response.status_code": 200,
                "http.route": "/v1/proxy/sglang",
                "idle_ns": "<REDACTED>",
                "level": "INFO",
                "network.protocol.version": "1.1",
                "server.address": "127.0.0.1:<REDACTED>",
                "span.type": "web",
                "target": "tensorzero_otel",
                "thread.id": "<REDACTED>",
                "thread.name": "tokio-rt-worker",
                "url.path": "/v1/proxy/sglang/v1/chat/completions",
                "url.scheme": "",
                "user_agent.original": "<REDACTED>"
              },
              "children": [
                {
                  "name": "chat",
                  "kind": "SPAN_KIND_CLIENT",
                  "status_code": "STATUS_CODE_OK",
                  "attributes": {
                    "busy_ns": "<REDACTED>",
                    "code.file.path": "<REDACTED>",
                    "code.line.number": "<REDACTED>",
                    "code.module.name": "nanogateway::upstream",
                    "gen_ai.input.messages": "[{\"role\":\"user\",\"parts\":[{\"type\":\"text\",\"content\":\"Hello from the exact-match test.\"}]}]",
                    "gen_ai.operation.name": "chat",
                    "gen_ai.output.messages": "[{\"role\":\"assistant\",\"parts\":[{\"type\":\"text\",\"content\":\"Hello! I'm ready to help you with your questions. How can I assist you today?\"}],\"finish_reason\":\"stop\"}]",
                    "gen_ai.provider.name": "sglang",
                    "gen_ai.request.max_tokens": 64,
                    "gen_ai.request.model": "Qwen/Qwen3-1.7B",
                    "gen_ai.request.temperature": 0.0,
                    "gen_ai.response.finish_reasons": "[\"stop\"]",
                    "gen_ai.response.id": "<REDACTED>",
                    "gen_ai.response.model": "Qwen/Qwen3-1.7B",
                    "gen_ai.usage.input_tokens": 19,
                    "gen_ai.usage.output_tokens": 20,
                    "http.request.method": "POST",
                    "http.response.status_code": 200,
                    "idle_ns": "<REDACTED>",
                    "level": "INFO",
                    "server.address": "tensorzero--sglang-qwen3-inference-sglang-inference.modal.run",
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
    run_otel_exact_match(ExactMatchCase {
        harness: Harness::Python,
        client_module: "sglang_chat_simple",
        required_env_vars: &["SGLANG_API_KEY", "MODAL_KEY", "MODAL_SECRET"],
        optional_env_vars: &[],
        // The OpenAI SDK appends `/chat/completions` to its `base_url`,
        // so anchor the subpath at the provider's `/v1` root under
        // `/v1/proxy/`.
        gateway_subpath: "/v1/proxy/sglang/v1",
        client_extra_env: &[],
        extra_masked_attributes: &[],
        config_toml: Some(&config),
        expected,
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_url_path_project_basic() {
        assert_eq!(
            redact_url_path_project(
                "/v1/proxy/gcp_vertex/v1/projects/my-proj-123/locations/us-central1/publishers/google/models/gemini-2.5-flash:generateContent",
            ),
            "/v1/proxy/gcp_vertex/v1/projects/<REDACTED>/locations/us-central1/publishers/google/models/gemini-2.5-flash:generateContent",
        );
    }

    #[test]
    fn redact_url_path_project_passes_through_unaffected_paths() {
        // No `/projects/` segment — paths from OpenAI/Anthropic/Together
        // should be asserted byte-for-byte without modification.
        let openai = "/v1/proxy/openai/v1/chat/completions";
        assert_eq!(redact_url_path_project(openai), openai);
        let anthropic = "/v1/proxy/anthropic/v1/messages";
        assert_eq!(redact_url_path_project(anthropic), anthropic);
    }

    #[test]
    fn redact_url_path_project_trailing_id() {
        // Defensive: `/projects/<id>` with no trailing segment still
        // redacts the id rather than falling through.
        assert_eq!(
            redact_url_path_project("/v1/projects/proj-abc"),
            "/v1/projects/<REDACTED>",
        );
    }
}
