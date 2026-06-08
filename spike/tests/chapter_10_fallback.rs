//! # Chapter 10 — Fallback: re-dispatch through the WHOLE pipeline, not a naked retry
//!
//! When the primary target fails, most gateways fire a side `client.post(fallback_url)` that
//! BYPASSES governance — the fallback gets no rate-limit, no credential resolution, no
//! translation, no audit. We refuse that. Fallback **re-dispatches**: `serve` re-runs the
//! whole pipeline from the PRISTINE request against the next target, so credentials / authz /
//! translation / timeout all re-key on it. That's only possible because `decide=evaluate` is a
//! pure function of the request — a monolith can't do it without the side-call hack.
//!
//! The split: the `fallback` plugin is PURE POLICY — it emits a generic `DispatchPlan` (the
//! ordered alternates) on the open extensions seam, like `timeout`'s `Deadline`. The engine
//! (`serve`) owns the bounded, NON-recursive re-dispatch loop and consumes that plan
//! left-to-right. Cycle-safe by construction: finite plan, captured once, attempts-bounded,
//! every attempt from the clean request.
//!
//! **The killer proof is different credentials per attempt.** Attempt 1 dials Anthropic with the
//! Anthropic key; it 503s; attempt 2 re-dispatches to OpenAI with the *OpenAI* key. If fallback
//! had reused attempt 1's already-mutated wire request (the naked-retry bug), attempt 2 would
//! still carry the Anthropic key. It doesn't — proving the request was rebuilt and credentials
//! re-ran for the new target.

use spike::scenarios::{cassette_fallback, fallback};

/// **503 → re-dispatch to a different provider, with that provider's own credential.** Anthropic
/// overloads (503, retryable); the chain's `DispatchPlan` has OpenAI as the alternate, so `serve`
/// re-runs the pipeline against OpenAI — which gets the OpenAI bearer key (not Anthropic's
/// `x-api-key`), dials `/v1/chat/completions` (OpenAI's path, not the inbound `/v1/messages`), and
/// answers 200. The client receives the SECOND upstream's body.
#[tokio::test]
async fn upstream_503_redispatches_to_the_fallback_with_its_own_credential() {
    let config = r#"
[providers.anthropic]
[providers.openai]

[[credentials]]
provider = "anthropic"
env      = "ANTHROPIC_API_KEY"

[[credentials]]
provider = "openai"
env      = "OPENAI_API_KEY"

[plugins.fallback]

[[plugins.fallback.rules]]
when = "anthropic"
to   = [{ provider = "openai", model = "gpt-5" }]
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  body: '{"model":"claude-opus-4-8","messages":[{"role":"user","content":"hi"}]}'
upstreams:
  - host: api.anthropic.com
    status: 503
    body: '{"error":"overloaded"}'
  - host: api.openai.com
    status: 200
    body: '{"choices":[{"message":{"content":"ok"}}]}'
expect:
  served: 200
  body: '"ok"'                          # the SECOND upstream's body reached the client
  attempts:                             # WIRE execution: what each upstream received
    - host: api.anthropic.com           # attempt 1: the primary, with ITS key
      path: /v1/messages
      header: { x-api-key: "sk-ant-test" }
      body_contains: '"model":"claude-opus-4-8"'   # primary: the body's own model, untouched
    - host: api.openai.com              # attempt 2: re-dispatched, with the FALLBACK's key
      path: /v1/chat/completions
      header: { authorization: "Bearer sk-oai-test" }
      body_contains: '"model":"gpt-5"'   # R1: the BODY carries the RETARGETED model, not claude-opus-4-8
  extension:                            # DECISION trace: what the engine decided, per attempt
    kind: "core.dispatch-trace/v1"
    value:
      attempts:
        - attempt: 0                        # per-attempt index under ONE logical call_id
          target: "anthropic/claude-opus-4-8"
          upstream: { host: api.anthropic.com, path: /v1/messages }
          outcome: "retryable-status-503"
        - attempt: 1                        # the fallback — same call_id, next index
          target: "openai/gpt-5"
          upstream: { host: api.openai.com, path: /v1/chat/completions }
          outcome: "delivered-status-200"
      final_target: "openai/gpt-5"
      final_upstream: { host: api.openai.com, path: /v1/chat/completions }
"#;
    fallback(config, scenario).await;
}

