//! Chapter 2 — auth, driven by the SAME scenario harness as Chapter 1.
//!
//! Each case is a `(config.toml, scenarios.yaml)` pair: build the REAL gateway
//! from the TOML (proving the config parses + boots), then run the YAML through
//! `scenarios::passthrough::run` in both lenses —
//!   * **Internal**: assert the terminal Action *and* the resolved chain (the
//!     chain IS the dynamic-evaluation proof — one rule vs two, `any` vs `all`,
//!     global vs per-provider each produce a different path).
//!   * **External**: `serve` through a recording forwarder — assert the response
//!     and exactly what was dialed (a 401 dials nothing; a forward dials once).
//!
//! No bespoke assertions live here: the config is real TOML, the expectations are
//! YAML, and the harness is the one Chapter 1 already uses.

use spike::config::manager::ConfigSnapshot;
use spike::core::runtime::action::{ActionKind, ContextUpdate, ReactiveAction};
use spike::domain::names::RoutePath;
use spike::domain::request::{Body, Method, Request};
use spike::gateway::Gateway;
use spike::scenarios::passthrough::{run, Mode};

/// Build the gateway from a Chapter-2 TOML config (the same path `main` would
/// load through the file config manager).
fn gateway_from(toml_path: &str) -> Gateway {
    let toml = std::fs::read_to_string(toml_path).unwrap_or_else(|e| panic!("read {toml_path}: {e}"));
    let cfg: ConfigSnapshot = toml::from_str(&toml).unwrap_or_else(|e| panic!("parse {toml_path}: {e}"));
    Gateway::from_config(&cfg).unwrap_or_else(|e| panic!("build {toml_path}: {e}"))
}

/// Run `chapter-2/<stem>.yaml` against `chapter-2/<stem>.toml`, both lenses.
async fn check(stem: &str) {
    let gw = gateway_from(&format!("scenarios/chapter-2/{stem}.toml"));
    let yaml = format!("scenarios/chapter-2/{stem}.yaml");
    run(&gw, &yaml, Mode::Internal).await;
    run(&gw, &yaml, Mode::External).await;
}

#[tokio::test]
async fn one_rule_global() {
    check("single").await;
}

#[tokio::test]
async fn two_rules_any_or() {
    check("any").await;
}

#[tokio::test]
async fn two_rules_all_and() {
    check("all").await;
}

#[tokio::test]
async fn attached_to_one_provider() {
    check("scoped").await;
}

/// The most precise level: `evaluate` exposes not just *which* middleware ran but
/// *what each decided* at its Stage — the per-stage Action trace. A scenario
/// asserts the chain (names); this asserts the **Actions**.
#[tokio::test]
async fn evaluate_exposes_the_per_stage_action_trace() {
    let gw = gateway_from("scenarios/chapter-2/single.toml");
    let req = Request {
        method: Method::Post,
        path: RoutePath::new("/v1/proxy/anthropic/v1/messages"),
        headers: [("x-api-key", "sk-alice")].into_iter().collect(),
        body: Body::default(),
    };
    let decision = gw.evaluate(req).await;

    // `auth:api-key` didn't just "run" — it DECIDED "this is alice", emitting an
    // Identity context update (the gateway now knows who is calling).
    let auth = &decision.steps[0];
    assert_eq!(auth.middleware, "auth:api-key");
    match &auth.kind {
        ActionKind::Context(ContextUpdate::Identity(id)) => assert_eq!(id.id.0, "alice"),
        other => panic!("auth stage should add an Identity, got {other:?}"),
    }

    // `relay` decided Forward — the terminal Action.
    let relay = decision.steps.last().expect("a terminal step");
    assert_eq!(relay.middleware, "relay");
    assert!(matches!(relay.kind, ActionKind::Reactive(ReactiveAction::Forward { .. })));
}
