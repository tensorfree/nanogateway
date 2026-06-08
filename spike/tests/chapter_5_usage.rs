//! # Chapter 5 — Usage: read what the call used, off the answer (the post-effect plane)
//!
//! Chapters 1–4 all act BEFORE the upstream is dialed (resolve, auth, delegation,
//! credentials). Usage is the first concern that lives in the **answer** — so it runs
//! *after* `EFFECT`, the one special stage where the request becomes a response. `serve`
//! tees the streamed response once and, at end-of-stream, runs whatever the composition
//! put after `EFFECT`. `serve` names no plugin: `usage` rides that part of the chain
//! exactly as `resolve` rides the part before it.
//!
//! These are ordinary scenarios. The post-effect value is asserted **generically** — by
//! the plugin's own `ContextValue` (`extension: { kind: "usage.value/v1", value: {…} }`),
//! the same matcher `cost` uses — so the harness names no plugin (it's frozen like the
//! core). No injected sink, no per-plugin assertion: `usage` puts a `UsageValue` on the
//! `Extensions` map, recorded into the served run's step log; the harness reads it back
//! by kind + JSON.

use spike::scenarios::{
    assert_response_precedes_post_effect, assert_stream_error_releases_observer, cassette, execute,
    Drive, Upstream,
};

/// **Unary** (non-streamed) JSON answer — the simplest shape. The answer flows through
/// `serve`; after `EFFECT`, `usage` reads `31 in / 8 out` off it (delegating to the
/// provider's wire format) and puts it on the context. Asserted by the plugin's own
/// value, generically. Run **in-process AND over a real socket** — proving the post-effect
/// value reads back across the wire too (the gateway records its steps into a log the
/// harness shares, the same shared-`Arc` seam the dial recorder uses).
#[tokio::test]
async fn unary_usage_is_extracted() {
    let config = "[providers.anthropic]\n[plugins.usage]\n";
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  body: '{"model":"claude-opus-4-8","messages":[]}'
upstream:
  status: 200
  body: '{"role":"assistant","content":[{"type":"text","text":"Tokyo"}],"usage":{"input_tokens":31,"output_tokens":8}}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  extension: { kind: "usage.value/v1", value: { tokens_in: 31, tokens_out: 8 } }
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
    execute(Drive::OverHttp, Upstream::Mock, config, scenario).await;
}

/// **Streaming** SSE answer — the realistic shape. A real Anthropic streamed answer flows
/// through `serve`; at end-of-stream `usage` reads `17 in / 5 out` off it. Input rides
/// `message_start`, the cumulative output the final `message_delta` — chunk boundaries
/// don't matter (the tee reassembles). Same generic assertion, different wire shape.
#[tokio::test]
async fn streaming_usage_is_extracted() {
    let config = "[providers.anthropic]\n[plugins.usage]\n";
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  body: '{"model":"claude-haiku-4-5-20251001","stream":true,"messages":[]}'
upstream:
  status: 200
  headers: { content-type: text/event-stream }
  body: |
    event: message_start
    data: {"type":"message_start","message":{"id":"msg_1","usage":{"input_tokens":17,"output_tokens":1}}}

    event: content_block_delta
    data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Tokyo"}}

    event: message_delta
    data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}

expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  extension: { kind: "usage.value/v1", value: { tokens_in: 17, tokens_out: 5 } }
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
}

/// **Cassette — usage extracted from a real, replayed answer.** Stage two of the chapter:
/// the same `usage` plugin, but the answer is a *real* Anthropic response recorded once
/// and replayed forever (committed under `tests/fixtures/cassettes/`). No `upstream:` —
/// the cassette IS the upstream; the gateway injects its real key from
/// `[[credentials]] env = "ANTHROPIC_API_KEY"` to record, replays hermetically after.
/// Proves the post-effect plane runs on a cassette HIT: `usage.value/v1` is extracted off the
/// **replayed** answer, exactly as off a live one.
#[tokio::test]
async fn cassette_usage_from_a_real_replayed_answer() {
    let config = r#"
[providers.anthropic]

[plugins.usage]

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
  headers: { tensorzero-vcr: usage-real-unary, anthropic-version: "2023-06-01" }
  body: '{"model":"claude-haiku-4-5-20251001","max_tokens":16,"messages":[{"role":"user","content":"What is the capital of Japan? Answer in one word."}]}'
expect:
  body: Tokyo
  extension: { kind: "usage.value/v1", value: { tokens_in: 19, tokens_out: 4 } }   # the REAL recorded counts
"#;
    cassette(config, scenario).await;
}

/// **Cassette — usage off a real *streamed* answer.** Same plugin, the streaming wire
/// shape: a real Anthropic SSE response recorded chunk-for-chunk and replayed. Proves
/// usage is reassembled from the streamed events on a cassette HIT (input on
/// `message_start`, cumulative output on the final `message_delta`) — chunk boundaries
/// preserved, no network.
#[tokio::test]
async fn cassette_usage_from_a_real_streamed_answer() {
    let config = r#"
[providers.anthropic]

[plugins.usage]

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
  headers: { tensorzero-vcr: usage-real-stream, anthropic-version: "2023-06-01" }
  body: '{"model":"claude-haiku-4-5-20251001","max_tokens":16,"stream":true,"messages":[{"role":"user","content":"What is the capital of Japan? Answer in one word."}]}'
expect:
  extension: { kind: "usage.value/v1", value: { tokens_in: 19, tokens_out: 4 } }   # reassembled from the REAL streamed events
"#;
    cassette(config, scenario).await;
}