/// **Verdict-driven fallback: a pre-dispatch `RejectAndFallBack` re-dispatches (no primary dial).**
/// The customer (speaking OpenAI to the Anthropic mount) asks for a strict `json-schema` answer;
/// Anthropic Messages can't express it → `translate` produces `RejectAndFallBack` (Chapter 8) and
/// marks the reject as a FIDELITY failure. So `serve` re-dispatches to OpenAI — which CAN express
/// it — WITHOUT ever dialing Anthropic. The trace shows attempt 1's outcome is `redispatch-on-reject`
/// (not a dial), attempt 2 delivers. This is the verdict from Chapter 8 becoming a fallback trigger.
#[tokio::test]
async fn a_fidelity_reject_redispatches_before_any_dial() {
    let config = r#"
[providers.anthropic]
[providers.openai]

[plugins.translate]

[[plugins.translate.rules]]
provider = "anthropic"
inbound  = "openai-chat-completions"

[plugins.fallback]

[[plugins.fallback.rules]]
when = "anthropic"
to   = [{ provider = "openai", model = "gpt-5" }]
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  body: '{"model":"claude-opus-4-8","messages":[{"role":"user","content":"hi"}],"response_format":{"type":"json-schema","name":"r","schema":{"type":"object"}}}'
upstreams:
  - host: api.openai.com
    status: 200
    body: '{"choices":[{"message":{"content":"ok"}}]}'
expect:
  served: 200
  body: '"ok"'
  attempts:
    - host: api.openai.com              # ONLY OpenAI dialed — Anthropic was rejected pre-dispatch
      path: /v1/chat/completions
  extension:
    kind: "core.dispatch-trace/v1"
    value:
      attempts:
        - attempt: 0
          target: "anthropic/claude-opus-4-8"
          upstream: { host: api.anthropic.com, path: /v1/messages }
          outcome: "redispatch-on-reject"     # the fidelity reject → fall back, no dial
        - attempt: 1
          target: "openai/gpt-5"
          upstream: { host: api.openai.com, path: /v1/chat/completions }
          outcome: "delivered-status-200"
      final_target: "openai/gpt-5"
"#;
    fallback(config, scenario).await;
}

/// **Re-key proof: authorization RE-RUNS for the fallback target.** This is the difference from
/// a naked side-call. Anthropic is allowed (no rule restricts it) and 503s; the fallback is
/// OpenAI — which an authz rule DENIES. Because the whole pipeline re-runs for the fallback,
/// `authorize` re-evaluates against `openai/gpt-5` and rejects with `403` BEFORE any OpenAI dial.
/// The client gets `403`; OpenAI is never dialed (only Anthropic appears in the wire attempts);
/// the trace records OpenAI's `rejected-status-403`. A side-call fallback would have skipped authz
/// entirely and leaked the call to a forbidden provider.
#[tokio::test]
async fn authorization_reruns_and_denies_the_fallback_target() {
    let config = r#"
[providers.anthropic]
[providers.openai]

[users.alice]
tenant      = "acme"
credentials = { api-key = ["sk-alice"] }

[plugins.apikey]

[plugins.fallback]

[[plugins.fallback.rules]]
when = "anthropic"
to   = [{ provider = "openai", model = "gpt-5" }]

[[authz.rules]]
provider = "openai"
model    = "gpt-5"
cel      = 'false'
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { tensorzero-api-key: sk-alice }
  body: '{"model":"claude-opus-4-8","messages":[]}'
upstreams:
  - host: api.anthropic.com
    status: 503
    body: 'overloaded'
expect:
  served: 403
  attempts:
    - host: api.anthropic.com           # primary dialed (503); OpenAI NEVER dialed (authz denied it)
      path: /v1/messages
  extension:
    kind: "core.dispatch-trace/v1"
    value:
      attempts:
        - attempt: 0
          target: "anthropic/claude-opus-4-8"
          upstream: { host: api.anthropic.com, path: /v1/messages }
          outcome: "retryable-status-503"
        - attempt: 1
          target: "openai/gpt-5"
          upstream: { host: api.openai.com, path: /v1/chat/completions }
          outcome: "rejected-status-403"     # authz re-ran for the fallback and blocked it
      final_target: "openai/gpt-5"
"#;
    fallback(config, scenario).await;
}

/// **Cycle-bound: the plan is finite, so exhausting it returns the last failure — never loops.**
/// Both targets 503. `serve` tries the primary then the single planned alternate, then STOPS
/// (the plan has no more entries) and delivers the last 503 — even though OpenAI's chain could
/// nominally point back to Anthropic, the plan captured on attempt 0 is consumed once.
#[tokio::test]
async fn exhausting_the_plan_returns_the_last_failure() {
    let config = r#"
[providers.anthropic]
[providers.openai]

[plugins.fallback]

[[plugins.fallback.rules]]
when = "anthropic"
to   = [{ provider = "openai", model = "gpt-5" }]

[[plugins.fallback.rules]]
when = "openai"
to   = [{ provider = "anthropic", model = "claude-opus-4-8" }]
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  body: '{"model":"claude-opus-4-8","messages":[{"role":"user","content":"hi"}]}'
upstreams:
  - host: api.anthropic.com
    status: 503
    body: 'anthropic down'
  - host: api.openai.com
    status: 503
    body: 'openai down'
expect:
  served: 503
  body: 'openai down'                   # the LAST attempt's failure is returned, no infinite loop
  attempts:
    - host: api.anthropic.com           # primary
    - host: api.openai.com              # the one planned alternate — then it STOPS
"#;
    fallback(config, scenario).await;
}

