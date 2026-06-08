//! # Chapter 11 — Fan-out: run several candidates, reconcile to one (best-of-N)
//!
//! "Best-of-N" is product language; the core primitive is **fan out governed attempts, then
//! reconcile**. The engine dials N candidates CONCURRENTLY — each a fully-governed attempt
//! through the dispatch kernel (its own credentials / translation / timeout), never a side-call
//! — collects their answers, lets a contributed `Selector` pick the winner (`Reconciliation::
//! CollectAll`), bills EVERY candidate (post-effect per candidate), and serves the winner.
//!
//! The `fanout` plugin is pure POLICY: it emits a generic `FanOutPlan` (extra candidates +
//! reconciliation) and contributes the selector. `serve` gains ONE generic branch — a `FanOutPlan`
//! present → `execute_fanout` — not a "best-of-N" special case. New product behavior (first-of-N,
//! consensus, …) becomes a new `Reconciliation` strategy, not a serve branch.
//!
//! Because the candidates dial concurrently, the scenario asserts wire facts by HOST
//! (order-insensitive) and the DECISION via the deterministic `core.fanout-trace/v1` trace.

use spike::scenarios::fanout;

/// **Governance is PER-CANDIDATE: one candidate can be individually blocked, the survivor still
/// wins.** Each fan-out candidate is a fully-governed attempt, so authz re-runs on each target.
/// Here a rule denies the OpenAI candidate (`provider = "openai"`, `cel = false`) while Anthropic
/// (the primary) has no rule → Anthropic completes and is served; OpenAI is rejected
/// *pre-dispatch* (never dialed) and the trace records it `rejected-status-403`. Proves a fan-out
/// isn't an authz bypass — every concurrent attempt is governed on its own.
#[tokio::test]
async fn a_candidate_blocked_by_authz_is_excluded_and_the_survivor_wins() {
    let config = r#"
[providers.anthropic]
[providers.openai]

[users.alice]
tenant      = "acme"
credentials = { api-key = ["sk-alice"] }

[plugins.apikey]

[[credentials]]
provider = "anthropic"
env      = "ANTHROPIC_API_KEY"

[plugins.fanout]

[[plugins.fanout.rules]]
when       = "anthropic"
to         = [{ provider = "openai", model = "gpt-5" }]

[[authz.rules]]                          # deny the OpenAI candidate specifically
provider = "openai"
cel      = "false"
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { tensorzero-api-key: sk-alice }
  body: '{"model":"claude-opus-4-8","messages":[{"role":"user","content":"hi"}]}'
upstreams:
  - host: api.anthropic.com
    status: 200
    body: '{"content":[{"type":"text","text":"anthropic survived"}]}'
expect:
  served: 200
  body: 'anthropic survived'             # the survivor — OpenAI was blocked, never dialed
  attempts:
    - host: api.anthropic.com
      path: /v1/messages
  extension:
    kind: "core.fanout-trace/v1"
    value:
      reconciliation: "collect-all"
      candidates:
        - target: "anthropic/claude-opus-4-8"
          outcome: "completed"
        - target: "openai/gpt-5"
          outcome: "rejected-status-403"     # authz denied this candidate, pre-dispatch
      selected: "anthropic/claude-opus-4-8"
"#;
    fanout(config, scenario).await;
}


/// **Best-of-N picks the winner, and BOTH candidates ran the full governed pipeline.** A call to
/// the Anthropic mount fans out to Anthropic + OpenAI concurrently. Each dials with its OWN
/// credential (Anthropic `x-api-key`, OpenAI bearer) on its OWN path — proving each candidate
/// re-ran credentials/resolution, not a shared mutated request. The deterministic selector picks
/// the longest answer (OpenAI here), which is what the client receives; the trace records both
/// candidates `completed` and the `selected` winner.
#[tokio::test]
async fn best_of_n_runs_both_governed_and_serves_the_selected_winner() {
    let config = r#"
[providers.anthropic]
[providers.openai]

[[credentials]]
provider = "anthropic"
env      = "ANTHROPIC_API_KEY"

[[credentials]]
provider = "openai"
env      = "OPENAI_API_KEY"

[plugins.fanout]

[[plugins.fanout.rules]]
when       = "anthropic"
to         = [{ provider = "openai", model = "gpt-5" }]
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  body: '{"model":"claude-opus-4-8","messages":[{"role":"user","content":"hi"}]}'
upstreams:
  - host: api.anthropic.com
    status: 200
    body: '{"short":"weak"}'                                       # shorter answer → loses
  - host: api.openai.com
    status: 200
    body: '{"choices":[{"message":{"content":"the better, longer answer"}}]}'  # longer → wins
expect:
  served: 200
  body: 'the better, longer answer'        # the SELECTED winner's body reached the client
  attempts:                                # both dialed CONCURRENTLY, each with its OWN credential
    - host: api.anthropic.com
      path: /v1/messages
      header: { x-api-key: "sk-ant-test" }
    - host: api.openai.com
      path: /v1/chat/completions
      header: { authorization: "Bearer sk-oai-test" }
  extension:
    kind: "core.fanout-trace/v1"
    value:
      reconciliation: "collect-all"
      candidates:                          # candidate-index order (primary first) — deterministic
        - target: "anthropic/claude-opus-4-8"
          outcome: "completed"
        - target: "openai/gpt-5"
          outcome: "completed"
      selected: "openai/gpt-5"
"#;
    fanout(config, scenario).await;
}

