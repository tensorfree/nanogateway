//! Chapter 2 — auth. Drives the REAL gateway via `evaluate` with header-carrying
//! requests (the same call the HTTP server makes), asserting the terminal Action
//! AND the resolved chain. The chain is where the dynamic evaluation shows: one
//! rule vs two, `any` vs `all`, global vs per-provider — each produces a
//! *different* path through the plugin DAG.

use std::collections::HashMap;

use spike::config::manager::ConfigSnapshot;
use spike::core::runtime::action::ReactiveAction;
use spike::domain::auth::{AuthConfig, AuthMode, AuthRule};
use spike::domain::names::{LayerName, RoutePath};
use spike::domain::request::{Body, Method, Request};
use spike::gateway::{Decision, Gateway};
use spike::providers::{ProviderMount, ProviderMounts};

const ANTHROPIC: &str = "/v1/proxy/anthropic/v1/messages";
const OPENAI: &str = "/v1/proxy/openai/v1/chat/completions";

// Each rule is a CEL function `request → (identity-map | null)`.
const API_KEY: (&str, &str) = (
    "api-key",
    r#""x-api-key" in request.headers && request.headers["x-api-key"] == "sk-alice"
       ? {"id": "alice", "tenant": "acme", "roles": ["user"]} : null"#,
);
const ADMIN: (&str, &str) = (
    "admin",
    r#""x-admin-token" in request.headers && request.headers["x-admin-token"] == "root"
       ? {"id": "root", "tenant": "acme", "roles": ["superadmin"]} : null"#,
);
// A second factor for `all` mode: requires an `x-tenant` header.
const TENANT: (&str, &str) = (
    "tenant",
    r#""x-tenant" in request.headers
       ? {"id": "alice", "tenant": request.headers["x-tenant"], "roles": ["tenant-verified"]} : null"#,
);

// ── helpers ──────────────────────────────────────────────────────────────────

fn rule((name, cel): (&str, &str)) -> AuthRule {
    AuthRule { name: name.to_string(), cel: cel.to_string() }
}

fn request(path: &str, headers: &[(&str, &str)]) -> Request {
    Request {
        method: Method::Post,
        path: RoutePath::new(path),
        headers: headers.iter().copied().collect(),
        body: Body::default(),
    }
}

/// Auth attached GLOBALLY via `[plugins.auth]` — applies to every mounted route.
/// Mounts both anthropic and openai so the global reach is observable.
fn global_auth(mode: AuthMode, rules: &[(&str, &str)]) -> Gateway {
    let cfg = AuthConfig { mode, rules: rules.iter().copied().map(rule).collect() };
    let mut plugins = HashMap::new();
    plugins.insert(LayerName::new("auth"), serde_yaml::to_value(cfg).unwrap());
    Gateway::from_config(&ConfigSnapshot {
        enable: vec![LayerName::new("auth"), LayerName::new("relay")],
        providers: ProviderMounts::defaults(["anthropic", "openai"]),
        plugins,
        ..Default::default()
    })
    .expect("valid global-auth config")
}

/// Auth attached to ANTHROPIC ONLY via `[providers.anthropic.auth]`. openai is
/// mounted with no auth — its chain must carry none.
fn per_provider_auth(mode: AuthMode, rules: &[(&str, &str)]) -> Gateway {
    let anthropic = ProviderMount {
        auth: Some(AuthConfig { mode, rules: rules.iter().copied().map(rule).collect() }),
        ..Default::default()
    };
    let providers = ProviderMounts::from([("anthropic", anthropic), ("openai", ProviderMount::default())]);
    Gateway::from_config(&ConfigSnapshot {
        enable: vec![LayerName::new("auth"), LayerName::new("relay")],
        providers,
        ..Default::default()
    })
    .expect("valid per-provider-auth config")
}

fn chain(d: &Decision) -> Vec<String> {
    d.chain.iter().map(|m| m.as_str().to_string()).collect()
}

#[track_caller]
fn assert_forwards(d: &Decision) {
    assert!(matches!(d.action, ReactiveAction::Forward { .. }), "expected Forward, got {:?}", d.action);
}

#[track_caller]
fn assert_rejects(d: &Decision, code: u16) {
    match &d.action {
        ReactiveAction::Reject { status, .. } => assert_eq!(status.0, code, "wrong reject status"),
        other => panic!("expected Reject {code}, got {other:?}"),
    }
}

async fn eval(gw: &Gateway, req: Request) -> Decision {
    gw.evaluate(req).await
}

// ── one rule ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn one_rule_match_forwards() {
    let gw = global_auth(AuthMode::Any, &[API_KEY]);
    let d = eval(&gw, request(ANTHROPIC, &[("x-api-key", "sk-alice")])).await;
    assert_forwards(&d);
    assert_eq!(chain(&d), ["auth:api-key", "relay"]);
}

#[tokio::test]
async fn one_rule_missing_credential_is_401() {
    let gw = global_auth(AuthMode::Any, &[API_KEY]);
    let d = eval(&gw, request(ANTHROPIC, &[])).await;
    assert_rejects(&d, 401);
    assert_eq!(chain(&d), ["auth-gate"]);
}

