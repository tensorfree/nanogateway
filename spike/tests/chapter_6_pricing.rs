//! # Chapter 6 — Pricing: `cost = usage × rates`
//!
//! The "how cheap is an additive plugin?" chapter. `pricing` is a new module + a new
//! plugin file; **nothing in `core/`, the gateway, the composer, the pipeline — or the
//! test harness — changed.** Its one link to Chapter 5 is a *declared* capability:
//! `pricing` **requires** `usage.extracted`, so the architecture enforces the
//! dependency for free — **presence** (configure `pricing` without `usage` → the build
//! REFUSES) and **order** (the composer runs `pricing` after `usage`, same Stage). `cost`
//! rides the chain as a plugin-defined `Extension`, asserted by its own `ContextValue`
//! (`extension: { kind: "pricing.cost", … }`) — the same generic matcher `usage` uses.

use spike::scenarios::{cassette, execute, refuses_to_build, Drive, Upstream};

/// **The capability edge, enforced at build.** `pricing` requires `usage.extracted`;
/// with no `usage` to provide it, the gateway REFUSES to start — the dependency is
/// declared (one `requires` line), not wired. A misconfigured gateway never boots.
#[test]
fn pricing_without_usage_refuses_to_build() {
    let config = r#"
[providers.anthropic]

[plugins.pricing]

[[plugins.pricing.rates]]
deployment      = "claude-opus-4-8@anthropic"
input_per_mtok  = 15.0
output_per_mtok = 75.0
"#;
    refuses_to_build(config, "usage.extracted");
}

/// End-to-end: `usage` reads `17 in / 5 out`, then `pricing` prices it at the
/// `claude-opus-4-8@anthropic` rate ($15 / $75 per Mtok) → **630µ$** (= 17×15 + 5×75),
/// carried as the `pricing.cost` Extension. Asserted by VALUE, generically.
#[tokio::test]
async fn cost_is_usage_times_rates() {
    let config = r#"
[providers.anthropic]

[plugins.usage]

[plugins.pricing]

[[plugins.pricing.rates]]
deployment      = "claude-opus-4-8@anthropic"
input_per_mtok  = 15.0
output_per_mtok = 75.0
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  body: '{"model":"claude-opus-4-8","messages":[]}'
upstream:
  status: 200
  body: '{"usage":{"input_tokens":17,"output_tokens":5}}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  extension: { kind: "pricing.cost", value: { micro_usd: 630 } }   # 17×$15 + 5×$75 per Mtok
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
    // Over a real socket too — the cost Extension reads back across the wire (same shared step
    // log the dial recorder uses), proving the post-effect plane survives the transport boundary.
    execute(Drive::OverHttp, Upstream::Mock, config, scenario).await;
}

/// **Streaming cost.** The realistic wire shape: usage is reassembled from a streamed SSE answer
/// (input on `message_start`, cumulative output on the final `message_delta`), then `pricing`
/// prices it — `17×$15 + 5×$75 = 630µ$`, same as unary. Proves `usage → pricing` composes on a
/// stream, where the post-effect plane sees the full reassembled answer, not the chunks.
#[tokio::test]
async fn streaming_cost_is_usage_times_rates() {
    let config = r#"
[providers.anthropic]

[plugins.usage]

[plugins.pricing]

[[plugins.pricing.rates]]
deployment      = "claude-opus-4-8@anthropic"
input_per_mtok  = 15.0
output_per_mtok = 75.0
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  body: '{"model":"claude-opus-4-8","stream":true,"messages":[]}'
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
  extension: { kind: "pricing.cost", value: { micro_usd: 630 } }
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
}

