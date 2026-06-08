//! # Chapter 21 — Admission control: protect the GATEWAY, at the pre-auth door
//!
//! The rate-limit family so far protected the *provider* (ch15) and the *tenant* (ch19/20).
//! **Admission** protects the **gateway itself** — and it runs at a NEW control point (CONTROL-
//! MODEL.md §1): *before identity*, because an IP block / DDoS filter must reject before we spend
//! any work authenticating. This first cut is an IP blocklist → **403** at `INGRESS` (the `guard`
//! shape). The Request carries no connection IP, so the source is read from `x-forwarded-for` —
//! how a real gateway behind a proxy sees the client.
//!
//! (The other admission concern — a **global concurrency cap** — is a deliberate serve-level core
//! seam, because it gates *before a request is accepted* and must hold a slot across the whole
//! request; a fire-once middleware can't. Tracked separately, not folded in here.)

use spike::scenarios::{decide, execute, Drive, Upstream};

/// **A blocked source is rejected 403 at the door — before auth or routing.** The client IP
/// (`x-forwarded-for`'s first value) is on the blocklist → `Reject 403`, no identity resolved, no
/// dial. Asserted at the decision level (the terminal is the whole behavior).
#[tokio::test]
async fn a_blocked_source_is_rejected_403() {
    let config = r#"
[providers.openai]

[plugins.admission]
blocked_ips = ["203.0.113.7"]
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/openai/v1/chat/completions
  headers: { x-forwarded-for: "203.0.113.7, 10.0.0.1" }
  body: '{"model":"gpt-5","messages":[]}'
expect:
  reject: 403
"#;
    decide(config, scenario).await;
}

/// **An allowed source flows through.** A non-blocked IP → admission is silent and the call
/// forwards normally. Proves the blocklist bites only the blocked, not everyone.
#[tokio::test]
async fn an_allowed_source_is_forwarded() {
    let config = r#"
[providers.openai]

[plugins.admission]
blocked_ips = ["203.0.113.7"]
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/openai/v1/chat/completions
  headers: { x-forwarded-for: "198.51.100.42" }
  body: '{"model":"gpt-5","messages":[]}'
upstream:
  status: 200
  body: '{"choices":[{"message":{"content":"ok"}}]}'
expect:
  forward: { host: api.openai.com, path: /v1/chat/completions }
  body: 'ok'
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
}

/// **The 403 is SERVED — over a real socket too**, and the upstream is never dialed (the reject is
/// pre-auth, pre-dispatch). The decision-level proof, delivered end-to-end.
#[tokio::test]
async fn a_blocked_source_is_served_403() {
    let config = r#"
[providers.openai]

[plugins.admission]
blocked_ips = ["203.0.113.7"]
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/openai/v1/chat/completions
  headers: { x-forwarded-for: "203.0.113.7" }
  body: '{"model":"gpt-5","messages":[]}'
expect:
  served: 403
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
    execute(Drive::OverHttp, Upstream::Mock, config, scenario).await;
}

/// **No source header → not blocked.** We can't block what we can't identify; an absent
/// `x-forwarded-for` is admitted (a stricter deployment could reject unattributable traffic). Proves
/// the filter keys on the header and fails *open* on absence, not closed.
#[tokio::test]
async fn an_unidentifiable_source_is_admitted() {
    let config = r#"
[providers.openai]

[plugins.admission]
blocked_ips = ["203.0.113.7"]
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/openai/v1/chat/completions
  body: '{"model":"gpt-5","messages":[]}'
upstream:
  status: 200
  body: '{"choices":[{"message":{"content":"ok"}}]}'
expect:
  forward: { host: api.openai.com, path: /v1/chat/completions }
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
}
