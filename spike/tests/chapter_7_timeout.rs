//! # Chapter 7 — Timeout: a per-call deadline, chosen by CEL, enforced at the Effect
//!
//! The first chapter to push *in-flight control* — and the first to drive behavior with
//! the **same CEL** authz uses, but over `target.{provider,model}` instead of identity.
//! A `[[plugins.timeout.rules]]` rule picks a deadline per deployment; the plugin sets a
//! generic `Deadline` on the context (pre-effect); the **core enforces it at the EFFECT** —
//! the upstream call is the thing that can hang, so past the deadline it's cut off with a
//! `504`. *Mechanism* (the `Deadline`, the cut-off) is the core's; *policy* (which call,
//! how long) is the plugin's.
//!
//! Tests prove three things, all deterministically: (1) CEL **selects** the right deadline
//! (asserted by value via the generic `extension` matcher — no timeout need fire); (2) the
//! deadline **fires** on a hanging upstream → `504`, under a **paused clock** so it's
//! instant and non-flaky (no real sleep); (3) an unmatched call gets **no** deadline.

use spike::scenarios::{
    assert_serve_times_out, assert_streaming_body_cut_off_at_deadline, cassette, execute,
    refuses_to_build, Drive, Upstream,
};

/// **CEL selects the deadline — by model AND by provider.** Three rules across two
/// providers: a specific model (`opus` → 30s), a whole *different* provider (`openai` →
/// 60s), and a provider-wide fallback (`anthropic` → 5s). One config discriminates on both
/// axes. Asserted by *value* via the generic `extension` matcher (`core.deadline` `{millis}`)
/// — the same matcher `usage`/`cost` use, so the harness names no plugin; no timeout need
/// fire to prove the policy resolved. First match wins (rule order).
#[tokio::test]
async fn cel_chooses_the_deadline_by_model_and_provider() {
    let config = r#"
[providers.anthropic]

[providers.openai]

[plugins.timeout]

[[plugins.timeout.rules]]                 # a specific MODEL
cel   = 'target.model == "claude-opus-4-8"'
after = "30s"

[[plugins.timeout.rules]]                 # a whole different PROVIDER
cel   = 'target.provider == "openai"'
after = "60s"

[[plugins.timeout.rules]]                 # provider-wide fallback
cel   = 'target.provider == "anthropic"'
after = "5s"
"#;
    // anthropic opus → first rule (model) → 30s.
    let opus = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  body: '{"model":"claude-opus-4-8","messages":[]}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  extension: { kind: "core.deadline", value: { millis: 30000 } }
"#;
    execute(Drive::InProcess, Upstream::Mock, config, opus).await;
    // …and over a real socket — the deadline is selected the same on the HTTP server path.
    execute(Drive::OverHttp, Upstream::Mock, config, opus).await;

    // anthropic haiku → not opus, falls through to the anthropic provider rule → 5s.
    let haiku = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  body: '{"model":"claude-haiku-4-5","messages":[]}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  extension: { kind: "core.deadline", value: { millis: 5000 } }
"#;
    execute(Drive::InProcess, Upstream::Mock, config, haiku).await;

    // a DIFFERENT provider entirely → the openai rule → 60s. Same CEL, different axis.
    let openai = r#"
request:
  method: POST
  path: /v1/proxy/openai/v1/chat/completions
  body: '{"model":"gpt-5.5","messages":[]}'
expect:
  forward: { host: api.openai.com, path: /v1/chat/completions }
  extension: { kind: "core.deadline", value: { millis: 60000 } }
"#;
    execute(Drive::InProcess, Upstream::Mock, config, openai).await;
}

/// **CEL is a real expression language — including regex `matches()`.** The same engine as authz, so
/// a timeout rule matches a model FAMILY by regex: `claude-opus-4-8` matches `^claude-(opus|sonnet)`
/// → the 30s rule; a haiku model doesn't → untimed. Backs the tour's CEL-regex showcase.
#[tokio::test]
async fn cel_regex_matches_a_model_family() {
    let config = r#"
[providers.anthropic]

[plugins.timeout]

[[plugins.timeout.rules]]
cel   = 'target.model.matches("^claude-(opus|sonnet)")'
after = "30s"
"#;
    let opus = r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages, body: '{"model":"claude-opus-4-8","messages":[]}' }
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  extension: { kind: "core.deadline", value: { millis: 30000 } }
"#;
    execute(Drive::InProcess, Upstream::Mock, config, opus).await;

    // a haiku model does NOT match the family regex → no rule applies → untimed
    let haiku = r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages, body: '{"model":"claude-haiku-4-5","messages":[]}' }
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  no_extension: "core.deadline"
"#;
    execute(Drive::InProcess, Upstream::Mock, config, haiku).await;
}

/// **The deadline fires — a hanging upstream is cut off → 504.** Run under a **paused
/// clock**: the upstream never responds, so tokio auto-advances the clock to the 100ms
/// deadline and the gateway returns `504` — deterministic and instant, no real sleep.
#[tokio::test(start_paused = true)]
async fn a_slow_upstream_is_cut_off_at_the_deadline() {
    let config = r#"
[providers.anthropic]

[plugins.timeout]

[[plugins.timeout.rules]]
cel   = 'target.provider == "anthropic"'
after = "100ms"
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  body: '{"model":"claude-opus-4-8","messages":[]}'
"#;
    assert_serve_times_out(config, scenario).await;
}