/// A deployment with **no rate** records no cost (don't guess) — usage is still
/// extracted, but `pricing` stays silent. Graceful, like a missing credential.
#[tokio::test]
async fn no_rate_for_the_deployment_records_no_cost() {
    let config = r#"
[providers.anthropic]

[plugins.usage]

[plugins.pricing]

[[plugins.pricing.rates]]
deployment      = "claude-opus-4-8@anthropic"
input_per_mtok  = 15.0
output_per_mtok = 75.0
"#;
    // haiku has no rate configured → usage extracted, but no cost.
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  body: '{"model":"claude-haiku-4-5","messages":[]}'
upstream:
  status: 200
  body: '{"usage":{"input_tokens":31,"output_tokens":8}}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  extension:    { kind: "usage.value/v1", value: { tokens_in: 31 } }   # usage still extracted
  no_extension: "pricing.cost"                                     # …but no cost row
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
}

/// **Cassette — cost off a real, replayed answer.** Stage two: the full `usage → pricing`
/// post-effect chain on a *real* Anthropic answer recorded once and replayed. No
/// `upstream:` — the cassette IS the upstream; the gateway injects its real key to record,
/// then replays hermetically. Proves cost is computed from the **real** recorded usage
/// (19 in / 4 out) at the haiku rate, on a cassette HIT.
#[tokio::test]
async fn cassette_cost_from_a_real_replayed_answer() {
    let config = r#"
[providers.anthropic]

[plugins.usage]

[plugins.pricing]

[[plugins.pricing.rates]]
deployment      = "claude-haiku-4-5-20251001@anthropic"
input_per_mtok  = 1.0
output_per_mtok = 5.0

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
  headers: { tensorzero-vcr: pricing-real-unary, anthropic-version: "2023-06-01" }
  body: '{"model":"claude-haiku-4-5-20251001","max_tokens":16,"messages":[{"role":"user","content":"What is the capital of Japan? Answer in one word."}]}'
expect:
  body: Tokyo
  extension: { kind: "pricing.cost", value: { micro_usd: 39 } }   # 19×$1 + 4×$5 per Mtok, off the REAL recorded usage
"#;
    cassette(config, scenario).await;
}

/// **Cassette — cost off a real *streamed* answer.** Same `usage → pricing` chain, the streaming
/// wire shape: a real Anthropic SSE answer recorded chunk-for-chunk, replayed, and priced from the
/// reassembled usage on a cassette HIT. Fixture recorded locally on first MISS, then committed.
#[tokio::test]
async fn cassette_cost_from_a_real_streamed_answer() {
    let config = r#"
[providers.anthropic]

[plugins.usage]

[plugins.pricing]

[[plugins.pricing.rates]]
deployment      = "claude-haiku-4-5-20251001@anthropic"
input_per_mtok  = 1.0
output_per_mtok = 5.0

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
  headers: { tensorzero-vcr: pricing-real-stream, anthropic-version: "2023-06-01" }
  body: '{"model":"claude-haiku-4-5-20251001","max_tokens":16,"stream":true,"messages":[{"role":"user","content":"What is the capital of Japan? Answer in one word."}]}'
expect:
  extension: { kind: "pricing.cost", value: { micro_usd: 39 } }   # 19×$1 + 4×$5 per Mtok, off the REAL reassembled usage
"#;
    cassette(config, scenario).await;
}

/// **Cost follows for a second provider for free.** Once OpenAI usage is extracted by its adapter
/// (see ch5 `openai_usage_is_extracted_by_the_adapter`), `cost = usage × rates` works with no
/// pricing-plugin change — only a rate row for `gpt-5@openai`: 42×$2.50 + 13×$10 per Mtok =
/// **235µ$**. The additivity claim, cashed in for pricing across vendors.
#[tokio::test]
async fn openai_cost_is_usage_times_rates() {
    let config = r#"
[providers.openai]

[plugins.usage]

[plugins.pricing]

[[plugins.pricing.rates]]
deployment      = "gpt-5@openai"
input_per_mtok  = 2.5
output_per_mtok = 10.0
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
  extension: { kind: "pricing.cost", value: { micro_usd: 235 } }
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
}
