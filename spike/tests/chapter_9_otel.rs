//! # Chapter 9 — OTEL: the canonical call powers observability export
//!
//! Chapter 8 built the converter: wire ↔ `UnifiedCall`/`UnifiedResponse`. This chapter rides that
//! intermediate in the OTHER direction — **Unified → an OpenInference LLM span → an OTEL Service** —
//! to show its *observability* value: normalize any wire format once, export once. We don't pull in
//! the OpenTelemetry SDK; the point is the WIRING. The span carries the
//! [OpenInference](https://github.com/Arize-ai/openinference) LLM semantic-convention attribute
//! names, so a real OTLP exporter would `set_attribute` each key verbatim.
//!
//! The shape (revised): a dedicated **`unified` plugin** parses BOTH the request and the answer
//! through the provider adapter ONCE and publishes the canonical `UnifiedCall`/`UnifiedResponse`
//! (the core `ContextUpdate` variants). **`otel` CONSUMES that canonical state** — it never
//! re-parses the wire — maps canonical → OpenInference, and hands the span to the **OTEL Service**
//! (a port whose backend — console / OTLP / in-memory — decides what to do with it). `otel`
//! REQUIRES the `unified` capability, so `[plugins.otel]` without `[plugins.unified]` refuses to
//! build, and the composer runs `unified` first. ONE mapping serves every provider, because the
//! canonical shape is vendor-neutral. `serve` names nothing about OTEL.

use spike::scenarios::{cassette, execute, Drive, Upstream};

/// **Export a call as an OpenInference span.** An Anthropic call with usage produces a span whose
/// OpenInference attributes carry the model, the prompt (role-tagged, indexed), the answer text,
/// and the token counts — all read off the canonical state `unified` published. Asserted the SAME
/// generic way as `usage`: the span rides the open `Extensions` map as a `ContextValue`, read by
/// `kind` + a JSON subset of the attribute map (no plugin-specific harness field). The OTEL Service
/// (console backend) also consumes the span on this run; the export side is the same port.
#[tokio::test]
async fn otel_exports_the_call_as_an_openinference_span() {
    let config = r#"
[providers.anthropic]

[plugins.otel]   # auto-enables `unified` (its canonical-data producer) — no manual wiring
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  body: '{"model":"claude-opus-4-8","messages":[{"role":"user","content":"capital of Japan?"}]}'
upstream:
  status: 200
  body: '{"role":"assistant","content":[{"type":"text","text":"Tokyo"}],"usage":{"input_tokens":31,"output_tokens":8}}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  extension:
    kind: "otel.span/v1"
    value:
      "openinference.span.kind": "LLM"
      "llm.model_name": "claude-opus-4-8"
      "llm.input_messages.0.message.role": "user"
      "llm.input_messages.0.message.content": "capital of Japan?"
      "output.value": "Tokyo"
      "llm.token_count.prompt": 31
      "llm.token_count.completion": 8
      "llm.token_count.total": 39
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
    // Over a real socket too — the span reads back across the wire (the post-effect plane runs
    // the same on the HTTP server path; the shared step log carries the `otel.span/v1` value).
    execute(Drive::OverHttp, Upstream::Mock, config, scenario).await;
}

/// **A streamed call exports the SAME span — token counts and all.** The realistic wire shape: the
/// `unified` plugin reassembles the streamed answer's usage (input on `message_start`, cumulative
/// output on the final `message_delta`) into the canonical `UnifiedResponse`, so `otel` reads
/// tokens off it exactly as for a unary answer. The ONE canonical→OpenInference mapping serves both
/// shapes — the post-effect plane never knows it was a stream. (This mock SSE mirrors the real
/// Anthropic streaming shape the cassette below records.)
#[tokio::test]
async fn otel_exports_a_streaming_call_as_a_span() {
    let config = r#"
[providers.anthropic]

[plugins.otel]   # auto-enables `unified` (its canonical-data producer) — no manual wiring
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  body: '{"model":"claude-opus-4-8","stream":true,"messages":[{"role":"user","content":"capital of Japan?"}]}'
upstream:
  status: 200
  headers: { content-type: text/event-stream }
  body: |
    event: message_start
    data: {"type":"message_start","message":{"id":"msg_1","usage":{"input_tokens":31,"output_tokens":1}}}

    event: content_block_delta
    data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Tokyo"}}

    event: message_delta
    data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":8}}

expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  extension:
    kind: "otel.span/v1"
    value:
      "openinference.span.kind": "LLM"
      "llm.model_name": "claude-opus-4-8"
      "llm.input_messages.0.message.role": "user"
      "llm.input_messages.0.message.content": "capital of Japan?"
      "output.value": "Tokyo"
      "llm.token_count.prompt": 31
      "llm.token_count.completion": 8
      "llm.token_count.total": 39
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
}

