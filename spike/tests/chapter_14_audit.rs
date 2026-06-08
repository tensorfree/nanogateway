//! # Chapter 14 — Audit: one replayable record per call, carrying BOTH chains
//!
//! The named differentiator (`auditability-and-control.md`). The competitive scan (mid-2026)
//! found the field logs a tool name + arguments, but nobody assembles a record built to be
//! *replayed* that carries both chains: the **authorship** chain (who created this Identity,
//! rooted at a human gate) and the **delegation** chain (who acted for whom on THIS call,
//! RFC 8693). This chapter wires the dormant `AUDIT_EMIT` seam.
//!
//! Architecturally it's the cheapest kind of chapter: audit is *just another post-effect
//! middleware* — the twin of `usage`/`pricing`, at the latest Stage — reading chains the auth /
//! delegation plugins already resolved and dimensions the call already carries (`target.key()`,
//! uniform across LLM and MCP tool traffic). The core names audit nowhere; `core_is_frozen.rs`
//! stays green. The record is asserted the SAME generic way as any plugin value:
//! `extension: { kind: "audit.record/v1", value: {…} }`.

use spike::scenarios::{execute, mint_hs256, Drive, Upstream};

/// **A plain LLM call produces a record with the call's identity, authorship, and dimensions.**
/// Alice calls; the record carries her as principal, her authorship (`created_by: null` — she's a
/// human, the root of the chain), and the bounded-cardinality dimensions the call resolved.
#[tokio::test]
async fn an_llm_call_is_audited_with_identity_and_dimensions() {
    let config = r#"
[providers.openai]

[users.alice]
tenant       = "acme"
credentials  = { api-key = ["sk-alice"] }

[plugins.apikey]

[plugins.audit]
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/openai/v1/chat/completions
  headers: { tensorzero-api-key: sk-alice }
  body: '{"model":"gpt-5","messages":[]}'
upstream:
  status: 200
  body: '{"choices":[{"message":{"content":"hi"}}]}'
expect:
  forward: { host: api.openai.com, path: /v1/chat/completions }
  extension:
    kind: "audit.record/v1"
    value:
      attempt: 0                       # the shared Attribution rides the row (call_id/attempt/…)
      delegation_chain: { principal: alice, actors: [] }
      authorship_chain: { identity: alice, created_by: null }
      dimensions: { provider: openai, model: gpt-5, traffic-kind: llm-call }
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
    // Over a real socket too — the audit record reads back across the wire (post-effect runs the
    // same on the HTTP server path; the shared step log carries `audit.record/v1`).
    execute(Drive::OverHttp, Upstream::Mock, config, scenario).await;
}

/// **A STREAMED call is audited identically.** Audit reads the resolved chains + dimensions, not the
/// answer bytes — so a streamed answer produces the same record shape as a unary one. Proves the
/// post-effect record is wire-shape agnostic.
#[tokio::test]
async fn a_streamed_call_is_audited_the_same() {
    let config = r#"
[providers.anthropic]

[users.alice]
tenant       = "acme"
credentials  = { api-key = ["sk-alice"] }

[plugins.apikey]

[plugins.audit]
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { tensorzero-api-key: sk-alice }
  body: '{"model":"claude-opus-4-8","stream":true,"messages":[]}'
upstream:
  status: 200
  headers: { content-type: text/event-stream }
  body: |
    event: content_block_delta
    data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}

    event: message_delta
    data: {"type":"message_delta","delta":{"stop_reason":"end_turn"}}

expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  extension:
    kind: "audit.record/v1"
    value:
      delegation_chain: { principal: alice, actors: [] }
      dimensions: { provider: anthropic, traffic-kind: llm-call }
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
}

