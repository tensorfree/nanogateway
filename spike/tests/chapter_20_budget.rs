//! # Chapter 20 — Budgets: a per-tenant spend cap (reserve → settle), on the Meter
//!
//! The **cost twin** of Chapter 19's quota: where `quota` counts *calls*, `budget` accumulates
//! *cost*. It's the cleanest demonstration of **budget = a three-point control** (CONTROL-MODEL.md
//! §3): **reserve** pre-dispatch (reject **402** if the tenant has already spent its cap — before
//! any dial) and **settle** post-dispatch (add the real `pricing.cost` to the tenant's running
//! spend on the generic `Meter`). One plugin, two middlewares sharing one Meter; the only thing
//! that differs from `quota` is the dimension (`+cost` instead of `+1`).
//!
//! (The third point — an in-flight cap that cancels a stream mid-flight — is the `Stream→Stream`
//! frontier, deferred. Reserve/settle across pre- and post-dispatch rides existing seams today.)

use spike::scenarios::{assert_budget_reserves_in_flight, execute_sequence};

/// **True reservation: an in-flight estimate counts against the cap (R8).** Budget `1000µ$`, per-call
/// `estimate = 600µ$`. Call A reserves 600 and parks in flight (un-settled); call B's reservation
/// (another 600) would reach 1200 > 1000, so B is **402** — even though no spend has SETTLED yet. The
/// old `current`-then-decide gated only settled spend, so two concurrent calls could both slip past
/// the cap; the atomic `reserve` closes that race.
#[tokio::test]
async fn an_in_flight_estimate_counts_against_the_cap() {
    let config = r#"
[providers.anthropic]

[users.alice]
tenant      = "acme"
credentials = { api-key = ["sk-alice"] }

[plugins.apikey]
[plugins.usage]
[plugins.pricing]

[[plugins.pricing.rates]]
deployment      = "claude-opus-4-8@anthropic"
input_per_mtok  = 15.0
output_per_mtok = 75.0

[plugins.budget]
micro_usd          = 1000
estimate_micro_usd = 600
"#;
    assert_budget_reserves_in_flight(config).await;
}

/// **Spend accumulates and the cap blocks pre-dispatch.** Budget = `1000µ$` for tenant `acme`; each
/// `claude-opus-4-8` call costs `17×$15 + 5×$75 per Mtok = 630µ$` (the Chapter 6 rate). Call 1
/// settles to 630, call 2 to 1260 — and because 1260 ≥ 1000, call 3's **reserve** rejects **402**
/// before any dial. The running spend is observable (`budget.spent/v1`), proving the settle actually
/// accrued the real cost the post-effect plane computed.
#[tokio::test]
async fn spend_accumulates_and_the_cap_blocks_pre_dispatch() {
    let config = r#"
[providers.anthropic]

[users.alice]
tenant      = "acme"
credentials = { api-key = ["sk-alice"] }

[plugins.apikey]

[plugins.usage]

[plugins.pricing]

[[plugins.pricing.rates]]
deployment      = "claude-opus-4-8@anthropic"
input_per_mtok  = 15.0
output_per_mtok = 75.0

[plugins.budget]
micro_usd = 1000
"#;
    let sequence = r#"
steps:
  - name: call-1-spends-630
    request: { method: POST, path: /v1/proxy/anthropic/v1/messages, headers: { tensorzero-api-key: sk-alice }, body: '{"model":"claude-opus-4-8","messages":[]}' }
    upstream: { status: 200, body: '{"usage":{"input_tokens":17,"output_tokens":5}}' }
    expect:
      forward: { host: api.anthropic.com, path: /v1/messages }
      extension: { kind: "budget.spent/v1", value: { tenant: acme, micro_usd: 630 } }
  - name: call-2-spends-to-1260
    request: { method: POST, path: /v1/proxy/anthropic/v1/messages, headers: { tensorzero-api-key: sk-alice }, body: '{"model":"claude-opus-4-8","messages":[]}' }
    upstream: { status: 200, body: '{"usage":{"input_tokens":17,"output_tokens":5}}' }
    expect:
      forward: { host: api.anthropic.com, path: /v1/messages }
      extension: { kind: "budget.spent/v1", value: { micro_usd: 1260 } }
  - name: call-3-over-budget
    request: { method: POST, path: /v1/proxy/anthropic/v1/messages, headers: { tensorzero-api-key: sk-alice }, body: '{"model":"claude-opus-4-8","messages":[]}' }
    expect: { reject: 402 }   # budget exceeded — never dialed
"#;
    execute_sequence(config, sequence).await;
}

/// **A per-tenant override raises the cap.** Default cap `500µ$` (which would block acme's *second*
/// call at 630µ$ spent), but acme's override is `1500µ$` — so calls 1–3 forward (630 → 1260 → 1890)
/// and the 4th trips 402 (1890 ≥ 1500). Per-customer spend plans, same Meter, same reserve/settle.
#[tokio::test]
async fn a_per_tenant_budget_override_raises_the_cap() {
    let config = r#"
[providers.anthropic]

[users.alice]
tenant      = "acme"
credentials = { api-key = ["sk-alice"] }

[plugins.apikey]

[plugins.usage]

[plugins.pricing]

[[plugins.pricing.rates]]
deployment      = "claude-opus-4-8@anthropic"
input_per_mtok  = 15.0
output_per_mtok = 75.0

[plugins.budget]
micro_usd = 500

[[plugins.budget.overrides]]
tenant    = "acme"
micro_usd = 1500
"#;
    let sequence = r#"
steps:
  - name: call-1
    request: { method: POST, path: /v1/proxy/anthropic/v1/messages, headers: { tensorzero-api-key: sk-alice }, body: '{"model":"claude-opus-4-8","messages":[]}' }
    upstream: { status: 200, body: '{"usage":{"input_tokens":17,"output_tokens":5}}' }
    expect:
      forward: { host: api.anthropic.com, path: /v1/messages }   # default 500 would block call-2
      extension: { kind: "budget.spent/v1", value: { micro_usd: 630 } }
  - name: call-2-would-block-at-default
    request: { method: POST, path: /v1/proxy/anthropic/v1/messages, headers: { tensorzero-api-key: sk-alice }, body: '{"model":"claude-opus-4-8","messages":[]}' }
    upstream: { status: 200, body: '{"usage":{"input_tokens":17,"output_tokens":5}}' }
    expect:
      forward: { host: api.anthropic.com, path: /v1/messages }   # 630 < 1500 override
      extension: { kind: "budget.spent/v1", value: { micro_usd: 1260 } }
  - name: call-3
    request: { method: POST, path: /v1/proxy/anthropic/v1/messages, headers: { tensorzero-api-key: sk-alice }, body: '{"model":"claude-opus-4-8","messages":[]}' }
    upstream: { status: 200, body: '{"usage":{"input_tokens":17,"output_tokens":5}}' }
    expect:
      forward: { host: api.anthropic.com, path: /v1/messages }   # 1260 < 1500
      extension: { kind: "budget.spent/v1", value: { micro_usd: 1890 } }
  - name: call-4-over-1500
    request: { method: POST, path: /v1/proxy/anthropic/v1/messages, headers: { tensorzero-api-key: sk-alice }, body: '{"model":"claude-opus-4-8","messages":[]}' }
    expect: { reject: 402 }   # 1890 ≥ 1500 → never dialed
"#;
    execute_sequence(config, sequence).await;
}