/// **A non-2xx answer exports no span.** An error page isn't a completed LLM call — `unified`
/// canonicalizes only a 2xx answer, so there's no canonical response for `otel` to read and no
/// span is emitted. The gateway relays the `429` verbatim. (Negative twin of the positive export;
/// also proves `otel` no-ops safely when canonical state is absent, rather than erroring.)
#[tokio::test]
async fn a_non_2xx_answer_exports_no_span() {
    let config = r#"
[providers.anthropic]

[plugins.otel]   # auto-enables `unified` (its canonical-data producer) — no manual wiring
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  body: '{"model":"claude-opus-4-8","messages":[{"role":"user","content":"capital of Japan?"}]}'
upstream:
  status: 429
  body: '{"type":"error","error":{"type":"rate_limit"}}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages, status: 429 }
  no_extension: "otel.span/v1"
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
}

/// **Cassette — a span off a REAL, replayed answer.** The chapter's real-provider stage: a real
/// Anthropic call recorded once and replayed; `unified` canonicalizes the replayed answer and
/// `otel` spans it — the model, the prompt, the real answer text, and the REAL recorded token
/// counts. Proves the whole canonical→span→service plane runs on a cassette HIT, not just a
/// hand-written mock body. No `upstream:` — the cassette IS the upstream.
#[tokio::test]
async fn cassette_span_from_a_real_replayed_answer() {
    let config = r#"
[providers.anthropic]

[plugins.otel]   # auto-enables `unified` (its canonical-data producer) — no manual wiring

[[credentials]]
provider = "anthropic"
env      = "ANTHROPIC_API_KEY"

[plugins.recorder.backend]
kind = "filesystem"
dir  = "tests/fixtures/cassettes"
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { tensorzero-vcr: otel-real-unary, anthropic-version: "2023-06-01" }
  body: '{"model":"claude-haiku-4-5-20251001","max_tokens":16,"messages":[{"role":"user","content":"What is the capital of Japan? Answer in one word."}]}'
expect:
  body: Tokyo
  extension:
    kind: "otel.span/v1"
    value:
      "openinference.span.kind": "LLM"
      "llm.model_name": "claude-haiku-4-5-20251001"
      "output.value": "Tokyo"
      "llm.token_count.prompt": 19
      "llm.token_count.completion": 4
      "llm.token_count.total": 23
"#;
    cassette(config, scenario).await;
}

/// **Cassette — a span off a real *streamed* answer.** The canonical real streaming call (the
/// Tokyo/Japan prompt, streamed): a real Anthropic SSE answer recorded chunk-for-chunk, replayed;
/// `unified` reassembles its usage and `otel` spans it with the REAL token counts — proving
/// streaming spans carry tokens end-to-end on a HIT. Fixture recorded locally on first MISS.
#[tokio::test]
async fn cassette_span_from_a_real_streamed_answer() {
    let config = r#"
[providers.anthropic]

[plugins.otel]   # auto-enables `unified` (its canonical-data producer) — no manual wiring

[[credentials]]
provider = "anthropic"
env      = "ANTHROPIC_API_KEY"

[plugins.recorder.backend]
kind = "filesystem"
dir  = "tests/fixtures/cassettes"
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { tensorzero-vcr: otel-real-stream, anthropic-version: "2023-06-01" }
  body: '{"model":"claude-haiku-4-5-20251001","max_tokens":16,"stream":true,"messages":[{"role":"user","content":"What is the capital of Japan? Answer in one word."}]}'
expect:
  body: Tokyo
  extension:
    kind: "otel.span/v1"
    value:
      "openinference.span.kind": "LLM"
      "llm.model_name": "claude-haiku-4-5-20251001"
      "output.value": "Tokyo"
      "llm.token_count.prompt": 19
      "llm.token_count.completion": 4
      "llm.token_count.total": 23
"#;
    cassette(config, scenario).await;
}