// ── two rules, ANY (OR) — the dynamic chain: only the matching rule fires ──────

#[tokio::test]
async fn any_first_rule_matches_second_drops_out() {
    let gw = global_auth(AuthMode::Any, &[API_KEY, ADMIN]);
    let d = eval(&gw, request(ANTHROPIC, &[("x-api-key", "sk-alice")])).await;
    assert_forwards(&d);
    // `admin` short-circuited — absent from this call's path.
    assert_eq!(chain(&d), ["auth:api-key", "relay"]);
}

#[tokio::test]
async fn any_second_rule_matches_when_first_declines() {
    let gw = global_auth(AuthMode::Any, &[API_KEY, ADMIN]);
    let d = eval(&gw, request(ANTHROPIC, &[("x-admin-token", "root")])).await;
    assert_forwards(&d);
    // `api-key` declined (silent), `admin` authenticated — a *different* chain.
    assert_eq!(chain(&d), ["auth:admin", "relay"]);
}

#[tokio::test]
async fn any_no_rule_matches_is_401() {
    let gw = global_auth(AuthMode::Any, &[API_KEY, ADMIN]);
    let d = eval(&gw, request(ANTHROPIC, &[("x-api-key", "wrong")])).await;
    assert_rejects(&d, 401);
    assert_eq!(chain(&d), ["auth-gate"]);
}

// ── two rules, ALL (AND) — every rule must fire ───────────────────────────────

#[tokio::test]
async fn all_both_rules_must_match() {
    let gw = global_auth(AuthMode::All, &[API_KEY, TENANT]);
    let d = eval(&gw, request(ANTHROPIC, &[("x-api-key", "sk-alice"), ("x-tenant", "acme")])).await;
    assert_forwards(&d);
    // BOTH rules fired (roles unioned onto one Identity) — the longer chain.
    assert_eq!(chain(&d), ["auth:api-key", "auth:tenant", "relay"]);
}

#[tokio::test]
async fn all_one_factor_missing_is_401() {
    let gw = global_auth(AuthMode::All, &[API_KEY, TENANT]);
    // First factor passes, second (x-tenant) is absent → AND fails.
    let d = eval(&gw, request(ANTHROPIC, &[("x-api-key", "sk-alice")])).await;
    assert_rejects(&d, 401);
    assert_eq!(chain(&d), ["auth:api-key", "auth:tenant"]);
}

// ── attach: global vs per-provider ────────────────────────────────────────────

#[tokio::test]
async fn global_auth_covers_every_provider() {
    let gw = global_auth(AuthMode::Any, &[API_KEY]);
    // openai is mounted too; global auth reaches it — no credential → 401.
    let d = eval(&gw, request(OPENAI, &[])).await;
    assert_rejects(&d, 401);
}

#[tokio::test]
async fn per_provider_auth_scopes_to_one_provider() {
    let gw = per_provider_auth(AuthMode::Any, &[API_KEY]);

    // anthropic carries the auth attachment — no credential → 401.
    let blocked = eval(&gw, request(ANTHROPIC, &[])).await;
    assert_rejects(&blocked, 401);
    assert_eq!(chain(&blocked), ["auth-gate"]);

    // openai has NO auth attached: its composition never had an auth Middleware
    // (build-time route scoping), so the same credential-less request forwards.
    let open = eval(&gw, request(OPENAI, &[])).await;
    assert_forwards(&open);
    assert_eq!(chain(&open), ["relay"]);
}

// ── the config is real TOML — these ground the chapter's examples ─────────────

const API_KEY_CEL: &str = r#"'"x-api-key" in request.headers && request.headers["x-api-key"] == "sk-alice" ? {"id": "alice", "tenant": "acme", "roles": ["user"]} : null'"#;

#[tokio::test]
async fn toml_global_auth_parses_and_runs() {
    let toml = format!(
        r#"
enable = ["auth", "relay"]

[providers.anthropic]

[plugins.auth]
mode = "any"

[[plugins.auth.rules]]
name = "api-key"
cel = {API_KEY_CEL}
"#
    );
    let cfg: ConfigSnapshot = toml::from_str(&toml).expect("parse global-auth TOML");
    let gw = Gateway::from_config(&cfg).expect("build from TOML");
    assert_forwards(&gw.evaluate(request(ANTHROPIC, &[("x-api-key", "sk-alice")])).await);
    assert_rejects(&gw.evaluate(request(ANTHROPIC, &[])).await, 401);
}

#[tokio::test]
async fn toml_per_provider_auth_parses_and_scopes() {
    let toml = format!(
        r#"
enable = ["auth", "relay"]

[providers.openai]

[providers.anthropic.auth]
mode = "any"

[[providers.anthropic.auth.rules]]
name = "api-key"
cel = {API_KEY_CEL}
"#
    );
    let cfg: ConfigSnapshot = toml::from_str(&toml).expect("parse per-provider-auth TOML");
    let gw = Gateway::from_config(&cfg).expect("build from TOML");
    assert_rejects(&gw.evaluate(request(ANTHROPIC, &[])).await, 401); // anthropic: auth attached
    assert_forwards(&gw.evaluate(request(OPENAI, &[])).await); // openai: no auth
}
