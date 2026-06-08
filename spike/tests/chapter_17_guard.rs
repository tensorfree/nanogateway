//! # Chapter 17 — Guard: reject oversized requests before any work
//!
//! A pre-dispatch protection in the spirit of the early chapters (the `timeout` sibling: a limit
//! the operator configures, enforced by an ordinary middleware). The `guard` plugin reads the raw
//! inbound body and rejects **413** when it exceeds a configured cap — at `INGRESS`, so a blocked
//! request is never authenticated, routed, or dialed. One plugin file; `core_is_frozen.rs` stays
//! green. These assert the DECISION (`decide`): the guard's terminal is the whole behavior.

use spike::scenarios::{decide, execute, Drive, Upstream};

/// **A request within the cap flows through.** A small body (≈31 bytes) under the 50-byte cap →
/// the guard is silent and the call forwards normally.
#[tokio::test]
async fn a_request_within_the_cap_is_forwarded() {
    let config = r#"
[providers.openai]

[plugins.guard]
max_body_bytes = 50
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/openai/v1/chat/completions
  body: '{"model":"gpt-5","messages":[]}'
expect:
  forward: { host: api.openai.com, path: /v1/chat/completions }
"#;
    decide(config, scenario).await;
}

/// **An oversized request is rejected 413, before anything else runs.** The same route, a body
/// well past the 50-byte cap → the guard rejects at the door. No auth, no routing, no dial.
#[tokio::test]
async fn an_oversized_request_is_rejected_413() {
    let config = r#"
[providers.openai]

[plugins.guard]
max_body_bytes = 50
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/openai/v1/chat/completions
  body: '{"model":"gpt-5","messages":[{"role":"user","content":"this body is well over fifty bytes long, so the guard trips"}]}'
expect:
  reject: 413
"#;
    decide(config, scenario).await;
}

/// **The 413 is SERVED — over a real socket too.** `decide` proves the terminal; this proves the
/// rejection is actually delivered to the client (status `413`), in-process AND across the HTTP
/// server, and that the upstream is never dialed (a `Mock` forwarder that would record a dial sees
/// nothing — the guard rejected at the door).
#[tokio::test]
async fn an_oversized_request_is_served_413() {
    let config = r#"
[providers.openai]

[plugins.guard]
max_body_bytes = 50
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/openai/v1/chat/completions
  body: '{"model":"gpt-5","messages":[{"role":"user","content":"this body is well over fifty bytes long, so the guard trips"}]}'
expect:
  served: 413
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
    execute(Drive::OverHttp, Upstream::Mock, config, scenario).await;
}

/// **A `truncate` rule PROCEEDS instead of rejecting.** With `action = "truncate"` and a 20-byte
/// cap, an oversized body is trimmed via a `RewriteRequest` and the call **forwards** — vs the
/// default `reject` rule, which would have answered 413. Proves the guard action is configurable
/// (reject vs truncate); the body is cut to the cap before dispatch. (A wire-receipt assertion of
/// the exact truncated bytes can't ride `LocalHttp` — that path asserts faithful relay, which
/// truncation deliberately breaks; the behavioral proof is *forwarded, not 413*.)
#[tokio::test]
async fn a_truncate_rule_proceeds_instead_of_rejecting() {
    let config = r#"
[providers.openai]

[[plugins.guard.rules]]
max_body_bytes = 20
action         = "truncate"
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/openai/v1/chat/completions
  body: '{"model":"gpt-5","messages":[{"role":"user","content":"this is way past twenty bytes"}]}'
upstream:
  status: 200
  body: '{"choices":[{"message":{"content":"ok"}}]}'
expect:
  forward: { host: api.openai.com, path: /v1/chat/completions }   # truncated + forwarded, NOT 413
  body: 'ok'
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
}

/// **A CEL-scoped rule only guards matching requests (by request shape).** A rule `cel =
/// 'request.path.startsWith("/v1/proxy/openai")'` with a 50-byte cap rejects an oversized OpenAI
/// request (413) but leaves an oversized Anthropic request alone (it forwards). The `request.*`
/// vocabulary is always available; this scopes by the route ADDRESS (see the next test for scoping
/// by the resolved provider IDENTITY).
#[tokio::test]
async fn a_cel_scoped_rule_only_guards_matching_requests() {
    let config = r#"
[providers.openai]
[providers.anthropic]

[[plugins.guard.rules]]
cel            = 'request.path.startsWith("/v1/proxy/openai")'
max_body_bytes = 50
"#;
    // OpenAI path, oversized → guarded → 413.
    let openai = r#"
request:
  method: POST
  path: /v1/proxy/openai/v1/chat/completions
  body: '{"model":"gpt-5","messages":[{"role":"user","content":"this body is well past fifty bytes long for sure"}]}'
expect:
  reject: 413
"#;
    decide(config, openai).await;

    // Anthropic path, equally oversized → the rule does NOT apply → forwards.
    let anthropic = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  body: '{"model":"claude-opus-4-8","messages":[{"role":"user","content":"this body is well past fifty bytes long for sure"}]}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
"#;
    decide(config, anthropic).await;
}

/// **A rule scoped by the RESOLVED provider — the honest way.** `cel = 'target.provider ==
/// "openai"'` rejects an oversized OpenAI request (413) and forwards an equally-oversized Anthropic
/// one. This is identity, not a path prefix: it can't be fooled by a `/v1/proxy/openai-decoy/…`
/// lookalike, and it tracks the resolved upstream regardless of addressing scheme. Works because
/// guard `requires(UPSTREAM_RESOLVED)` — the DAG orders it after `resolve`, still at the door
/// (before auth/dispatch), so `target.provider` is populated.
#[tokio::test]
async fn a_provider_scoped_rule_guards_by_resolved_target() {
    let config = r#"
[providers.openai]
[providers.anthropic]

[[plugins.guard.rules]]
cel            = 'target.provider == "openai"'
max_body_bytes = 50
"#;
    // Resolves to provider `openai`, oversized → guarded → 413.
    let openai = r#"
request:
  method: POST
  path: /v1/proxy/openai/v1/chat/completions
  body: '{"model":"gpt-5","messages":[{"role":"user","content":"this body is well past fifty bytes long for sure"}]}'
expect:
  reject: 413
"#;
    decide(config, openai).await;

    // Resolves to provider `anthropic`, equally oversized → the rule does NOT apply → forwards.
    let anthropic = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  body: '{"model":"claude-opus-4-8","messages":[{"role":"user","content":"this body is well past fifty bytes long for sure"}]}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
"#;
    decide(config, anthropic).await;
}