/// **The deadline bounds the whole stream, not just the headers.** An upstream that
/// answers headers + a first chunk instantly then hangs the body would slip a
/// headers-only timeout; the whole-call deadline cuts it off mid-stream. Paused clock, so
/// it's instant and the test finishing at all proves the body was bounded.
#[tokio::test(start_paused = true)]
async fn the_deadline_bounds_a_hanging_body_not_just_headers() {
    let config = r#"
[providers.anthropic]

[plugins.timeout]

[[plugins.timeout.rules]]
cel   = 'target.provider == "anthropic"'
after = "100ms"
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  body: '{"model":"claude-opus-4-8","messages":[]}'
"#;
    assert_streaming_body_cut_off_at_deadline(config, scenario).await;
}

/// **A streamed answer that completes WITHIN the deadline is delivered untouched.** The
/// cut-off tests prove the deadline *fires* on a hang; this proves it doesn't fire on a normal
/// stream — the deadline is set (`core.deadline` present), the SSE answer streams to completion,
/// and the body is delivered. The happy-path twin of the body-bounded cut-off.
#[tokio::test]
async fn a_streaming_answer_within_the_deadline_is_delivered() {
    let config = r#"
[providers.anthropic]

[plugins.timeout]

[[plugins.timeout.rules]]
cel   = 'target.provider == "anthropic"'
after = "30s"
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
    event: content_block_delta
    data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Tokyo"}}

    event: message_delta
    data: {"type":"message_delta","delta":{"stop_reason":"end_turn"}}

expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  body: Tokyo
  extension: { kind: "core.deadline", value: { millis: 30000 } }
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
}

/// **No matching rule → no deadline** — CEL gates *which* calls are timed. A rule scoped to
/// `opus` leaves a `haiku` call untimed: no `core.deadline` extension at all.
#[tokio::test]
async fn an_unmatched_call_gets_no_deadline() {
    let config = r#"
[providers.anthropic]

[plugins.timeout]

[[plugins.timeout.rules]]
cel   = 'target.model == "claude-opus-4-8"'
after = "1s"
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  body: '{"model":"claude-haiku-4-5","messages":[]}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  no_extension: "core.deadline"
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
}

/// **A provider-wide deadline applies even with NO extractable model.** A byte-blind or
/// malformed body (no `model`) must still hit a provider-level rule — the deadline keys on
/// the resolved provider, not on the model. (Regression guard: an earlier version skipped
/// entirely when the model was absent, letting such calls bypass a provider-level deadline.)
#[tokio::test]
async fn provider_wide_deadline_applies_without_a_model() {
    let config = r#"
[providers.anthropic]

[plugins.timeout]

[[plugins.timeout.rules]]
cel   = 'target.provider == "anthropic"'
after = "5s"
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  body: '{"messages":[]}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  extension: { kind: "core.deadline", value: { millis: 5000 } }
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
}

/// **Fail fast at build, never at request time.** An invalid CEL predicate and an
/// unparseable duration each REFUSE to build — a misconfigured deadline can't reach
/// production as a runtime surprise.
#[test]
fn invalid_cel_refuses_to_build() {
    let config = r#"
[providers.anthropic]

[plugins.timeout]

[[plugins.timeout.rules]]
cel   = 'target.model =='
after = "30s"
"#;
    refuses_to_build(config, "invalid CEL");
}

#[test]
fn bad_duration_refuses_to_build() {
    let config = r#"
[providers.anthropic]

[plugins.timeout]

[[plugins.timeout.rules]]
cel   = 'true'
after = "soon"
"#;
    refuses_to_build(config, "unknown duration");
}

/// **Cassette — a deadline is still SET on a replayed call** (it just doesn't fire, since a
/// replay is instant). A real Anthropic call recorded once under a generous 30s rule; on
/// replay the `timeout` plugin still runs pre-effect and sets the `core.deadline`, and the
/// answer is served. Proves the in-flight policy composes with record/replay. No `upstream:`.
#[tokio::test]
async fn cassette_deadline_set_on_a_replayed_call() {
    let config = r#"
[providers.anthropic]

[plugins.timeout]

[[plugins.timeout.rules]]
cel   = 'target.provider == "anthropic"'
after = "30s"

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
  headers: { tensorzero-vcr: timeout-real-unary, anthropic-version: "2023-06-01" }
  body: '{"model":"claude-haiku-4-5-20251001","max_tokens":16,"messages":[{"role":"user","content":"What is the capital of Japan? Answer in one word."}]}'
expect:
  body: Tokyo
  extension: { kind: "core.deadline", value: { millis: 30000 } }   # set pre-effect, even on a HIT
"#;
    cassette(config, scenario).await;
}

/// **Cassette — a deadline set on a replayed *streamed* call.** Same in-flight policy, the
/// streaming wire shape: a real Anthropic SSE answer recorded then replayed; the `timeout` plugin
/// still sets `core.deadline` pre-effect on the HIT and the streamed answer is served. Fixture
/// recorded locally on first MISS, then committed.
#[tokio::test]
async fn cassette_deadline_set_on_a_replayed_streamed_call() {
    let config = r#"
[providers.anthropic]

[plugins.timeout]

[[plugins.timeout.rules]]
cel   = 'target.provider == "anthropic"'
after = "30s"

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
  headers: { tensorzero-vcr: timeout-real-stream, anthropic-version: "2023-06-01" }
  body: '{"model":"claude-haiku-4-5-20251001","max_tokens":16,"stream":true,"messages":[{"role":"user","content":"What is the capital of Japan? Answer in one word."}]}'
expect:
  body: Tokyo
  extension: { kind: "core.deadline", value: { millis: 30000 } }   # set pre-effect, even on a streamed HIT
"#;
    cassette(config, scenario).await;
}
