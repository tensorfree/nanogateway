//! # Chapter 16 — Refine: shape the chain per-call, once the Identity is known
//!
//! Every other chapter adds a plugin to the chain. This one is the **inverse**: an operator removes
//! one *per call*, after auth resolves the Identity. The chain isn't static — `Composer::refine`
//! re-composes it once the roles are known, dropping middlewares an operator `[[refine]]` rule
//! excludes (or a middleware's own `applies_to_call` predicate excludes). The classic case:
//! **on-call bypasses rate-limit** (and any other gate) during an incident — without redeploying.
//!
//! It drops by explicit NAME (`drop = ["ratelimit"]`), which is the **bypass-safety boundary**: an
//! operator can't sweep "all policy gates" and accidentally disable `authorize`. Category-targeted
//! bypass — with security-critical plugins structurally un-droppable — is a deliberate `TODO(F24)`;
//! drop-by-name is the safe floor. (A dropped *in-flight* gate is bypassed too: e.g. dropping
//! `timeout`/`budget` means no `Deadline`/cap is armed, so the core cancels nothing — the bypass is
//! data-driven, not a special case.)

use spike::scenarios::execute_sequence;

/// **An on-call role bypasses rate-limit — the chain is re-shaped per call.** A `[[refine]]` rule
/// drops the `ratelimit` middleware for the `on-call` role. `alice` (on-call) is never limited — her
/// calls don't even count against the provider bucket — while `bob` (no role) hits the limit at 1.
/// The dropped plugin never sees the role; it's simply absent from her chain (FINDING F23).
#[tokio::test]
async fn an_on_call_role_bypasses_rate_limit() {
    let config = r#"
[providers.openai]

[users.alice]
tenant      = "acme"
roles       = ["on-call"]
credentials = { api-key = ["sk-alice"] }

[users.bob]
tenant      = "acme"
credentials = { api-key = ["sk-bob"] }

[plugins.apikey]

[plugins.ratelimit]
limit = 1

[[refine]]
when_role = "on-call"
drop      = ["ratelimit"]
"#;
    let sequence = r#"
steps:
  # bob (no role) — rate-limited at 1
  - name: bob-1
    request: { method: POST, path: /v1/proxy/openai/v1/chat/completions, headers: { tensorzero-api-key: sk-bob }, body: '{"model":"gpt-5","messages":[]}' }
    upstream: { status: 200, body: 'ok' }
    expect: { forward: { host: api.openai.com, path: /v1/chat/completions } }
  - name: bob-2-blocked
    request: { method: POST, path: /v1/proxy/openai/v1/chat/completions, headers: { tensorzero-api-key: sk-bob }, body: '{"model":"gpt-5","messages":[]}' }
    expect: { reject: 429 }

  # alice (on-call) — ratelimit is DROPPED from her chain; she sails past, uncounted
  - name: alice-1
    request: { method: POST, path: /v1/proxy/openai/v1/chat/completions, headers: { tensorzero-api-key: sk-alice }, body: '{"model":"gpt-5","messages":[]}' }
    upstream: { status: 200, body: 'ok' }
    expect: { forward: { host: api.openai.com, path: /v1/chat/completions } }
  - name: alice-2-still-allowed
    request: { method: POST, path: /v1/proxy/openai/v1/chat/completions, headers: { tensorzero-api-key: sk-alice }, body: '{"model":"gpt-5","messages":[]}' }
    upstream: { status: 200, body: 'ok' }
    expect: { forward: { host: api.openai.com, path: /v1/chat/completions } }
"#;
    execute_sequence(config, sequence).await;
}
