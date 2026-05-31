//! # Chapter 2 — Auth: the complete test
//!
//! Everything Chapter 2 promises, at every level, in order — from the basic
//! decision to the full HTTP stack. Read top to bottom as the chapter's spec.
//! Configs are the real `scenarios/chapter-2/*.toml`; expectations are the YAML
//! beside them; the harness is the one Chapter 1 uses.
//!
//!   * **Level 1 — the decision**: the YAML suite (one rule, `any`, `all`,
//!     per-provider) asserts the terminal Action + the resolved chain — the chain
//!     is the dynamic-evaluation proof. Plus the per-stage Action trace.
//!   * **Level 2 — served, no network**: the same cases, executed.
//!   * **Level 3 — end to end over HTTP**: CEL auth in front of the real server,
//!     then a live hot-swap to per-provider scope.

mod common;

use std::sync::Arc;

use common::{boot, gateway_from_toml, live};
use spike::core::runtime::action::{ActionKind, ContextUpdate, ReactiveAction};
use spike::core::transport::forward::RecordingForwarder;
use spike::domain::names::{RoutePath, StatusCode};
use spike::domain::request::{Body, Method, Request};
use spike::scenarios::passthrough::{run, Mode};

const ANTHROPIC: &str = "/v1/proxy/anthropic/v1/messages";
const OPENAI: &str = "/v1/proxy/openai/v1/chat/completions";
const STEMS: [&str; 4] = ["single", "any", "all", "scoped"];

/// Build the gateway from `chapter-2/<stem>.toml`, run `chapter-2/<stem>.yaml`.
async fn suite(stem: &str, mode: Mode) {
    let gw = gateway_from_toml(&format!("scenarios/chapter-2/{stem}.toml"));
    run(&gw, &format!("scenarios/chapter-2/{stem}.yaml"), mode).await;
}

// ── Level 1 — the decision (the dynamic chain) ───────────────────────────────

/// One rule, two rules `any`, two rules `all`, and per-provider scope — each
/// asserts the terminal Action AND the resolved chain. The chain differs by
/// config, mode, and request: that divergence is the dynamic evaluation.
#[tokio::test]
async fn level_1_decisions_and_chain() {
    for stem in STEMS {
        suite(stem, Mode::Internal).await;
    }
}

/// The Action up close: `evaluate` shows *what each stage decided*, not just which
/// middleware ran — `auth` emits an Identity, `relay` the terminal Forward.
#[tokio::test]
async fn level_1_the_action_up_close() {
    let gw = gateway_from_toml("scenarios/chapter-2/single.toml");
    let req = Request {
        method: Method::Post,
        path: RoutePath::new(ANTHROPIC),
        headers: [("x-api-key", "sk-alice")].into_iter().collect(),
        body: Body::default(),
    };
    let d = gw.evaluate(req).await;

    // The chain begins with the ingress Resolve.
    assert_eq!(d.steps[0].middleware, "resolve");
    assert!(matches!(d.steps[0].kind, ActionKind::Reactive(ReactiveAction::Resolve { .. })));

    // Then `auth:api-key` decided "this is alice" — an Identity context update.
    let auth = &d.steps[1];
    assert_eq!(auth.middleware, "auth:api-key");
    match &auth.kind {
        ActionKind::Context(ContextUpdate::Identity(id)) => assert_eq!(id.id.0, "alice"),
        other => panic!("auth stage should add an Identity, got {other:?}"),
    }
    // And `relay` decided Forward — the terminal Action.
    let relay = d.steps.last().expect("a terminal step");
    assert_eq!(relay.middleware, "relay");
    assert!(matches!(relay.kind, ActionKind::Reactive(ReactiveAction::Forward { .. })));
}

// ── Level 2 — served, no network ─────────────────────────────────────────────

/// The same cases executed through a recording forwarder: a 401 dials nothing,
/// a forward dials once.
#[tokio::test]
async fn level_2_served() {
    for stem in STEMS {
        suite(stem, Mode::External).await;
    }
}

// ── Level 3 — end to end over HTTP ───────────────────────────────────────────

/// CEL auth in front of the real server: blocked without a credential, allowed
/// with one; then a live hot-swap to per-provider scope (anthropic still gated,
/// openai open).
#[tokio::test]
async fn level_3_end_to_end_over_http() {
    let client = reqwest::Client::new();
    let upstream = Arc::new(RecordingForwarder::returning(StatusCode(200), "model-answer"));

    let gateway = live(gateway_from_toml("scenarios/chapter-2/single.toml"));
    let base = boot(gateway.clone(), upstream.clone()).await;

    // Blocked — no credential → 401 before any forward; nothing dialed.
    let denied = client.post(format!("{base}{ANTHROPIC}")).body("{}").send().await.unwrap();
    assert_eq!(denied.status(), 401);
    assert!(upstream.dialed().is_empty(), "a rejected request dials no upstream");

    // Allowed — the accepted credential authenticates and forwards once.
    let ok = client
        .post(format!("{base}{ANTHROPIC}"))
        .header("x-api-key", "sk-alice")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 200);
    assert_eq!(ok.text().await.unwrap(), "model-answer");
    assert_eq!(upstream.dialed().len(), 1, "authenticated request forwards once");

    // Scoped (live reload) — auth attached to anthropic only; openai forwards open.
    gateway.store(Arc::new(gateway_from_toml("scenarios/chapter-2/scoped.toml")));
    let blocked = client.post(format!("{base}{ANTHROPIC}")).body("{}").send().await.unwrap();
    assert_eq!(blocked.status(), 401, "anthropic still requires auth");
    let open = client.post(format!("{base}{OPENAI}")).body("{}").send().await.unwrap();
    assert_eq!(open.status(), 200, "openai has no auth attached → forwards");
    assert_eq!(upstream.dialed().last().unwrap().host.as_str(), "api.openai.com");
}
