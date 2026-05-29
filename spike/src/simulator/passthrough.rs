//! Passthrough scenario harness — "this {config, request} → I expect this
//! Action", run with no server.
//!
//! This is the *library* side: it owns the file parsing and the assertions so a
//! scenario author writes only YAML and a test is a single line
//! (`passthrough::check("…")`). The scenario shape is built from domain types
//! (`Method`, `RoutePath`, `Headers`, `StatusCode`, `Hostname`) — no naked
//! primitives leak into the spec, and the serde plumbing stays in here.

use serde::Deserialize;

use crate::domain::names::{Hostname, RoutePath, StatusCode};
use crate::domain::provider::Provider;
use crate::domain::request::{Headers, Method, Request};
use crate::passthrough::decide;
use crate::pipeline::action::ReactiveAction;
use crate::providers::{registry, ProviderKey};

#[derive(Deserialize)]
struct ScenarioFile {
    providers: Vec<ProviderKey>,
    scenarios: Vec<Scenario>,
}

#[derive(Deserialize)]
struct Scenario {
    name: String,
    request: ReqSpec,
    expect: Expect,
}

#[derive(Deserialize)]
struct ReqSpec {
    method: Method,
    path: RoutePath,
    #[serde(default)]
    headers: Headers,
}

/// Exactly one of these is set — the expected decision for the request.
#[derive(Deserialize)]
struct Expect {
    #[serde(default)]
    reject: Option<StatusCode>,
    #[serde(default)]
    forward: Option<ExpectedUpstream>,
}

#[derive(Deserialize)]
struct ExpectedUpstream {
    host: Hostname,
    path: RoutePath,
}

impl Expect {
    fn matches(&self, action: &ReactiveAction) -> Result<(), String> {
        match (self.reject, &self.forward, action) {
            (Some(want), None, ReactiveAction::Reject { status, .. }) if *status == want => Ok(()),
            (None, Some(up), ReactiveAction::Forward { upstream })
                if upstream.host == up.host && upstream.path == up.path =>
            {
                Ok(())
            }
            (_, _, got) => Err(format!("expected {}, got {:?}", self.describe(), got)),
        }
    }

    fn describe(&self) -> String {
        match (self.reject, &self.forward) {
            (Some(s), _) => format!("Reject({s})"),
            (_, Some(u)) => format!("Forward({}{})", u.host, u.path),
            _ => "<empty expectation>".to_string(),
        }
    }
}

/// Run every scenario in `path` and panic with a readable summary if any fail.
/// Designed so the test is a single import-free line.
pub fn check(path: &str) {
    let yaml = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {path}: {e}"));
    let file: ScenarioFile =
        serde_yaml::from_str(&yaml).unwrap_or_else(|e| panic!("parse {path}: {e}"));

    let reg = registry();
    let providers: Vec<Box<dyn Provider>> = file
        .providers
        .iter()
        .map(|k| reg.build(k).expect("known provider"))
        .collect();

    let failures: Vec<String> = file
        .scenarios
        .iter()
        .filter_map(|s| {
            let req = Request {
                method: s.request.method,
                path: s.request.path.clone(),
                headers: s.request.headers.clone(),
            };
            s.expect.matches(&decide(&req, &providers)).err().map(|diff| format!("  ✗ {}: {diff}", s.name))
        })
        .collect();

    assert!(
        failures.is_empty(),
        "passthrough scenarios in {path} failed:\n{}",
        failures.join("\n")
    );
}
