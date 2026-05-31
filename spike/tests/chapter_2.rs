//! # Chapter 2 — Auth, end to end
//!
//! ONE e2e test that reads like the chapter: it boots the real gateway server
//! from the *same* TOML configs the scenario suite uses (`scenarios/chapter-2/`)
//! and walks the auth story over a socket, hot-swapping the config between acts.
//!
//! (The precise per-decision checks — one rule vs two, `any` vs `all`, and the
//! per-stage Action trace — live in `tests/auth.rs` + the YAML scenarios. This is
//! the full-stack capstone: CEL auth in front of a real HTTP server.)
//!
//! The acts:
//!   1. **Blocked** — global auth, no credential → 401 before any forward.
//!   2. **Allowed** — the right credential authenticates and forwards once.
//!   3. **Scoped** — hot-swap to per-provider auth: Anthropic now requires a
//!      credential while OpenAI, with no auth attached, forwards untouched.

mod common;

use std::sync::Arc;

use common::{boot, gateway_from_toml, live};
use spike::core::transport::forward::RecordingForwarder;
use spike::domain::names::StatusCode;

const ANTHROPIC: &str = "/v1/proxy/anthropic/v1/messages";
const OPENAI: &str = "/v1/proxy/openai/v1/chat/completions";

#[tokio::test]
async fn auth_end_to_end() {
    let client = reqwest::Client::new();
    let upstream = Arc::new(RecordingForwarder::returning(StatusCode(200), "model-answer"));

    // Generation 1: global auth (one CEL rule), mounting Anthropic.
    let gateway = live(gateway_from_toml("scenarios/chapter-2/single.toml"));
    let base = boot(gateway.clone(), upstream.clone()).await;

    // ── Act 1 · Blocked ──────────────────────────────────────────────────────
    // No credential → the auth gate rejects 401 at the AuthResolve stage, before
    // anything is forwarded. Nothing dialed.
    let denied = client.post(format!("{base}{ANTHROPIC}")).body("{}").send().await.unwrap();
    assert_eq!(denied.status(), 401);
    assert!(upstream.dialed().is_empty(), "act 1: a rejected request dials no upstream");

    // ── Act 2 · Allowed ──────────────────────────────────────────────────────
    // The accepted credential authenticates (the CEL rule returns an Identity) and
    // the call forwards exactly once.
    let ok = client
        .post(format!("{base}{ANTHROPIC}"))
        .header("x-api-key", "sk-alice")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 200);
    assert_eq!(ok.text().await.unwrap(), "model-answer");
    assert_eq!(upstream.dialed().len(), 1, "act 2: authenticated request forwards once");

    // ── Act 3 · Scoped (live reload) ─────────────────────────────────────────
    // Ship a new config: auth attached to Anthropic ONLY. Anthropic still demands a
    // credential; OpenAI — mounted with no auth — forwards untouched. Same server,
    // same socket, different chain per route.
    gateway.store(Arc::new(gateway_from_toml("scenarios/chapter-2/scoped.toml")));

    let blocked = client.post(format!("{base}{ANTHROPIC}")).body("{}").send().await.unwrap();
    assert_eq!(blocked.status(), 401, "act 3: anthropic still requires auth");

    let open = client.post(format!("{base}{OPENAI}")).body("{}").send().await.unwrap();
    assert_eq!(open.status(), 200, "act 3: openai has no auth attached → forwards");
    let dialed = upstream.dialed();
    assert_eq!(dialed.last().unwrap().host.as_str(), "api.openai.com", "act 3: openai dialed, unauthenticated");
}
