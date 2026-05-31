//! Passthrough scenario harness — "this {request} → I expect this Action", run
//! against a **Gateway you pass in**, in either mode, over the same YAML.
//!
//! The library owns the parsing + assertions, so a scenario author writes only
//! YAML and a test is one line. The scenario shape is built from domain types
//! (`Method`, `RoutePath`, `Headers`, `StatusCode`, `Hostname`) — no naked
//! primitives in the spec, and the serde plumbing stays in here.

use serde::Deserialize;

use crate::domain::names::{Hostname, MiddlewareName, RoutePath, StatusCode};
use crate::domain::request::{Body, Headers, Method, Request};
use crate::domain::targets::Upstream;
use crate::core::transport::forward::{RecordingForwarder, Response};
use crate::gateway::Gateway;
use crate::core::runtime::action::{Action, ActionKind, ContextUpdate, ReactiveAction};

#[derive(Deserialize)]
struct ScenarioFile {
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
    /// Raw request body (e.g. an LLM JSON call) — so a scenario can exercise model
    /// extraction. Default: empty (the route/credential checks need no body).
    #[serde(default)]
    body: String,
}

impl ReqSpec {
    fn build(&self) -> Request {
        Request {
            method: self.method,
            path: self.path.clone(),
            headers: self.headers.clone(),
            body: Body::text(&self.body),
        }
    }
}

/// The expected outcome. The terminal decision (`reject`/`forward`) is what a
/// customer asserts. `chain` is OPTIONAL — when WE specify it, we also verify
/// the request's path through the plugin DAG (the evaluated Action sequence).
#[derive(Deserialize)]
struct Expect {
    #[serde(default)]
    reject: Option<StatusCode>,
    #[serde(default)]
    forward: Option<ExpectedUpstream>,
    /// Optional: the evaluated chain (middleware names in the order they fired).
    #[serde(default)]
    chain: Option<Vec<MiddlewareName>>,
    /// Optional: the FULL action chain — every stage's Action *with payload*, in
    /// order (`Resolve{provider}` … `Forward{…}`). This is the deep view **we**
    /// assert; a customer usually only cares about the terminal `forward`/`reject`.
    #[serde(default)]
    actions: Option<Vec<ExpectedAction>>,
}

#[derive(Deserialize)]
struct ExpectedUpstream {
    host: Hostname,
    path: RoutePath,
}

/// One expected step of the full action chain — name the Action a stage produced
/// (exactly one field set) and the fields that matter.
#[derive(Deserialize)]
struct ExpectedAction {
    #[serde(default)]
    resolve: Option<ExpectedResolve>,
    #[serde(default)]
    forward: Option<ExpectedUpstream>,
    #[serde(default)]
    reject: Option<StatusCode>,
    #[serde(default)]
    identity: Option<ExpectedIdentity>,
}

#[derive(Deserialize)]
struct ExpectedResolve {
    provider: String,
    #[serde(default)]
    model: Option<String>,
}

#[derive(Deserialize)]
struct ExpectedIdentity {
    id: String,
}

/// Match one expected step against the recorded Action (kind + payload).
fn match_step(e: &ExpectedAction, s: &Action) -> Result<(), String> {
    if let Some(r) = &e.resolve {
        return match &s.kind {
            ActionKind::Reactive(ReactiveAction::Resolve { upstream, model }) => {
                if upstream.provider.0 != r.provider {
                    return Err(format!("resolve provider {} ≠ {}", upstream.provider.0, r.provider));
                }
                match (&r.model, model) {
                    (Some(want), Some(got)) if got.0 != *want => {
                        Err(format!("resolve model {} ≠ {want}", got.0))
                    }
                    (Some(want), None) => Err(format!("resolve expected model {want}, got none")),
                    _ => Ok(()),
                }
            }
            other => Err(format!("expected Resolve, got {other:?}")),
        };
    }
    if let Some(u) = &e.forward {
        return match &s.kind {
            ActionKind::Reactive(ReactiveAction::Forward { upstream })
                if upstream.host == u.host && upstream.path == u.path =>
            {
                Ok(())
            }
            other => Err(format!("expected Forward {}{}, got {other:?}", u.host, u.path)),
        };
    }
    if let Some(st) = &e.reject {
        return match &s.kind {
            ActionKind::Reactive(ReactiveAction::Reject { status, .. }) if status == st => Ok(()),
            other => Err(format!("expected Reject({st}), got {other:?}")),
        };
    }
    if let Some(id) = &e.identity {
        return match &s.kind {
            ActionKind::Context(ContextUpdate::Identity(identity)) if identity.id.0 == id.id => Ok(()),
            other => Err(format!("expected Identity({}), got {other:?}", id.id)),
        };
    }
    Err("empty expected action (set one of resolve/forward/reject/identity)".to_string())
}