/// **A deep authorship/delegation chain is recorded whole — every hop.** Alice → Claude → MCP tool
/// → sub-agent: the record carries the full actor list (earliest-first), proving audit captures an
/// arbitrarily deep RFC 8693 chain, not just one hop. (The differentiator at depth.)
#[tokio::test]
async fn a_deep_delegation_chain_is_recorded_whole() {
    let token = mint_hs256(
        "idp-secret",
        r#"{"sub":"alice","act":{"sub":"sub-agent","act":{"sub":"mcp-tool","act":{"sub":"claude"}}}}"#,
    );
    let config = r#"
[providers.anthropic]

[plugins.delegation]

[plugins.delegation.backend]
kind   = "shared-secret"
secret = "idp-secret"

[plugins.audit]
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { tensorzero-delegation: "__TOKEN__" }
  body: '{"model":"claude-haiku-4-5","messages":[]}'
upstream:
  status: 200
  body: '{"content":[{"type":"text","text":"hi"}]}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  extension:
    kind: "audit.record/v1"
    value:
      delegation_chain: { principal: alice, actors: [claude, mcp-tool, sub-agent] }
"#
    .replace("__TOKEN__", &token);
    execute(Drive::InProcess, Upstream::Mock, config, &scenario).await;
}

/// **An anonymous call is still audited** (every call leaves a record). With no identity, the record
/// carries the call's dimensions; the gateway never serves an un-audited call. (Asserted by the
/// dimensions subset — the chain rendering for the no-identity case is whatever audit resolves.)
#[tokio::test]
async fn an_anonymous_call_is_still_audited() {
    let config = r#"
[providers.openai]

[plugins.audit]
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/openai/v1/chat/completions
  body: '{"model":"gpt-5","messages":[]}'
upstream:
  status: 200
  body: '{"choices":[{"message":{"content":"hi"}}]}'
expect:
  forward: { host: api.openai.com, path: /v1/chat/completions }
  extension:
    kind: "audit.record/v1"
    value:
      dimensions: { provider: openai, model: gpt-5, traffic-kind: llm-call }
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
}

/// **The differentiator: a DELEGATED call records the full actor chain.** Alice acting through
/// Claude — the record carries her as principal AND `claude` in the actor chain (the
/// who-acted-for-whom trail nobody else assembles). Same `serve` spine as the plain call; only the
/// resolved chain differs, and audit reads it generically.
#[tokio::test]
async fn a_delegated_call_records_the_full_actor_chain() {
    let token = mint_hs256("idp-secret", r#"{"sub":"alice","act":{"sub":"claude"}}"#);
    let config = r#"
[providers.anthropic]

[users.alice]
tenant = "acme"
roles  = ["engineer"]

[plugins.delegation]

[plugins.delegation.backend]
kind   = "shared-secret"
secret = "idp-secret"

[plugins.audit]
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { tensorzero-delegation: "__TOKEN__" }
  body: '{"model":"claude-haiku-4-5","messages":[]}'
upstream:
  status: 200
  body: '{"content":[{"type":"text","text":"hi"}]}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  extension:
    kind: "audit.record/v1"
    value:
      delegation_chain: { principal: alice, actors: [claude] }
      dimensions: { provider: anthropic, traffic-kind: llm-call }
"#
    .replace("__TOKEN__", &token);
    execute(Drive::InProcess, Upstream::Mock, config, &scenario).await;
}

/// **Audit is generic over traffic shape: a TOOL call is audited identically.** The same
/// middleware, reading the same fields, records an MCP tool call — with the uniform
/// `target.key()` (`mcp:github:list_issues`) and `traffic-kind: tool-call` as dimensions. No
/// LLM-specific branch (the Chapter 13 claim, extended to audit).
#[tokio::test]
async fn a_tool_call_is_audited_with_the_uniform_target_key() {
    let config = r#"
[providers.github]

[plugins.apikey]

[plugins.mcp]

[plugins.audit]
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/github/mcp
  body: '{"jsonrpc":"2.0","method":"tools/call","params":{"name":"list_issues","arguments":{"repo":"acme/widgets"}}}'
upstream:
  status: 200
  body: '{"jsonrpc":"2.0","result":{"content":[{"type":"text","text":"ok"}]}}'
expect:
  forward: { host: mcp.github.local, path: /mcp }
  extension:
    kind: "audit.record/v1"
    value:
      dimensions: { target: "mcp:github:list_issues", provider: github, traffic-kind: tool-call }
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
}