/// **Per-target timeout: each attempt gets ITS OWN deadline.** The `timeout` plugin sets a 1s
/// deadline for Anthropic and 10s for OpenAI (CEL over `target.provider`). The primary (Anthropic)
/// HANGS — its 1s deadline fires (a transport-class failure, re-dispatchable) — so `serve` falls
/// back to OpenAI, which re-runs `timeout` and gets its OWN 10s deadline and answers. Proves the
/// in-flight control plane re-keys per attempt, not once at ingress. Deterministic via a paused
/// clock (tokio auto-advances to the 1s deadline — no real waiting).
#[tokio::test(start_paused = true)]
async fn each_attempt_gets_its_own_timeout() {
    let config = r#"
[providers.anthropic]
[providers.openai]

[plugins.timeout]

[[plugins.timeout.rules]]
cel   = 'target.provider == "anthropic"'
after = "1s"

[[plugins.timeout.rules]]
cel   = 'target.provider == "openai"'
after = "10s"

[plugins.fallback]

[[plugins.fallback.rules]]
when = "anthropic"
to   = [{ provider = "openai", model = "gpt-5" }]
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  body: '{"model":"claude-opus-4-8","messages":[{"role":"user","content":"hi"}]}'
upstreams:
  - host: api.anthropic.com
    hang: true                          # never responds → its 1s deadline fires
  - host: api.openai.com
    status: 200
    body: '{"choices":[{"message":{"content":"ok"}}]}'
expect:
  served: 200
  body: '"ok"'
  attempts:
    - host: api.anthropic.com           # primary dialed, hung, timed out at 1s
    - host: api.openai.com              # fallback re-ran timeout → its own 10s deadline → answered
  extension:
    kind: "core.dispatch-trace/v1"
    value:
      attempts:
        - attempt: 0
          target: "anthropic/claude-opus-4-8"
          upstream: { host: api.anthropic.com, path: /v1/messages }
          outcome: "retryable-timeout"
        - attempt: 1
          target: "openai/gpt-5"
          upstream: { host: api.openai.com, path: /v1/chat/completions }
          outcome: "delivered-status-200"
      final_target: "openai/gpt-5"
"#;
    fallback(config, scenario).await;
}

/// **No fallback after bytes are sent.** The primary answers `200` and streams one chunk, THEN
/// the stream breaks mid-body. Because the `200` reached `deliver` (and a byte reached the client),
/// the gateway does NOT re-dispatch — re-trying would double-send. The client gets the partial
/// answer + a broken stream; OpenAI is NEVER dialed, even though a fallback is configured. The
/// fallback decision sits before `deliver`, so this holds by position; the test pins it.
#[tokio::test]
async fn no_fallback_once_bytes_have_been_sent() {
    let config = r#"
[providers.anthropic]
[providers.openai]

[plugins.fallback]

[[plugins.fallback.rules]]
when = "anthropic"
to   = [{ provider = "openai", model = "gpt-5" }]
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  body: '{"model":"claude-opus-4-8","messages":[{"role":"user","content":"hi"}]}'
upstreams:
  - host: api.anthropic.com
    status: 200
    body: 'partial-answer'
    stream_then_error: true             # one chunk reaches the client, then the stream breaks
  - host: api.openai.com
    status: 200
    body: 'should-never-be-reached'
expect:
  served: 200
  body: 'partial-answer'                 # the client got the partial bytes…
  attempts:
    - host: api.anthropic.com            # …and ONLY the primary was dialed — no re-dispatch
"#;
    fallback(config, scenario).await;
}

/// **Cassette — fallback over a REAL, replayed answer (the chapter's real-provider stage).** The
/// customer speaks OpenAI to the Anthropic mount; the Anthropic dial is INJECTED to fail (503),
/// so `serve` re-dispatches THROUGH THE WHOLE PIPELINE to OpenAI — which dials the **real** OpenAI
/// API (recorded once under `tests/fixtures/cassettes/`, replayed forever). The client gets the
/// genuine OpenAI answer. Proves the re-dispatch reaches a real second target with its own
/// credential + recording, not just a mock — hermetic on CI (the recorded second attempt replays;
/// the failed first attempt re-fails locally with no network).
#[tokio::test]
async fn cassette_fallback_to_a_real_openai_answer() {
    let config = r#"
[providers.anthropic]
[providers.openai]

[plugins.translate]

[[plugins.translate.rules]]
provider = "anthropic"
inbound  = "openai-chat-completions"

[plugins.fallback]

[[plugins.fallback.rules]]
when = "anthropic"
to   = [{ provider = "openai" }]

[[credentials]]
provider = "openai"
env      = "OPENAI_API_KEY"

[plugins.recorder.backend]
kind = "filesystem"
dir  = "tests/fixtures/cassettes"
"#;
    let scenario = r#"
fail_first_host: api.anthropic.com
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { tensorzero-vcr: fallback-real-unary, content-type: application/json }
  body: '{"model":"gpt-4o-mini","messages":[{"role":"user","content":"What is the capital of Japan? Answer in one word."}],"max_tokens":16}'
expect:
  body: Tokyo                            # the REAL OpenAI answer, delivered after the primary failed
  response_json:                         # structured access to the REAL response (test-only)
    object: "chat.completion"
    model: "gpt-4o-mini-2024-07-18"      # the SERVED model — a dated pin, ≠ the requested "gpt-4o-mini"
"#;
    cassette_fallback(config, scenario).await;
}