impl Expect {
    fn describe(&self) -> String {
        match (self.reject, &self.forward) {
            (Some(s), _) => format!("Reject({s})"),
            (_, Some(u)) => format!("Forward({}{})", u.host, u.path),
            _ => "<empty expectation>".to_string(),
        }
    }

    /// Inside / logical: check the produced Action.
    fn matches_action(&self, action: &ReactiveAction) -> Result<(), String> {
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

    /// The deep check (ours): the full action chain matches, step for step —
    /// `Resolve{provider}` … `Forward{…}`. Skipped unless the scenario pins it.
    fn matches_actions(&self, steps: &[Action]) -> Result<(), String> {
        let Some(want) = &self.actions else { return Ok(()) };
        if want.len() != steps.len() {
            let got = steps.iter().map(|s| s.middleware).collect::<Vec<_>>().join(" → ");
            return Err(format!("actions: expected {} steps, got {} [{got}]", want.len(), steps.len()));
        }
        for (i, (e, s)) in want.iter().zip(steps).enumerate() {
            match_step(e, s).map_err(|m| format!("actions[{i}] ({}): {m}", s.middleware))?;
        }
        Ok(())
    }

    /// Outside / real: check the served response + what the gateway dialed.
    fn matches_served(&self, resp: &Response, dialed: &[Upstream]) -> Result<(), String> {
        match (self.reject, &self.forward) {
            // Reject → that status, and the upstream is NEVER dialed.
            (Some(want), None) => {
                if resp.status != want {
                    Err(format!("response status {} ≠ {want}", resp.status))
                } else if !dialed.is_empty() {
                    Err("rejected request still dialed upstream".to_string())
                } else {
                    Ok(())
                }
            }
            // Forward → the fake upstream's canned 200, dialed exactly once at it.
            (None, Some(up)) => match dialed {
                [u] if u.host == up.host && u.path == up.path => {
                    if resp.status == StatusCode(200) {
                        Ok(())
                    } else {
                        Err(format!("forwarded response status {} ≠ 200", resp.status))
                    }
                }
                [u] => Err(format!("dialed {}{}, expected {}{}", u.host, u.path, up.host, up.path)),
                _ => Err(format!("expected exactly one dial, got {}", dialed.len())),
            },
            _ => Err("expectation is neither reject nor forward".to_string()),
        }
    }
}

/// How to evaluate a scenario against the gateway: assert the **decision**
/// (Action, no execution) or the **execution** (serve through a recording
/// forwarder). Same YAML, two lenses, one harness.
#[derive(Debug, Clone, Copy)]
pub enum Mode {
    Internal,
    External,
}

/// Run every scenario in `path` against `gateway` in `mode`; panic with a
/// readable summary if any fail. Designed so a test is one import-free line.
pub async fn run(gateway: &Gateway, path: &str, mode: Mode) {
    let yaml = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {path}: {e}"));
    let file: ScenarioFile =
        serde_yaml::from_str(&yaml).unwrap_or_else(|e| panic!("parse {path}: {e}"));

    let mut failures = Vec::new();
    for s in &file.scenarios {
        let req = s.request.build();
        let result = match mode {
            Mode::Internal => {
                // Inside = run the SAME chain evaluation the HTTP server runs,
                // minus execution. Log the resolved plugin chain (the DAG
                // traversal), then assert the terminal Action.
                let decision = gateway.evaluate(req).await;
                let trace = decision.chain.iter().map(|m| m.as_str()).collect::<Vec<_>>().join(" → ");
                println!("  inside · {} · chain [{}]", s.name, trace);
                // Always assert the terminal Action (the customer-facing
                // decision); additionally verify the evaluated chain IF the
                // scenario pinned one (our deeper check).
                s.expect
                    .matches_action(&decision.action)
                    .and_then(|()| match &s.expect.chain {
                        Some(want) if &decision.chain != want => {
                            Err(format!("chain: expected {:?}, got {:?}", want, decision.chain))
                        }
                        _ => Ok(()),
                    })
                    .and_then(|()| s.expect.matches_actions(&decision.steps))
            }
            Mode::External => {
                // Fresh recorder per scenario so `dialed` is unambiguous.
                let fwd = RecordingForwarder::returning(StatusCode(200), "canned-upstream-response");
                let resp = gateway.serve(req, &fwd).await;
                s.expect.matches_served(&resp, &fwd.dialed())
            }
        };
        if let Err(diff) = result {
            failures.push(format!("  ✗ {}: {diff}", s.name));
        }
    }

    assert!(
        failures.is_empty(),
        "passthrough scenarios in {path} ({mode:?}) failed:\n{}",
        failures.join("\n")
    );
}