/// **First-of-N: the first successful answer wins, the slow loser is cancelled — and accounted
/// HONESTLY.** Anthropic (the primary) HANGS; OpenAI answers immediately. With `first-success`,
/// the engine serves OpenAI the moment it completes and CANCELS the still-pending Anthropic dial.
/// The trace records OpenAI `completed` + `selected`, and Anthropic `cancelled` — NOT a faked
/// zero-usage success (a cancelled provider may have billed mid-flight; the spike says so rather
/// than lie). Both were still dialed through the full governed pipeline (own credentials).
#[tokio::test]
async fn first_of_n_serves_the_fastest_and_cancels_the_rest() {
    let config = r#"
[providers.anthropic]
[providers.openai]

[[credentials]]
provider = "anthropic"
env      = "ANTHROPIC_API_KEY"

[[credentials]]
provider = "openai"
env      = "OPENAI_API_KEY"

[plugins.fanout]

[[plugins.fanout.rules]]
when       = "anthropic"
to         = [{ provider = "openai", model = "gpt-5" }]
reconcile  = "first-success"
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  body: '{"model":"claude-opus-4-8","messages":[{"role":"user","content":"hi"}]}'
upstreams:
  - host: api.anthropic.com
    hang: true                          # never answers → loses the race, gets cancelled
  - host: api.openai.com
    status: 200
    body: '{"choices":[{"message":{"content":"fast answer"}}]}'
expect:
  served: 200
  body: 'fast answer'                   # the FIRST successful answer reached the client
  attempts:                             # both dialed (governed) — Anthropic hung, OpenAI won
    - host: api.anthropic.com
      path: /v1/messages
      header: { x-api-key: "sk-ant-test" }
    - host: api.openai.com
      path: /v1/chat/completions
      header: { authorization: "Bearer sk-oai-test" }
  extension:
    kind: "core.fanout-trace/v1"
    value:
      reconciliation: "first-success"
      candidates:
        - target: "anthropic/claude-opus-4-8"
          outcome: "cancelled"          # honest — NOT a faked zero-usage success
        - target: "openai/gpt-5"
          outcome: "completed"
      selected: "openai/gpt-5"
"#;
    fanout(config, scenario).await;
}

/// **A candidate that fails is excluded; the surviving one still wins.** Anthropic 500s
/// (`failed-status-500` in the trace), OpenAI completes — so the selector has one usable answer
/// and serves it. Proves the reconciler operates over the SUCCESSFUL candidates only, and the
/// trace records each candidate's real outcome (not a faked success).
#[tokio::test]
async fn a_failed_candidate_is_excluded_from_selection() {
    let config = r#"
[providers.anthropic]
[providers.openai]

[plugins.fanout]

[[plugins.fanout.rules]]
when       = "anthropic"
to         = [{ provider = "openai", model = "gpt-5" }]
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  body: '{"model":"claude-opus-4-8","messages":[{"role":"user","content":"hi"}]}'
upstreams:
  - host: api.anthropic.com
    status: 500
    body: 'anthropic exploded'
  - host: api.openai.com
    status: 200
    body: '{"choices":[{"message":{"content":"i survived"}}]}'
expect:
  served: 200
  body: 'i survived'
  attempts:
    - host: api.anthropic.com
      path: /v1/messages
    - host: api.openai.com
      path: /v1/chat/completions
  extension:
    kind: "core.fanout-trace/v1"
    value:
      reconciliation: "collect-all"
      candidates:
        - target: "anthropic/claude-opus-4-8"
          outcome: "failed-status-500"     # the real outcome — not faked
        - target: "openai/gpt-5"
          outcome: "completed"
      selected: "openai/gpt-5"
"#;
    fanout(config, scenario).await;
}
