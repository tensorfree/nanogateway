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
