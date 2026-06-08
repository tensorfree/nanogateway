//! # Chapter 19 — Quotas & fairness: limit per TENANT, on the generic Meter
//!
//! Chapter 15 (`ratelimit`) limited per **provider** — protecting the upstream. This chapter limits
//! per **tenant** — *fairness*, so one customer can't exhaust another's share. It's the SAME
//! primitive sampled at a different **subject** (CONTROL-MODEL.md §3a): the generic `Meter`, keyed
//! by the resolved tenant instead of the provider. No new state machinery — `quota` is `+1 per
//! call, compare to the cap`, on a per-tenant key — proving the Meter generalizes across the
//! (subject × dimension) space, not just the one ch15 used.
//!
//! State accumulates across calls, so these use [`execute_sequence`] (one gateway, many requests).

use spike::scenarios::execute_sequence;

/// **Per-tenant quotas are independent — fairness.** A default `limit = 2`. Tenant `acme` (alice)
/// gets two calls then a **429**; tenant `globex` (bob) has its OWN bucket, untouched by acme's
/// usage. The SAME `quota` middleware, keyed per tenant on the generic Meter — one tenant cannot
/// starve another. (Pre-dispatch: a blocked call is never dialed.)
#[tokio::test]
async fn per_tenant_quotas_are_independent() {
    let config = r#"
[providers.openai]

[users.alice]
tenant      = "acme"
credentials = { api-key = ["sk-alice"] }

[users.bob]
tenant      = "globex"
credentials = { api-key = ["sk-bob"] }

[plugins.apikey]

[plugins.quota]
limit = 2
"#;
    let sequence = r#"
steps:
  # acme (alice): 2 allowed, 3rd → 429
  - name: acme-1
    request: { method: POST, path: /v1/proxy/openai/v1/chat/completions, headers: { tensorzero-api-key: sk-alice }, body: '{"model":"gpt-5","messages":[]}' }
    upstream: { status: 200, body: 'ok' }
    expect: { forward: { host: api.openai.com, path: /v1/chat/completions } }
  - name: acme-2
    request: { method: POST, path: /v1/proxy/openai/v1/chat/completions, headers: { tensorzero-api-key: sk-alice }, body: '{"model":"gpt-5","messages":[]}' }
    upstream: { status: 200, body: 'ok' }
    expect: { forward: { host: api.openai.com, path: /v1/chat/completions } }
  - name: acme-3-blocked
    request: { method: POST, path: /v1/proxy/openai/v1/chat/completions, headers: { tensorzero-api-key: sk-alice }, body: '{"model":"gpt-5","messages":[]}' }
    expect: { reject: 429 }

  # globex (bob): its OWN bucket — unaffected by acme being over quota
  - name: globex-1-independent
    request: { method: POST, path: /v1/proxy/openai/v1/chat/completions, headers: { tensorzero-api-key: sk-bob }, body: '{"model":"gpt-5","messages":[]}' }
    upstream: { status: 200, body: 'ok' }
    expect: { forward: { host: api.openai.com, path: /v1/chat/completions } }
"#;
    execute_sequence(config, sequence).await;
}

/// **A per-tenant override beats the default.** `acme` is given a higher `limit = 3` while the
/// default stays `1`; acme's third call still forwards (the default would have blocked the second).
/// Proves quotas are per-tenant configurable, not one global number — the enterprise "this customer
/// gets more" knob, same Meter, same key.
#[tokio::test]
async fn a_per_tenant_override_raises_the_limit() {
    let config = r#"
[providers.openai]

[users.alice]
tenant      = "acme"
credentials = { api-key = ["sk-alice"] }

[plugins.apikey]

[plugins.quota]
limit = 1

[[plugins.quota.overrides]]
tenant = "acme"
limit  = 3
"#;
    let sequence = r#"
steps:
  - name: acme-1
    request: { method: POST, path: /v1/proxy/openai/v1/chat/completions, headers: { tensorzero-api-key: sk-alice }, body: '{"model":"gpt-5","messages":[]}' }
    upstream: { status: 200, body: 'ok' }
    expect: { forward: { host: api.openai.com, path: /v1/chat/completions } }
  - name: acme-2-would-block-at-default
    request: { method: POST, path: /v1/proxy/openai/v1/chat/completions, headers: { tensorzero-api-key: sk-alice }, body: '{"model":"gpt-5","messages":[]}' }
    upstream: { status: 200, body: 'ok' }
    expect: { forward: { host: api.openai.com, path: /v1/chat/completions } }
  - name: acme-3-still-under-override
    request: { method: POST, path: /v1/proxy/openai/v1/chat/completions, headers: { tensorzero-api-key: sk-alice }, body: '{"model":"gpt-5","messages":[]}' }
    upstream: { status: 200, body: 'ok' }
    expect: { forward: { host: api.openai.com, path: /v1/chat/completions } }
  - name: acme-4-blocked
    request: { method: POST, path: /v1/proxy/openai/v1/chat/completions, headers: { tensorzero-api-key: sk-alice }, body: '{"model":"gpt-5","messages":[]}' }
    expect: { reject: 429 }
"#;
    execute_sequence(config, sequence).await;
}
