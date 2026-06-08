//! # Chapter 15 — Rate-limit: the SAME middleware governs an LLM call and a tool call
//!
//! This chapter runs the acid test `tool-governance.md` named: *"if an LLM rate-limit Middleware
//! can't be used on an MCP tool call without modification, transport and domain are still
//! conflated."* Chapter 13 proved authorization is shared; this proves a second, independent
//! cross-cutting concern — rate limiting — is shared too, behaviorally.
//!
//! The `ratelimit` plugin is an ordinary pre-dispatch policy middleware (same shape as
//! `authorize`). It reads ONE field every call resolves regardless of traffic shape — the bound
//! upstream — and rejects **429** when that scope is over its limit. There is no LLM-vs-tool
//! branch: the identical code, reading the identical field, limits an LLM provider and an MCP
//! server. The core gains nothing (one plugin file; `core_is_frozen.rs` stays green).
//!
//! State accumulates across calls, so these use [`execute_sequence`] with a **sequential
//! scenario** — one gateway, many requests, read as a single self-contained `steps:` doc.

use spike::scenarios::execute_sequence;

/// **The falsification proof.** One `ratelimit` plugin, `limit = 2`. Three calls to the OpenAI
/// provider: the first two forward, the third is rejected **429**. Then three calls to the GitHub
/// MCP **tool** server: the counter starts fresh (per-scope) and the third tool call is rejected
/// **429** by the SAME middleware — no modification, no traffic-shape branch. Per-scope
/// independence (allowed steps forward; the upstream is dialed) and the shared mechanism (blocked
/// steps reject before any dial) are both shown in one sequence.
#[tokio::test]
async fn the_same_limiter_governs_an_llm_provider_and_an_mcp_server() {
    let config = r#"
[providers.openai]
[providers.github]

[plugins.mcp]

[plugins.ratelimit]
limit = 2
"#;
    let sequence = r#"
steps:
  # OpenAI scope: 2 allowed (dialed), 3rd → 429 (never dialed)
  - name: openai-1
    request: { method: POST, path: /v1/proxy/openai/v1/chat/completions, body: '{"model":"gpt-5","messages":[]}' }
    upstream: { status: 200, body: '{"choices":[{"message":{"content":"ok"}}]}' }
    expect: { forward: { host: api.openai.com, path: /v1/chat/completions } }
  - name: openai-2
    request: { method: POST, path: /v1/proxy/openai/v1/chat/completions, body: '{"model":"gpt-5","messages":[]}' }
    upstream: { status: 200, body: '{"choices":[{"message":{"content":"ok"}}]}' }
    expect: { forward: { host: api.openai.com, path: /v1/chat/completions } }
  - name: openai-3-blocked
    request: { method: POST, path: /v1/proxy/openai/v1/chat/completions, body: '{"model":"gpt-5","messages":[]}' }
    expect: { reject: 429 }

  # GitHub MCP scope: fresh counter — 2 allowed, 3rd → 429 by the SAME middleware
  - name: tool-1
    request: { method: POST, path: /v1/proxy/github/mcp, body: '{"jsonrpc":"2.0","method":"tools/call","params":{"name":"list_issues","arguments":{}}}' }
    upstream: { status: 200, body: '{"jsonrpc":"2.0","result":{}}' }
    expect: { forward: { host: mcp.github.local, path: /mcp } }
  - name: tool-2
    request: { method: POST, path: /v1/proxy/github/mcp, body: '{"jsonrpc":"2.0","method":"tools/call","params":{"name":"list_issues","arguments":{}}}' }
    upstream: { status: 200, body: '{"jsonrpc":"2.0","result":{}}' }
    expect: { forward: { host: mcp.github.local, path: /mcp } }
  - name: tool-3-blocked
    request: { method: POST, path: /v1/proxy/github/mcp, body: '{"jsonrpc":"2.0","method":"tools/call","params":{"name":"list_issues","arguments":{}}}' }
    expect: { reject: 429 }
"#;
    execute_sequence(config, sequence).await;
}

/// **The limit is the limit, and it resets per scope.** A `limit = 1` plugin: the first call to a
/// provider forwards, the second is rejected; a different provider has its own budget. Proves the
/// counter is per-scope, not global — the basic correctness check, kept separate from the
/// cross-traffic-shape proof above.
#[tokio::test]
async fn the_limit_is_enforced_per_scope() {
    let config = r#"
[providers.openai]
[providers.anthropic]

[plugins.ratelimit]
limit = 1
"#;
    let sequence = r#"
steps:
  - name: openai-1
    request: { method: POST, path: /v1/proxy/openai/v1/chat/completions, body: '{"model":"gpt-5","messages":[]}' }
    upstream: { status: 200, body: 'ok' }
    expect: { forward: { host: api.openai.com, path: /v1/chat/completions } }
  - name: openai-2-blocked
    request: { method: POST, path: /v1/proxy/openai/v1/chat/completions, body: '{"model":"gpt-5","messages":[]}' }
    expect: { reject: 429 }
  - name: anthropic-1-independent
    request: { method: POST, path: /v1/proxy/anthropic/v1/messages, body: '{"model":"claude-haiku-4-5","messages":[]}' }
    upstream: { status: 200, body: 'ok' }
    expect: { forward: { host: api.anthropic.com, path: /v1/messages } }
"#;
    execute_sequence(config, sequence).await;
}
