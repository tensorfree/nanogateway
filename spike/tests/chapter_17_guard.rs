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