/// **The response returns BEFORE post-effect runs — post-effect is async.** The whole
/// point of the post-effect plane being *off the response path*: the client gets its answer
/// the instant the upstream is done; usage/recording/pricing run as a background callback,
/// never taxing latency. Proven directly: right after `serve` returns (body not yet
/// drained), no `usage.value/v1` extension exists; only after draining + awaiting does it
/// appear. (Were post-effect synchronous, the answer would wait on it.)
#[tokio::test]
async fn the_response_returns_before_post_effect_runs() {
    let config = "[providers.anthropic]\n[plugins.usage]\n";
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  body: '{"model":"claude-opus-4-8","messages":[]}'
upstream:
  status: 200
  body: '{"usage":{"input_tokens":11,"output_tokens":7}}'
"#;
    assert_response_precedes_post_effect(config, scenario).await;
}

/// **A mid-stream upstream error suppresses post-effect — and never hangs the observer.**
/// The body breaks after one chunk; `usage` must NOT record (a truncated stream isn't a
/// completed call), and the completion signal must still fire (a broken stream that dropped
/// it would hang an observer — the bug this guards).
#[tokio::test]
async fn a_mid_stream_error_suppresses_usage_and_releases_the_observer() {
    let config = "[providers.anthropic]\n[plugins.usage]\n";
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  body: '{"model":"claude-opus-4-8","messages":[]}'
"#;
    assert_stream_error_releases_observer(config, scenario).await;
}

/// A non-2xx answer records **no usage** — an error page carries no canonical usage, and
/// a transient failure must not be attributed as spend. The gateway relays the `429`
/// verbatim; the post-effect chain produces no `usage.value/v1` extension. (Status-gating is
/// a provider-shaped simplification, not a law — billing is about what was *consumed*;
/// for these providers an error body has no usage to read. See the tour.)
#[tokio::test]
async fn non_2xx_answer_records_no_usage() {
    let config = "[providers.anthropic]\n[plugins.usage]\n";
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  body: '{"model":"claude-opus-4-8","messages":[]}'
upstream:
  status: 429
  body: '{"type":"error","error":{"type":"rate_limit"}}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages, status: 429 }
  no_extension: "usage.value/v1"
"#;
    // Both fronts — the `no_extension` (absence) assertion reads the step log over the
    // socket too, exactly like the positive cases.
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
    execute(Drive::OverHttp, Upstream::Mock, config, scenario).await;
}

// ── A second provider just "slots in" — the seam holds ──────────────────────────
// Per-provider usage extraction lives in the WIRE ADAPTER, so a second provider needs no plugin
// change: it implements `extract_usage` on its own adapter and the vendor-agnostic `usage` plugin
// works unchanged. OpenAI reports `prompt_tokens`/`completion_tokens` (vs Anthropic's
// `input_tokens`/`output_tokens`); the `OpenAiChatCompletions` adapter owns that difference, and
// the SAME `usage.value/v1` value comes out. (This is the additivity claim cashed in for a second
// vendor — it is the adapter seam doing what it promised, not a new capability.)

/// **OpenAI usage is extracted by the adapter** — `prompt_tokens`/`completion_tokens` → the same
/// `usage.value/v1`, zero plugin change.
#[tokio::test]
async fn openai_usage_is_extracted_by_the_adapter() {
    let config = r#"
[providers.openai]

[plugins.usage]
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/openai/v1/chat/completions
  body: '{"model":"gpt-5","messages":[]}'
upstream:
  status: 200
  body: '{"choices":[{"message":{"role":"assistant","content":"hi"}}],"usage":{"prompt_tokens":42,"completion_tokens":13}}'
expect:
  forward: { host: api.openai.com, path: /v1/chat/completions }
  extension: { kind: "usage.value/v1", value: { tokens_in: 42, tokens_out: 13 } }
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
    execute(Drive::OverHttp, Upstream::Mock, config, scenario).await;
}

/// **Streaming usage, OpenAI shape.** With `stream_options.include_usage`, OpenAI sends a trailing
/// chunk whose `usage` is populated while `choices` is empty. The adapter finds it; the post-effect
/// plane is none the wiser it was a stream.
#[tokio::test]
async fn openai_streaming_usage_is_extracted() {
    let config = r#"
[providers.openai]

[plugins.usage]
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/openai/v1/chat/completions
  body: '{"model":"gpt-5","messages":[],"stream":true}'
upstream:
  status: 200
  headers: { content-type: text/event-stream }
  body: |
    data: {"choices":[{"delta":{"content":"hi"}}]}

    data: {"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":2}}

    data: [DONE]

expect:
  forward: { host: api.openai.com, path: /v1/chat/completions }
  extension: { kind: "usage.value/v1", value: { tokens_in: 7, tokens_out: 2 } }
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
}
