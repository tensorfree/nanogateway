//! Scenarios — RUN the real gateway against `{config + request} → expected`.
//!
//! One harness, two audiences: the gateway team and customers write the same
//! artifact — a TOML config + a YAML scenario — and it RUNS the real gateway
//! (`evaluate` for the decision, `serve` for execution), the same code the HTTP
//! server runs. Not a simulator.
//!
//! The library owns the parsing + assertions; the scenario shape is built from
//! domain types (`Method`, `RoutePath`, `Headers`, `StatusCode`, `Hostname`) — no
//! naked primitives, and the serde plumbing stays in here.
//!
//! The API is a GRID of two axes: [`decide`] (the decision, no execution) and
//! [`execute`]\([`Drive`] × [`Upstream`]\) — in-process vs over-a-socket, mock
//! forwarder vs the real `HttpForwarder` against a local mock. Each test is a single
//! request; stateful behavior (hot reload) is a Rust unit test in `gateway::tests`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use axum::extract::{Request as AxumRequest, State};
use axum::response::Response as AxumResponse;
use axum::routing::any;
use axum::Router;
use serde::Deserialize;

use crate::config::manager::ConfigSnapshot;
use crate::domain::names::{Hostname, MiddlewareName, RoutePath, StatusCode};
use crate::domain::request::{Body, Headers, Method, Request};
// The RESOLVED upstream (provider + host + path) — aliased so the harness's own
// `Upstream` knob (mock vs local-http) can keep that name without colliding.
use crate::domain::targets::Upstream as ResolvedUpstream;
use crate::core::transport::forward::{Forwarder, HttpForwarder, RecordingForwarder, Response};
use crate::gateway::Gateway;
use crate::providers::ProviderMount;
use crate::core::runtime::action::{Action, ActionKind, ContextUpdate, ReactiveAction};
use crate::core::runtime::executor::StepLog;
use tokio::sync::Notify;

/// One scenario: a request, optionally what the upstream returns, and the
/// expected outcome. A single scenario is its own YAML (no `scenarios:` list) —
/// the single-scenario helpers (`decide` / `execute`) parse this.
#[derive(Deserialize)]
struct Scenario {
    #[serde(default)]
    name: String,
    request: ReqSpec,
    /// What the (mock) upstream returns — so `execute` can assert the
    /// relay passes it through. Default: a 200 with a canned body.
    #[serde(default)]
    upstream: Option<UpstreamResponse>,
    /// MULTIPLE host-keyed upstreams (Chapter 10 fallback): each attempt's re-dispatch hits a
    /// DIFFERENT upstream, so the answer + credential differ per attempt. Used only by the
    /// `fallback` harness entry.
    #[serde(default)]
    upstreams: Vec<KeyedUpstream>,
    /// The expected outcome. Optional — a **live** scenario (`execute_live`) asserts on
    /// the returned `(status, body)` instead, so it carries no `expect`.
    #[serde(default)]
    expect: Expect,
    /// `cassette_fallback` only: the upstream host whose dial is INJECTED to fail (503), so the
    /// re-dispatch falls through to the REAL second target (recorded/replayed). Lets a cassette
    /// prove fallback over a genuine recorded answer without a flaky real 5xx.
    #[serde(default)]
    fail_first_host: Option<String>,
}

#[derive(Deserialize)]
struct UpstreamResponse {
    #[serde(default = "ok_200")]
    status: StatusCode,
    #[serde(default)]
    body: String,
    /// Response headers the mock upstream returns (e.g. `content-type`). A
    /// faithful relay must hand these back to the client unchanged.
    #[serde(default)]
    headers: Headers,
}

fn ok_200() -> StatusCode {
    StatusCode(200)
}

/// One host-keyed upstream for a multi-attempt fallback scenario: dialing `host` returns this.
#[derive(Deserialize)]
struct KeyedUpstream {
    host: String,
    #[serde(default = "ok_200")]
    status: StatusCode,
    #[serde(default)]
    body: String,
    /// Never respond — for a per-target TIMEOUT test (paired with a `timeout` deadline, the
    /// gateway cuts this dial off and falls back).
    #[serde(default)]
    hang: bool,
    /// Send `status` + one body chunk, then ERROR mid-stream — for the "no fallback after bytes"
    /// test: bytes have reached the client, so a mid-stream break must NOT re-dispatch.
    #[serde(default)]
    stream_then_error: bool,
}

#[derive(Deserialize)]
struct ReqSpec {
    method: Method,
    path: RoutePath,
    /// The query string, sans `?` (e.g. `api-version=2024-01-01`). A faithful relay
    /// must forward it verbatim — dropping it is silent data loss. Default: none.
    #[serde(default)]
    query: Option<String>,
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
            query: self.query.clone(),
            headers: self.headers.clone(),
            body: Body::text(&self.body),
        }
    }
}

/// The expected outcome. The terminal decision (`reject`/`forward`) is what a
/// customer asserts. `chain` is OPTIONAL — when WE specify it, we also verify
/// the request's path through the plugin DAG (the evaluated Action sequence).
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)] // a stray/typo'd field (e.g. a leftover `usage:`) fails LOUDLY, never a vacuous test
struct Expect {
    #[serde(default)]
    reject: Option<StatusCode>,
    #[serde(default)]
    forward: Option<ExpectedUpstream>,
    /// Optional: the evaluated chain (middleware names in the order they fired).
    #[serde(default)]
    chain: Option<Vec<MiddlewareName>>,
    /// Optional: assert a **post-effect plugin value** generically — by the plugin's own
    /// `ContextValue` (`kind` + `to_json`), never a per-plugin struct. `execute` shares a
    /// step log with the gateway (`observe_steps`) and reads, **from the one run that
    /// served the call**, the post-effect `ContextUpdate::Extension` of this `kind` whose
    /// JSON contains `value` (subset). **This is how the harness stays frozen like the
    /// core**: a new plugin's value is testable with ZERO harness change — the plugin's
    /// `to_json` is the only contract. Used for `usage`, `cost`, and anything future. The
    /// post-effect twin of an `actions:` payload assertion.
    #[serde(default)]
    extension: Option<ExpectedExtension>,
    /// Optional: assert NO post-effect `Extension` of this `kind` was produced (e.g. no
    /// usage on a non-2xx answer). The generic "didn't happen" for a plugin value.
    #[serde(default)]
    no_extension: Option<String>,
    /// Optional: the FULL action chain — every stage's Action *with payload*, in
    /// order (`Resolve{provider}` … `Forward{…}`). This is the deep view **we**
    /// assert; a customer usually only cares about the terminal `forward`/`reject`.
    #[serde(default)]
    actions: Option<Vec<ExpectedAction>>,
    /// Optional: a substring the SERVED response body must contain (e.g. `Tokyo`).
    /// Checked in `execute` — proves the relay passed the upstream's body
    /// through to the client. Ignored at the decision level (no body there).
    #[serde(default)]
    body: Option<String>,
    /// Optional (TEST-ONLY affordance): parse the served response body as JSON and assert this
    /// value is a SUBSET of it — so a scenario can read STRUCTURED response fields (the served
    /// `model`, `usage`, `choices[0].message.content`, …) the same generic way `extension:`
    /// reads a plugin value. This is purely a harness convenience for assertions; the gateway
    /// itself never parses the response into JSON to serve it (that stays byte-faithful). Use it
    /// to pin the *served model* (often a dated pin ≠ requested) or any answer field without a
    /// bespoke matcher. Errors if the body isn't JSON.
    #[serde(default)]
    response_json: Option<serde_json::Value>,
    /// Response headers the client must receive (each present with this value) —
    /// proves the relay handed the upstream's headers back. Checked in
    /// `execute`.
    #[serde(default)]
    headers: Headers,
    /// Optional: an in-gateway response served with this exact status and **no upstream
    /// dial** — a plugin **management route** (e.g. `200` mint, `204` revoke). Denials on
    /// those routes use `reject` (401/403) like everywhere else; `served` covers the
    /// success codes the proxy-shaped `forward`/`reject`/200-cassette arms don't.
    #[serde(default)]
    served: Option<StatusCode>,
    /// Optional (fallback): the ordered per-attempt WIRE facts — which host was dialed, on
    /// what path, with which headers RECEIVED (proving credentials/translation re-ran for each
    /// target, from a clean request, not the prior attempt's mutated one). Checked by `fallback`.
    #[serde(default)]
    attempts: Option<Vec<ExpectedAttempt>>,
}

/// One expected dial in a fallback sequence: the host (+ optional path) the gateway dialed and
/// the headers that upstream RECEIVED (e.g. `x-api-key: sk-ant-test` for attempt 1,
/// `authorization: Bearer sk-oai-test` for attempt 2 — different credentials prove a clean
/// re-dispatch through credentials, not a reused wire request).
#[derive(Deserialize)]
struct ExpectedAttempt {
    host: String,
    #[serde(default)]
    path: Option<String>,
    /// Headers the dialed upstream must have received, each with this value.
    #[serde(default)]
    header: std::collections::BTreeMap<String, String>,
    /// A substring the body that upstream received must contain (e.g. the translated body).
    #[serde(default)]
    body_contains: Option<String>,
}

/// A post-effect plugin value to assert, named by the plugin's own `ContextValue`
/// `kind` (e.g. `usage.value/v1`, `pricing.cost`) with an expected JSON **subset** matched
/// against the value's `to_json()`. No per-plugin fields — the plugin defines the shape.
#[derive(Deserialize)]
struct ExpectedExtension {
    kind: String,
    value: serde_json::Value,
}

#[derive(Deserialize)]
struct ExpectedUpstream {
    host: Hostname,
    path: RoutePath,
    /// Optional, asserted only by the real-transport (`LocalHttp`) cell: the METHOD
    /// the upstream must have received (proves the relay preserves the verb).
    #[serde(default)]
    method: Option<Method>,
    /// Optional, `LocalHttp` only: the QUERY STRING (sans `?`) the upstream must
    /// have received — proves the relay forwards `?…` verbatim (dropping it is
    /// silent data loss). `null`/absent means "no query expected".
    #[serde(default)]
    query: Option<String>,
    /// Optional, `LocalHttp` only: headers the upstream must have RECEIVED, each
    /// present with this value — proves credential injection (the gateway's upstream
    /// key) and stripping of the caller's inbound credential.
    #[serde(default)]
    received_headers: std::collections::BTreeMap<String, String>,
    /// Optional, `LocalHttp` only: headers that must be ABSENT at the upstream —
    /// proves the caller's inbound credential was stripped and never leaked.
    #[serde(default)]
    absent_headers: Vec<String>,
    /// Optional, `LocalHttp` only: a substring the BODY the upstream received must contain
    /// — proves a transform rewrote the outbound body (e.g. translation: the customer sent
    /// OpenAI, the upstream received Anthropic Messages JSON).
    #[serde(default)]
    received_body: Option<String>,
    /// Optional: the status the client receives back from a *forwarded* call. Default
    /// `200`. Set it to assert a non-2xx the gateway relayed verbatim (e.g. a provider
    /// `429`) — the gateway dialed, the upstream answered with this.
    #[serde(default)]
    status: Option<StatusCode>,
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
    /// An **enrichment** step: a Middleware stamped the resolved `Identity` onto the
    /// context (the auth `Enrich` an authenticator emits — `apikey`, `idp`, …). We
    /// assert *who* was resolved (id + optional tenant/roles/attributes), which is
    /// the meaningful fact — far more than that some middleware "ran."
    #[serde(default)]
    enrich: Option<ExpectedEnrich>,
    /// A header **injection** step — assert, against the action's *serialized* form
    /// (the audit truth), that it set header `X` to `value`. Generic over any
    /// header-injecting action (credentials today): the value is matched as serialized,
    /// so a secret reads its **hint** (`…eway`, last-4) — proving the plaintext never
    /// appears *and* letting a scenario tell WHICH key was injected (a different key →
    /// a different hint). `source` (optional) is the audit reference substring (which
    /// key + why). One matcher, no per-plugin struct.
    #[serde(default)]
    injects: Option<ExpectedInjection>,
    /// A **delegation** step: a `DelegationChain` was resolved (the `delegation`
    /// plugin). Assert the **Principal** (who authority keys on — commitment #4) and
    /// the ordered **Actor** chain (the who-acted-for-whom audit trail). The
    /// meaningful fact about a multi-hop call, not that some middleware ran.
    #[serde(default)]
    delegation: Option<ExpectedDelegation>,
}

/// "This action resolved a delegation chain: Principal `p`, acting through Actors
/// `[…]`" — earliest-first (the order the Principal delegated outward).
#[derive(Deserialize)]
struct ExpectedDelegation {
    /// The Principal's id (e.g. `alice`) — what authorization decides on.
    principal: String,
    /// The ordered Actor ids, earliest-first (Principal-adjacent first). Empty for a
    /// single-Identity chain.
    #[serde(default)]
    actors: Vec<String>,
}

/// "This action injected header `X` with `value`" — matched against the serialized
/// action, so a `Secret` reads its hint (`…eway`).
#[derive(Deserialize)]
struct ExpectedInjection {
    header: String,
    /// The serialized value the header was set to — a secret reads its hint (`…eway`),
    /// which distinguishes *which* key without revealing it.
    value: String,
    /// Optional substring the action's audit `source` must contain (which key / why).
    #[serde(default)]
    source: Option<String>,
}

#[derive(Deserialize)]
struct ExpectedResolve {
    provider: String,
    #[serde(default)]
    model: Option<String>,
}

#[derive(Deserialize)]
struct ExpectedEnrich {
    /// The resolved identity's id (e.g. `alice`) — who the authenticator stamped.
    id: String,
    #[serde(default)]
    tenant: Option<String>,
    #[serde(default)]
    roles: Option<Vec<String>>,
    /// Workspace memberships the enriched Identity must include — a **subset** check
    /// (each listed node must be present; the full set may carry more, e.g. expanded
    /// ancestors). Part of the Execution Context the call carries.
    #[serde(default)]
    memberships: Option<Vec<String>>,
    /// Each listed attribute must be present on the enriched Identity with this value.
    #[serde(default)]
    attributes: Option<BTreeMap<String, String>>,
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
    if let Some(en) = &e.enrich {
        return match &s.kind {
            ActionKind::Context(ContextUpdate::Identity(id)) => {
                if id.id.0 != en.id {
                    return Err(format!("enrich identity id {} ≠ {}", id.id.0, en.id));
                }
                if let Some(t) = &en.tenant {
                    if id.tenant.0 != *t {
                        return Err(format!("enrich tenant {} ≠ {t}", id.tenant.0));
                    }
                }
                if let Some(want) = &en.roles {
                    let got: BTreeSet<&str> = id.roles.iter().map(String::as_str).collect();
                    let want: BTreeSet<&str> = want.iter().map(String::as_str).collect();
                    if got != want {
                        return Err(format!("enrich roles {got:?} ≠ {want:?}"));
                    }
                }
                if let Some(want) = &en.memberships {
                    let got: BTreeSet<&str> = id.memberships.iter().map(|w| w.0.as_str()).collect();
                    for m in want {
                        if !got.contains(m.as_str()) {
                            return Err(format!("enrich memberships {got:?} missing {m:?}"));
                        }
                    }
                }
                if let Some(want) = &en.attributes {
                    for (k, v) in want {
                        match id.attributes.get(k) {
                            Some(got) if got == v => {}
                            other => return Err(format!("enrich attr {k}: got {other:?}, want {v:?}")),
                        }
                    }
                }
                Ok(())
            }
            other => Err(format!("expected Enrich(identity {}), got {other:?}", en.id)),
        };
    }
    if let Some(inj) = &e.injects {
        // Match against the SERIALIZED action (the audit truth): a `Secret` value reads
        // its hint (`…eway`, last-4), so asserting `value: "…eway"` proves the plaintext
        // never appears AND names which key. Generic over any header-injecting action.
        let json = serde_json::to_value(&s.kind).unwrap_or(serde_json::Value::Null);
        let Some(set) = json.get("set_headers").and_then(|v| v.as_array()) else {
            return Err(format!("expected an action that sets headers, got {:?}", s.kind));
        };
        let found = set.iter().any(|pair| {
            let kv = pair.as_array();
            let name = kv.and_then(|k| k.first()).and_then(|n| n.as_str());
            let val = kv.and_then(|k| k.get(1)).and_then(|v| v.as_str());
            name.is_some_and(|n| n.eq_ignore_ascii_case(&inj.header)) && val == Some(inj.value.as_str())
        });
        if !found {
            return Err(format!("expected injected header {}={:?}, got set_headers {set:?}", inj.header, inj.value));
        }
        if let Some(want) = &inj.source {
            let src = json.get("source").and_then(|v| v.as_str()).unwrap_or("");
            if !src.contains(want.as_str()) {
                return Err(format!("injection source {src:?} doesn't contain {want:?}"));
            }
        }
        return Ok(());
    }
    if let Some(d) = &e.delegation {
        return match &s.kind {
            ActionKind::Context(ContextUpdate::DelegationChain(chain)) => {
                if chain.principal.identity.0 != d.principal {
                    return Err(format!(
                        "delegation principal {} ≠ {}",
                        chain.principal.identity.0, d.principal
                    ));
                }
                let got: Vec<&str> = chain.actors.iter().map(|a| a.identity.0.as_str()).collect();
                let want: Vec<&str> = d.actors.iter().map(String::as_str).collect();
                if got != want {
                    return Err(format!("delegation actors {got:?} ≠ {want:?}"));
                }
                Ok(())
            }
            other => Err(format!("expected DelegationChain(principal {}), got {other:?}", d.principal)),
        };
    }
    Err("empty expected action (set one of resolve/forward/reject/enrich/injects/delegation)".to_string())
}

/// JSON **subset** match: every field in `want` must appear in `got`, equal (recursively
/// subset for objects). Extra fields in `got` are ignored — a scenario pins only the
/// fields of a plugin's `to_json()` it cares about.
fn json_contains(got: &serde_json::Value, want: &serde_json::Value) -> Result<(), String> {
    use serde_json::Value;
    match (got, want) {
        (Value::Object(g), Value::Object(w)) => {
            for (k, wv) in w {
                match g.get(k) {
                    Some(gv) => json_contains(gv, wv).map_err(|e| format!("{k}.{e}"))?,
                    None => return Err(format!("missing field {k:?} (got {got})")),
                }
            }
            Ok(())
        }
        _ if got == want => Ok(()),
        _ => Err(format!("{got} ≠ {want}")),
    }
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

    /// Outside / real: check the served response status + what the gateway dialed.
    fn matches_served(&self, status: StatusCode, dialed: &[ResolvedUpstream]) -> Result<(), String> {
        // An in-gateway response served with an explicit status (a plugin management
        // route: 200 mint, 204 revoke, …) — never dials upstream.
        if let Some(want) = self.served {
            return if !dialed.is_empty() {
                Err(format!("served-from-gateway response still dialed upstream ({} times)", dialed.len()))
            } else if status != want {
                Err(format!("served status {status} ≠ {want}"))
            } else {
                Ok(())
            };
        }
        match (self.reject, &self.forward) {
            // Reject → that status, and the upstream is NEVER dialed.
            (Some(want), None) => {
                if status != want {
                    Err(format!("response status {status} ≠ {want}"))
                } else if !dialed.is_empty() {
                    Err("rejected request still dialed upstream".to_string())
                } else {
                    Ok(())
                }
            }
            // Forward → the upstream's status, dialed exactly once at the host/path.
            // The relayed status defaults to 200; `forward.status` pins a relayed non-2xx.
            (None, Some(up)) => match dialed {
                [u] if u.host == up.host && u.path == up.path => {
                    let want = up.status.unwrap_or(StatusCode(200));
                    if status == want {
                        Ok(())
                    } else {
                        Err(format!("forwarded response status {status} ≠ {want}"))
                    }
                }
                [u] => Err(format!("dialed {}{}, expected {}{}", u.host, u.path, up.host, up.path)),
                _ => Err(format!("expected exactly one dial, got {}", dialed.len())),
            },
            // Neither → SERVED FROM WITHIN the gateway (a recorder cassette / cache
            // hit): a 200, and the upstream is NEVER dialed. The body/headers assert
            // *what* was served (e.g. the recorded answer).
            (None, None) => {
                if !dialed.is_empty() {
                    Err(format!("expected a cassette/cache hit (no dial), but dialed {}", dialed.len()))
                } else if status != StatusCode(200) {
                    Err(format!("served response status {status} ≠ 200"))
                } else {
                    Ok(())
                }
            }
            (Some(_), Some(_)) => Err("expectation sets both reject and forward".to_string()),
        }
    }

    /// A post-effect plugin value, asserted GENERICALLY — by the plugin's own
    /// `ContextValue` (`kind` + `to_json`), scanned from the full trace `steps`. The
    /// harness names no plugin: `usage`, `cost`, and anything future use this one path.
    fn matches_extension(&self, steps: &[Action]) -> Result<(), String> {
        // Collect every `ContextUpdate::Extension` the chain produced, as (kind, json).
        let exts: Vec<(&str, serde_json::Value)> = steps
            .iter()
            .filter_map(|a| match &a.kind {
                ActionKind::Context(ContextUpdate::Extension(v)) => Some((v.kind(), v.to_json())),
                _ => None,
            })
            .collect();
        if let Some(want) = &self.extension {
            let Some((_, got)) = exts.iter().find(|(k, _)| *k == want.kind) else {
                let kinds: Vec<&str> = exts.iter().map(|(k, _)| *k).collect();
                return Err(format!("expected an Extension of kind {:?}, got kinds {kinds:?}", want.kind));
            };
            json_contains(got, &want.value)
                .map_err(|e| format!("extension {:?}: {e}", want.kind))?;
        }
        if let Some(kind) = &self.no_extension {
            if exts.iter().any(|(k, _)| k == kind) {
                return Err(format!("expected NO Extension of kind {kind:?}, but one was produced"));
            }
        }
        Ok(())
    }

    /// The served response body must contain the expected substring (`body:`) AND — when
    /// `response_json:` is pinned — parse as JSON whose structure CONTAINS that value (subset).
    /// The substring check is the cheap "did the answer arrive" test; the JSON check is the
    /// structured one (served `model`, `usage`, nested `choices`), matched by the same
    /// `json_contains` the `extension:` matcher uses. Test-only — the gateway never JSON-parses
    /// the response to serve it.
    fn matches_body(&self, body: &str) -> Result<(), String> {
        if let Some(want) = &self.body {
            if !body.contains(want.as_str()) {
                return Err(format!("response body did not contain {want:?} (got {body:?})"));
            }
        }
        if let Some(want) = &self.response_json {
            let got: serde_json::Value = serde_json::from_str(body)
                .map_err(|e| format!("response_json: served body is not JSON ({e}); got {body:?}"))?;
            json_contains(&got, want).map_err(|e| format!("response_json: {e}"))?;
        }
        Ok(())
    }

    /// Every expected response header must be present on the served response with
    /// the expected value (the relay handed the upstream's headers back).
    fn matches_headers(&self, got: &Headers) -> Result<(), String> {
        for (name, want) in self.headers.iter() {
            match got.get(name) {
                Some(v) if v.0 == want => {}
                Some(v) => return Err(format!("header {name}: {:?} ≠ {want:?}", v.0)),
                None => return Err(format!("missing response header {name:?} (wanted {want:?})")),
            }
        }
        Ok(())
    }
}

// ── Single-scenario helpers ──────────────────────────────────────────────────
// A test writes the CONFIG (TOML) + ONE scenario (YAML) and picks a grid cell. No
// hand-coded forwarder / dial / socket plumbing — adding a plugin and testing it
// is: write config, write a scenario, call `decide` or `execute`.

fn parse_scenario(yaml: &str) -> Scenario {
    serde_yaml::from_str(yaml).unwrap_or_else(|e| panic!("parse scenario: {e}"))
}

/// Build the gateway (no re-host) with an explicit env source — for `Mock`/`Live`
/// cells that need the gateway's upstream secrets (credential resolution).
fn build_gateway_with_env(config: &str, env: crate::credentials::EnvSource) -> Gateway {
    let cfg: ConfigSnapshot = toml::from_str(config).unwrap_or_else(|e| panic!("parse config: {e}"));
    Gateway::from_config_with_env(&cfg, env).unwrap_or_else(|e| panic!("build config: {e}"))
}

/// Load `~/Development/.env` into a `Fixed` env source — so a credential test can
/// inject **real** provider keys for a live check. Parses `KEY=VALUE` lines (strips
/// `export `, surrounding quotes, `#` comments). Returns an empty source if the file
/// is absent, so a live test can `skip` cleanly in CI.
pub fn dev_env() -> crate::credentials::EnvSource {
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    if let Ok(home) = std::env::var("HOME") {
        if let Ok(text) = std::fs::read_to_string(format!("{home}/Development/.env")) {
            for line in text.lines() {
                let line = line.trim().strip_prefix("export ").unwrap_or(line.trim());
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                if let Some((k, v)) = line.split_once('=') {
                    let v = v.trim().trim_matches(|c| c == '"' || c == '\'');
                    map.insert(k.trim().to_string(), v.to_string());
                }
            }
        }
    }
    crate::credentials::EnvSource::Fixed(map)
}

/// Mint an HS256 JWT for tests — the IdP side of "issue a token." `claims_json` is
/// a JSON object (e.g. `{"sub":"alice","org_id":"acme"}`). A test signs with the
/// same secret its `[plugins.idp.backend]` validates against, then puts the token in
/// an `Authorization: Bearer …` header. (A JWT can't be a static literal — it's
/// signed — so this is the one piece a scenario computes rather than inlines.)
pub fn mint_hs256(secret: &str, claims_json: &str) -> String {
    use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
    let claims: serde_json::Value =
        serde_json::from_str(claims_json).unwrap_or_else(|e| panic!("mint_hs256: bad claims json: {e}"));
    encode(&Header::new(Algorithm::HS256), &claims, &EncodingKey::from_secret(secret.as_bytes()))
        .unwrap_or_else(|e| panic!("mint_hs256: encode failed: {e}"))
}

/// **Negative build check.** Build the gateway from `config` and assert it
/// REFUSES — returning an error whose message contains `needle`. This is how a
/// test proves a misconfiguration fails fast *at build*, never at request time:
/// e.g. an `authorize` plugin with no authenticator to provide its required
/// `auth-context-resolved` Capability. A misconfigured gateway must not start.
pub fn refuses_to_build(config: &str, needle: &str) {
    let cfg: ConfigSnapshot = toml::from_str(config).unwrap_or_else(|e| panic!("parse config: {e}"));
    match Gateway::from_config(&cfg) {
        Ok(_) => panic!("expected the build to FAIL (containing {needle:?}), but it succeeded"),
        Err(e) => {
            let msg = e.to_string();
            assert!(msg.contains(needle), "build error {msg:?} did not contain {needle:?}");
        }
    }
}

/// The mock upstream a scenario serves against — its declared response, else a
/// canned 200. Records every dial so `execute` can assert it.
fn forwarder_from(upstream: &Option<UpstreamResponse>) -> RecordingForwarder {
    match upstream {
        Some(u) => {
            let mut fwd = RecordingForwarder::returning(u.status, &u.body);
            for (name, value) in u.headers.iter() {
                fwd = fwd.with_header(name, value);
            }
            fwd
        }
        None => RecordingForwarder::returning(StatusCode(200), "canned-upstream-response"),
    }
}

fn upstream_forwarder(s: &Scenario) -> RecordingForwarder {
    forwarder_from(&s.upstream)
}

/// Wait for the gateway's **async** post-effect pass to finish — it runs off the response
/// path now, so a test drains the body, then awaits this, then reads the step log. A short
/// timeout turns a wiring bug into a loud failure instead of a hang. (`notify_one` before
/// `notified().await` is not lost — tokio stores one permit — so there's no race.)
async fn await_post_effect(done: &Notify) {
    // FAIL LOUD on timeout — a missed `signal_done` (e.g. a serve path that drops the
    // completion signal) would otherwise hang silently or mask a bug. Post-effect is fast;
    // 5s is a generous ceiling.
    if tokio::time::timeout(std::time::Duration::from_secs(5), done.notified()).await.is_err() {
        panic!("post-effect did not signal completion within 5s — a serve path likely dropped the `done` signal (every exit must `signal_done`)");
    }
}

fn reqwest_method(m: Method) -> reqwest::Method {
    match m {
        Method::Get => reqwest::Method::GET,
        Method::Post => reqwest::Method::POST,
        Method::Put => reqwest::Method::PUT,
        Method::Patch => reqwest::Method::PATCH,
        Method::Delete => reqwest::Method::DELETE,
        Method::Head => reqwest::Method::HEAD,
        Method::Options => reqwest::Method::OPTIONS,
    }
}

/// **Level 1 — the decision.** Build the gateway from `config`, evaluate the
/// scenario's request, assert the terminal Action (+ `chain` + per-stage trace).
/// No server, no network.
pub async fn decide(config: &str, scenario: &str) {
    decide_with_env(config, scenario, crate::credentials::EnvSource::Process).await
}

/// [`decide`] with an explicit env source — so a DECISION-level test can assert a
/// credential-injection action (which needs the gateway's secret resolved from a
/// `Fixed` env, like the credential `execute` tests). Still no server, no network: it
/// asserts the redacted `RewriteRequest` action, not the wire.
pub async fn decide_with_env(config: &str, scenario: &str, env: crate::credentials::EnvSource) {
    if let Err(e) = try_decide(config, scenario, env).await {
        panic!("{e}");
    }
}

/// The decision logic as a `Result` — `decide`/`decide_with_env` panic on `Err`; the
/// harness's own `#[cfg(test)]` matcher-teeth tests assert it. One place computes the
/// verdict; the entry points only differ in how they treat it.
async fn try_decide(config: &str, scenario: &str, env: crate::credentials::EnvSource) -> Result<(), String> {
    let gw = build_gateway_with_env(config, env);
    let s = parse_scenario(scenario);
    // `decide` asserts the PLAN only (no execution). A scenario that sets execution-only
    // expectations would pass VACUOUSLY here — `decide` never reads them. Fail loud so a
    // mis-targeted assertion can't silently rot. (`deny_unknown_fields` can't catch this —
    // the fields are valid on `Expect`, just unread on this path.)
    if s.expect.extension.is_some()
        || s.expect.no_extension.is_some()
        || s.expect.body.is_some()
        || s.expect.served.is_some()
        || s.expect.headers.iter().next().is_some()
    {
        return Err(format!(
            "decision · {}: sets execution-only expectations (extension / no_extension / body / headers / served) — use `execute`, not `decide`",
            s.name
        ));
    }
    let d = gw.evaluate(s.request.build()).await;
    let r = s
        .expect
        .matches_action(&d.action)
        .and_then(|()| match &s.expect.chain {
            Some(want) if &d.chain != want => Err(format!("chain: expected {want:?}, got {:?}", d.chain)),
            _ => Ok(()),
        })
        .and_then(|()| s.expect.matches_actions(&d.steps));
    r.map_err(|e| format!("decision · {}: {e}", s.name))
}

// ── The execution grid — two independent axes ────────────────────────────────
// How a test EXECUTES the decision is a 2×2 grid, not a ladder. `decide` (above)
// is the separate no-execution corner; `execute` covers the rest.

/// Axis A — does the request cross a real socket?
#[derive(Debug, Clone, Copy)]
pub enum Drive {
    /// Call `gw.serve(req, forwarder)` directly — no HTTP server.
    InProcess,
    /// Run the real axum server (the one `main` boots) and send over a socket.
    OverHttp,
}

/// Axis B — what actually executes the forward (the upstream).
#[derive(Debug, Clone, Copy)]
pub enum Upstream {
    /// `RecordingForwarder`: returns a canned response, records the dial. No
    /// network, no real transport — asserts the DIAL (host + path).
    Mock,
    /// The REAL `HttpForwarder` against a localhost mock-provider server (the
    /// providers are re-hosted to it). Exercises the actual transport — asserts
    /// the upstream RECEIVED the right path/headers, and the relayed response.
    LocalHttp,
    /// The REAL `HttpForwarder` against the **real provider** (no re-host). Hits the
    /// network with the gateway's actual upstream key — asserts only the RESPONSE
    /// (we don't control the real upstream, so we can't assert what it received).
    /// For live smoke tests; keep these `#[ignore]` so CI stays hermetic.
    Live,
}

/// **Execute** a scenario at a grid cell — `Drive × Upstream`. Secrets come from the
/// process environment; use [`execute_with_env`] to inject them (credential / live
/// tests). `decide` is the separate no-execution corner.
pub async fn execute(drive: Drive, upstream: Upstream, config: &str, scenario: &str) {
    execute_with_env(drive, upstream, config, scenario, crate::credentials::EnvSource::Process).await
}

/// [`execute`] with an explicit env source for the gateway's upstream secrets — a
/// `Fixed` map for hermetic credential tests (see [`fixed_env`]), or [`dev_env`] for a
/// `Live` call with real keys. The grid is the same; `env` is orthogonal.
pub async fn execute_with_env(
    drive: Drive,
    upstream: Upstream,
    config: &str,
    scenario: &str,
    env: crate::credentials::EnvSource,
) {
    if let Err(e) = try_execute(drive, upstream, config, scenario, env).await {
        panic!("{e}");
    }
}

/// A **sequential scenario** — several requests through ONE gateway, as a single self-contained
/// unit (the multi-call analog of a `scenario`). Each `step` IS a scenario (its own request +
/// canned upstream + expect), so a step is as expressive as a one-shot `execute`. Read as one
/// YAML doc, it keeps a stateful test self-contained — no Rust-side array of scenario strings.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Sequence {
    steps: Vec<Scenario>,
}

/// **Execute a sequential scenario** — build the gateway ONCE (so a plugin's in-memory state
/// persists: rate-limit counters, budgets, session aggregates), then serve each `step` in order
/// against its own canned upstream (`Upstream::Mock` semantics, in-process). Each step is asserted
/// with the SAME matchers `execute` uses (`matches_served`/`matches_body`/`matches_headers`/
/// `matches_extension`) — no second matcher to keep honest, and the teeth are the ones already
/// proven. The single-request analog is [`execute`]; this is the stateful-across-calls one.
pub async fn execute_sequence(config: &str, scenario: &str) {
    if let Err(e) = try_execute_sequence(config, scenario).await {
        panic!("{e}");
    }
}

/// The sequence logic as a `Result` — `execute_sequence` panics on `Err`; the harness's own
/// matcher-teeth (`sequence_caught`) assert it actually fails when a step's expectation is wrong.
async fn try_execute_sequence(config: &str, scenario: &str) -> Result<(), String> {
    let seq: Sequence = serde_yaml::from_str(scenario).map_err(|e| format!("parse sequence: {e}"))?;
    // ONE gateway for the whole sequence — that's the point: state accumulates across steps.
    let mut gw = build_gateway_with_env(config, crate::credentials::EnvSource::Process);
    for (i, step) in seq.steps.iter().enumerate() {
        let label =
            if step.name.is_empty() { format!("step {i}") } else { format!("step {i} ({})", step.name) };
        // Mock semantics: the recording forwarder doesn't capture what the upstream RECEIVED, so a
        // step asserting wire-receipt fields would pass vacuously — fail loud (mirrors `execute`).
        if let Some(f) = &step.expect.forward {
            if !f.received_headers.is_empty()
                || !f.absent_headers.is_empty()
                || f.method.is_some()
                || f.query.is_some()
                || f.received_body.is_some()
            {
                return Err(format!(
                    "sequence {label}: `forward` sets wire-receipt fields — those need `Upstream::LocalHttp`, not a sequence"
                ));
            }
        }
        let fwd = Arc::new(upstream_forwarder(step));
        // Per-step observe machinery (same as `execute`), so a step can assert a post-effect
        // `extension:` too — awaited only when the step actually asserts one.
        let steps: StepLog = Arc::new(Mutex::new(Vec::new()));
        let done = Arc::new(Notify::new());
        gw.observe(steps.clone(), done.clone());
        let resp = gw.serve(step.request.build(), &*fwd).await;
        let status = resp.status;
        let headers = resp.headers;
        let body = String::from_utf8_lossy(&resp.body.collect().await).into_owned();
        if step.expect.extension.is_some() || step.expect.no_extension.is_some() {
            await_post_effect(&done).await;
        }
        let recorded = steps.lock().unwrap_or_else(|p| p.into_inner()).clone();
        step.expect
            .matches_served(status, &fwd.dialed())
            .and_then(|()| step.expect.matches_body(&body))
            .and_then(|()| step.expect.matches_headers(&headers))
            .and_then(|()| step.expect.matches_extension(&recorded))
            .map_err(|e| format!("sequence {label}: {e}"))?;
    }
    Ok(())
}

/// The execution logic as a `Result` — `execute*` panic on `Err`; the harness's own
/// `#[cfg(test)]` matcher-teeth tests assert it. One verdict, the entry points differ
/// only in how they treat it.
async fn try_execute(
    drive: Drive,
    upstream: Upstream,
    config: &str,
    scenario: &str,
    env: crate::credentials::EnvSource,
) -> Result<(), String> {
    let s = parse_scenario(scenario);
    match upstream {
        Upstream::Mock => {
            // The Mock forwarder records only the DIAL (host+path), not what the upstream
            // RECEIVED — so a scenario that asserts wire-receipt fields under `Mock` would
            // pass VACUOUSLY (the fields are never read). Those need `LocalHttp` (a real
            // transport to a recording server). Fail loud, mirroring the `decide` guard.
            if let Some(f) = &s.expect.forward {
                if !f.received_headers.is_empty()
                    || !f.absent_headers.is_empty()
                    || f.method.is_some()
                    || f.query.is_some()
                    || f.received_body.is_some()
                {
                    return Err(format!(
                        "{drive:?}/mock · {}: `forward` sets wire-receipt fields (received_headers / absent_headers / method / query / received_body) — those are only asserted under `Upstream::LocalHttp`",
                        s.name
                    ));
                }
            }
            let mut gw = build_gateway_with_env(config, env);
            let fwd = Arc::new(upstream_forwarder(&s));
            // Share a step log + a completion signal with the gateway BEFORE it serves —
            // the same shared-`Arc` trick `fwd.dialed()` uses to read dials back over a
            // socket. Post-effect now runs ASYNC (the response returns first), so: drive
            // (drains the body), AWAIT `done` (post-effect finished), THEN read the steps.
            // The chain is never run twice; assertions still read the ONE run that served.
            let steps: StepLog = Arc::new(Mutex::new(Vec::new()));
            let done = Arc::new(Notify::new());
            gw.observe(steps.clone(), done.clone());
            let (status, headers, body) =
                drive_once(drive, gw, fwd.clone() as Arc<dyn Forwarder>, s.request.build()).await;
            // Only wait for post-effect when the scenario actually asserts post-effect state
            // (an `extension`). A management-route call (`served:`) never reaches `serve`'s
            // post-effect plane, and a plain forward with nothing to assert doesn't need it —
            // awaiting either would just hit the timeout for no reason.
            if s.expect.extension.is_some() || s.expect.no_extension.is_some() {
                await_post_effect(&done).await;
            }
            let recorded = steps.lock().unwrap_or_else(|p| p.into_inner()).clone();
            s.expect
                .matches_served(status, &fwd.dialed())
                .and_then(|()| s.expect.matches_body(&body))
                .and_then(|()| s.expect.matches_headers(&headers))
                .and_then(|()| s.expect.matches_extension(&recorded))
                .map_err(|e| format!("{drive:?}/mock · {}: {e}", s.name))
        }
        Upstream::LocalHttp => {
            // A real localhost server stands in for the provider; re-host every
            // mount to it so the REAL `HttpForwarder` dials it over HTTP.
            let mock = boot_local_upstream(&s).await;
            let gw = build_gateway_rehosted_with_env(config, &mock.host, env);
            let fwd: Arc<dyn Forwarder> = Arc::new(HttpForwarder::new());
            let req = s.request.build();
            let (status, headers, body) = drive_once(drive, gw, fwd, req.clone()).await;
            matches_local(&s.expect, &mock.received(), &req, status, &body, &headers)
                .map_err(|e| format!("{drive:?}/local-http · {}: {e}", s.name))
        }
        Upstream::Live => {
            // No re-host: the real `HttpForwarder` dials the real provider host.
            let gw = build_gateway_with_env(config, env);
            let fwd: Arc<dyn Forwarder> = Arc::new(HttpForwarder::new());
            let (status, headers, body) = drive_once(drive, gw, fwd, s.request.build()).await;
            matches_live(&s.expect, status, &body, &headers)
                .map_err(|e| format!("{drive:?}/live · {}: {e}", s.name))
        }
    }
}

/// Build a `Fixed` env source from `(name, value)` pairs — the ergonomic input for
/// hermetic credential scenarios (deterministic secrets, no process-env mutation).
pub fn fixed_env(pairs: &[(&str, &str)]) -> crate::credentials::EnvSource {
    crate::credentials::EnvSource::Fixed(
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
    )
}

/// **One cassette call — replay if it's recorded, record the real call if it isn't.**
/// This is record-once/replay-forever as a single entry point (classic VCR "auto" mode).
/// The scenario carries **no `upstream:`** — the cassette *is* the upstream: a recorded
/// answer is replayed, or (first time) the real provider is dialed and its answer
/// recorded. The config points `recorder` at the **filesystem** backend (the CI-relevant
/// one — S3 & co. slot into the same `Cassettes` seam later), and the request carries
/// `tensorzero-vcr: <id>`.
///
/// - **Cassette present** (committed under `tests/fixtures/cassettes/`) → HIT → the answer
///   is replayed and the upstream is **never dialed** (hermetic: no network, no key — this
///   is the CI path). Holds for unary *and* streamed recordings (stored chunk-for-chunk).
/// - **Cassette absent** → MISS → the call forwards to the **real provider** and records
///   the answer; commit the `<id>__<hash>.json` file and every later run replays it. (A
///   dev action — needs a real key/network; record-once never overwrites an existing one.)
///
/// The chapter's whole pre-effect chain still runs on a HIT (the recorder shortcuts at
/// `FULFILL`, *after* auth / credentials / resolve), so a replayed call is still
/// authenticated and attributed. Asserts the served answer (`expect`: body / headers /
/// post-effect `extension:`). Secrets come from the process env (a dev recording resolves
/// real upstream keys); on replay none are touched.
pub async fn cassette(config: &str, scenario: &str) {
    let s = parse_scenario(scenario);
    assert!(
        s.upstream.is_none(),
        "cassette · {}: a cassette scenario must NOT set `upstream:` — the cassette IS the upstream (it's replayed, or the real provider is recorded)",
        s.name,
    );
    // Secrets from `~/Development/.env` (via `dev_env`) — so a MISS that forwards to the
    // real provider resolves real upstream keys (a `[[credentials]] env = "…"` rule). A
    // HIT replays and touches no secret. CI runs on committed fixtures → always a HIT.
    let mut gw = build_gateway_with_env(config, dev_env());
    // Observe the run's steps so a cassette can assert POST-EFFECT plugin behavior on the
    // replayed answer too (e.g. `usage` extracted from the recording) — the same depth as
    // a live call, proving the plugins run on a HIT, not just that bytes came back.
    let steps: StepLog = Arc::new(Mutex::new(Vec::new()));
    let done = Arc::new(Notify::new());
    gw.observe(steps.clone(), done.clone());
    // The REAL forwarder: a MISS records the real provider's answer; a HIT never reaches
    // it (the recorder shortcuts the forward at `FULFILL`), so replay is hermetic *by
    // construction* — no network, no key.
    let fwd: Arc<dyn Forwarder> = Arc::new(HttpForwarder::new());
    let r = gw.serve(s.request.build(), &*fwd).await;
    let status = r.status;
    let headers = r.headers.clone();
    let body = String::from_utf8_lossy(&r.body.collect().await).into_owned();
    // Post-effect (incl. the recorder WRITING the cassette on a MISS) runs async — await it
    // before reading steps / before the process exits, so a fresh recording isn't lost.
    await_post_effect(&done).await;
    let recorded = steps.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let verdict = s
        .expect
        .matches_body(&body)
        .and_then(|()| s.expect.matches_headers(&headers))
        .and_then(|()| s.expect.matches_extension(&recorded))
        .map_err(|e| format!("cassette · {}: {e} (served status {status})", s.name));
    if let Err(e) = verdict {
        panic!("{e}");
    }
}

/// **Prove the response is delivered BEFORE post-effect runs** — post-effect is async, off
/// the response path. With the body still un-drained, `serve` has already returned, but
/// post-effect (which only runs at end-of-stream) has NOT — so no `Extension` is recorded
/// yet. Drain the body, await post-effect, and now the `Extension` is there. Were post-effect
/// synchronous (blocking the response, the old behavior), the first check would already see
/// it. Names no plugin — it asserts the generic property over any post-effect `Extension`.
/// The scenario provides an `upstream:` whose answer a post-effect plugin (e.g. `usage`)
/// derives an `Extension` from.
pub async fn assert_response_precedes_post_effect(config: &str, scenario: &str) {
    let s = parse_scenario(scenario);
    let mut gw = build_gateway_with_env(config, crate::credentials::EnvSource::Process);
    let steps: StepLog = Arc::new(Mutex::new(Vec::new()));
    let done = Arc::new(Notify::new());
    gw.observe(steps.clone(), done.clone());
    let fwd = Arc::new(upstream_forwarder(&s));
    let resp = gw.serve(s.request.build(), &*fwd).await;
    // The response is in hand and the body is NOT yet drained → post-effect cannot have run.
    let before = steps.lock().unwrap_or_else(|p| p.into_inner()).clone();
    assert!(
        !has_extension(&before),
        "a post-effect Extension appeared BEFORE the response body was delivered — post-effect must be deferred (async); steps: {before:?}"
    );
    // Draining the body triggers the deferred post-effect; await it, then it's there.
    let _ = resp.body.collect().await;
    await_post_effect(&done).await;
    let after = steps.lock().unwrap_or_else(|p| p.into_inner()).clone();
    assert!(
        has_extension(&after),
        "post-effect produced no Extension after the body drained — expected the plugin to run"
    );
}

fn has_extension(steps: &[Action]) -> bool {
    steps.iter().any(|a| matches!(&a.kind, ActionKind::Context(ContextUpdate::Extension(_))))
}

/// **Prove a cassette HIT does NOT fall through to a real forward.** A shortcut terminal (a
/// cassette replay) that claimed the response must cause the pipeline to SKIP the Effect —
/// otherwise `relay` also runs and the decision/audit trace shows a `Forward` that never
/// executes (the bug). Serves with a Mock forwarder (a HIT never dials it) and asserts the
/// executed steps contain NO `Forward` and the upstream was not dialed. Generic: `Forward`
/// is a core action; the scenario supplies the cassette config + `tensorzero-vcr` header.
pub async fn assert_serve_does_not_forward(config: &str, scenario: &str) {
    let s = parse_scenario(scenario);
    let mut gw = build_gateway_with_env(config, crate::credentials::EnvSource::Process);
    let steps: StepLog = Arc::new(Mutex::new(Vec::new()));
    let done = Arc::new(Notify::new());
    gw.observe(steps.clone(), done.clone());
    let fwd = Arc::new(upstream_forwarder(&s));
    let r = gw.serve(s.request.build(), &*fwd).await;
    let _ = r.body.collect().await;
    await_post_effect(&done).await;
    let recorded = steps.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let forwarded = recorded
        .iter()
        .any(|a| matches!(&a.kind, ActionKind::Reactive(ReactiveAction::Forward { .. })));
    assert!(
        !forwarded,
        "cassette · {}: the decision trace contains a `Forward` — a cassette HIT must skip the effect, not fall through to a real forward",
        s.name
    );
    assert!(
        fwd.dialed().is_empty(),
        "cassette · {}: the upstream was dialed on a cassette HIT (it should be served from the recording)",
        s.name
    );
}

/// One recorded dial against the multi-upstream forwarder — the wire facts a fallback test
/// asserts: WHERE it dialed and WHAT that upstream received (headers prove the credential,
/// body proves the translation, both prove the request was rebuilt clean per attempt).
#[derive(Clone)]
struct FallbackDial {
    upstream: ResolvedUpstream,
    headers: Headers,
    body: Vec<u8>,
}

/// A fake fleet of upstreams keyed by HOST: each attempt's re-dispatch dials a different host
/// and gets that host's canned response. Records every dial (with the headers/body it received)
/// so a fallback test can assert the second attempt used different credentials than the first.
/// What a keyed upstream does when dialed — a unary canned response, a hang (never respond), or
/// one chunk then a mid-stream error.
#[derive(Clone)]
enum UpstreamBehavior {
    Unary(StatusCode, String),
    Hang,
    StreamThenError(StatusCode, String),
}

struct MultiUpstreamForwarder {
    responses: std::collections::HashMap<String, UpstreamBehavior>,
    dials: Mutex<Vec<FallbackDial>>,
}

impl MultiUpstreamForwarder {
    fn new(upstreams: &[KeyedUpstream]) -> Self {
        Self {
            responses: upstreams
                .iter()
                .map(|u| {
                    let behavior = if u.hang {
                        UpstreamBehavior::Hang
                    } else if u.stream_then_error {
                        UpstreamBehavior::StreamThenError(u.status, u.body.clone())
                    } else {
                        UpstreamBehavior::Unary(u.status, u.body.clone())
                    };
                    (u.host.clone(), behavior)
                })
                .collect(),
            dials: Mutex::new(Vec::new()),
        }
    }
    fn dials(&self) -> Vec<FallbackDial> {
        self.dials.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

#[async_trait::async_trait]
impl Forwarder for MultiUpstreamForwarder {
    async fn forward(&self, req: &Request, upstream: &ResolvedUpstream) -> Response {
        self.dials.lock().unwrap_or_else(|p| p.into_inner()).push(FallbackDial {
            upstream: upstream.clone(),
            headers: req.headers.clone(),
            body: req.body.0.clone(),
        });
        match self.responses.get(upstream.host.as_str()) {
            Some(UpstreamBehavior::Unary(status, body)) => {
                Response::unary(*status, body.as_bytes().to_vec())
            }
            Some(UpstreamBehavior::Hang) => std::future::pending().await,
            Some(UpstreamBehavior::StreamThenError(status, body)) => {
                // One real chunk, then a mid-stream transport error — the worst LLM-relay case.
                let chunk = body.clone().into_bytes();
                let stream = futures::stream::unfold(0u8, move |n| {
                    let chunk = chunk.clone();
                    async move {
                        match n {
                            0 => Some((Ok::<Vec<u8>, std::io::Error>(chunk), 1)),
                            1 => Some((Err(std::io::Error::other("mid-stream boom")), 2)),
                            _ => None,
                        }
                    }
                });
                Response {
                    status: *status,
                    headers: Headers::default(),
                    body: crate::core::transport::forward::BodyStream::from_try_stream(stream),
                }
            }
            None => Response::unary(StatusCode(502), b"no mock upstream registered for host".to_vec()),
        }
    }
}

/// **One fallback call — re-dispatch across a fleet of host-keyed upstreams.** The scenario
/// gives `upstreams:` (host → canned response) and `expect.attempts:` (the ordered wire facts
/// each dial must show). The gateway runs the bounded re-dispatch loop: a retryable failure on
/// attempt N re-runs the WHOLE pipeline against the next planned target, so credentials /
/// translation / authz / timeout all re-key on it. Hermetic FAKE provider keys (different per
/// provider) are injected, so asserting `attempts[1]` carried a different key than `attempts[0]`
/// proves the re-dispatch went through credentials again — not a naked retry of the mutated
/// attempt-1 request. Asserts the final served `status`/`body` and every attempt's wire facts.
pub async fn fallback(config: &str, scenario: &str) {
    let s = parse_scenario(scenario);
    // Fake, hermetic upstream keys — DIFFERENT per provider on purpose: a fallback test asserts
    // the second attempt carried the FALLBACK provider's key, proving credentials re-ran clean.
    let env = fixed_env(&[
        ("ANTHROPIC_API_KEY", "sk-ant-test"),
        ("OPENAI_API_KEY", "sk-oai-test"),
    ]);
    let mut gw = build_gateway_with_env(config, env);
    // Observe so the engine's `core.dispatch-trace/v1` (and any post-effect plugin value) is
    // recorded — a fallback scenario asserts the DECISION trace alongside the wire dials.
    let steps: StepLog = Arc::new(Mutex::new(Vec::new()));
    let done = Arc::new(Notify::new());
    gw.observe(steps.clone(), done.clone());
    let fwd = MultiUpstreamForwarder::new(&s.upstreams);
    let r = gw.serve(s.request.build(), &fwd).await;
    let status = r.status;
    let body = String::from_utf8_lossy(&r.body.collect().await).into_owned();
    await_post_effect(&done).await;
    let dials = fwd.dials();
    let recorded = steps.lock().unwrap_or_else(|p| p.into_inner()).clone();

    let verdict = (|| -> Result<(), String> {
        // Final served status (`served:`) and body (`body:`).
        if let Some(want) = s.expect.served {
            if status != want {
                return Err(format!("served status {status} ≠ expected {want}"));
            }
        }
        s.expect.matches_body(&body)?;
        // The DECISION trace (`extension: kind: core.dispatch-trace/v1`) + any post-effect value.
        s.expect.matches_extension(&recorded)?;
        // Per-attempt wire facts — dial i ↔ attempts[i].
        if let Some(want) = &s.expect.attempts {
            if want.len() != dials.len() {
                let hosts: Vec<&str> = dials.iter().map(|d| d.upstream.host.as_str()).collect();
                return Err(format!("expected {} attempts, got {} [{hosts:?}]", want.len(), dials.len()));
            }
            for (i, (e, d)) in want.iter().zip(&dials).enumerate() {
                if d.upstream.host.as_str() != e.host {
                    return Err(format!("attempt {i}: dialed host {:?} ≠ {:?}", d.upstream.host.as_str(), e.host));
                }
                if let Some(path) = &e.path {
                    if d.upstream.path.as_str() != path {
                        return Err(format!("attempt {i}: dialed path {:?} ≠ {:?}", d.upstream.path.as_str(), path));
                    }
                }
                for (name, val) in &e.header {
                    match d.headers.get(name).map(|v| v.0.as_str()) {
                        Some(got) if got == val => {}
                        Some(got) => return Err(format!("attempt {i}: header {name}: {got:?} ≠ {val:?}")),
                        None => return Err(format!("attempt {i}: missing received header {name:?} (wanted {val:?})")),
                    }
                }
                if let Some(sub) = &e.body_contains {
                    let got = String::from_utf8_lossy(&d.body);
                    if !got.contains(sub.as_str()) {
                        return Err(format!("attempt {i}: received body did not contain {sub:?} (got {got:?})"));
                    }
                }
            }
        }
        Ok(())
    })()
    .map_err(|e| format!("fallback · {}: {e}", s.name));
    if let Err(e) = verdict {
        panic!("{e}");
    }
}

/// **A fan-out call — run N candidates CONCURRENTLY and reconcile.** Like `fallback`, but the
/// engine dials all candidates at once, so dial ORDER is non-deterministic: `attempts:` here is
/// matched by HOST (order-insensitive) — each expected attempt's host must have been dialed with
/// the expected received headers (proving each candidate ran the full governed pipeline with its
/// OWN credential). The DECISION is asserted via the deterministic `core.fanout-trace/v1` trace
/// (`extension:`); the served `body`/`response_json` is the winner the selector picked.
pub async fn fanout(config: &str, scenario: &str) {
    let s = parse_scenario(scenario);
    let env = fixed_env(&[
        ("ANTHROPIC_API_KEY", "sk-ant-test"),
        ("OPENAI_API_KEY", "sk-oai-test"),
    ]);
    let mut gw = build_gateway_with_env(config, env);
    let steps: StepLog = Arc::new(Mutex::new(Vec::new()));
    let done = Arc::new(Notify::new());
    gw.observe(steps.clone(), done.clone());
    let fwd = MultiUpstreamForwarder::new(&s.upstreams);
    let r = gw.serve(s.request.build(), &fwd).await;
    let status = r.status;
    let body = String::from_utf8_lossy(&r.body.collect().await).into_owned();
    await_post_effect(&done).await;
    let dials = fwd.dials();
    let recorded = steps.lock().unwrap_or_else(|p| p.into_inner()).clone();

    let verdict = (|| -> Result<(), String> {
        if let Some(want) = s.expect.served {
            if status != want {
                return Err(format!("served status {status} ≠ expected {want}"));
            }
        }
        s.expect.matches_body(&body)?;
        s.expect.matches_extension(&recorded)?; // the deterministic core.fanout-trace/v1 trace
        // Order-INSENSITIVE wire dials: each expected attempt's host must have been dialed with
        // the expected received headers (concurrent fan-out → dial order isn't guaranteed).
        if let Some(want) = &s.expect.attempts {
            if dials.len() != want.len() {
                let hosts: Vec<&str> = dials.iter().map(|d| d.upstream.host.as_str()).collect();
                return Err(format!("expected {} candidates dialed, got {} [{hosts:?}]", want.len(), dials.len()));
            }
            for e in want {
                let dial = dials.iter().find(|d| d.upstream.host.as_str() == e.host).ok_or_else(|| {
                    let hosts: Vec<&str> = dials.iter().map(|d| d.upstream.host.as_str()).collect();
                    format!("expected a candidate dialed to {:?}, got {hosts:?}", e.host)
                })?;
                if let Some(path) = &e.path {
                    if dial.upstream.path.as_str() != path {
                        return Err(format!("{}: dialed path {:?} ≠ {:?}", e.host, dial.upstream.path.as_str(), path));
                    }
                }
                for (name, val) in &e.header {
                    match dial.headers.get(name).map(|v| v.0.as_str()) {
                        Some(got) if got == val => {}
                        Some(got) => return Err(format!("{}: header {name}: {got:?} ≠ {val:?}", e.host)),
                        None => return Err(format!("{}: missing received header {name:?} (wanted {val:?})", e.host)),
                    }
                }
                if let Some(sub) = &e.body_contains {
                    let got = String::from_utf8_lossy(&dial.body);
                    if !got.contains(sub.as_str()) {
                        return Err(format!("{}: received body did not contain {sub:?} (got {got:?})", e.host));
                    }
                }
            }
        }
        Ok(())
    })()
    .map_err(|e| format!("fanout · {}: {e}", s.name));
    if let Err(e) = verdict {
        panic!("{e}");
    }
}

/// Wraps the REAL forwarder but FAILS every dial to `fail_host` with a `503` — to inject a
/// primary-target failure into a cassette fallback test (the second, real target is recorded /
/// replayed normally). The injection is deterministic and needs no network for the failed host.
struct FailHostForwarder {
    fail_host: String,
    real: HttpForwarder,
}

#[async_trait::async_trait]
impl Forwarder for FailHostForwarder {
    async fn forward(&self, req: &Request, upstream: &ResolvedUpstream) -> Response {
        if upstream.host.as_str() == self.fail_host {
            return Response::unary(StatusCode(503), b"injected primary failure".to_vec());
        }
        self.real.forward(req, upstream).await
    }
}

/// **A cassette fallback call — inject the primary's failure, record/replay the REAL second
/// target.** The primary dial (`fail_first_host`) is forced to `503`, so `serve` re-dispatches
/// through the whole pipeline to the fallback target — which the recorder records on first run
/// and replays forever (hermetic on CI). Proves fallback works end-to-end over a GENUINE recorded
/// answer, not just a mock. No `upstreams:` — the cassette is the second upstream.
pub async fn cassette_fallback(config: &str, scenario: &str) {
    let s = parse_scenario(scenario);
    let fail_host = s
        .fail_first_host
        .clone()
        .unwrap_or_else(|| panic!("cassette_fallback · {}: needs `fail_first_host`", s.name));
    let mut gw = build_gateway_with_env(config, dev_env());
    let steps: StepLog = Arc::new(Mutex::new(Vec::new()));
    let done = Arc::new(Notify::new());
    gw.observe(steps.clone(), done.clone());
    let fwd = FailHostForwarder { fail_host, real: HttpForwarder::new() };
    let r = gw.serve(s.request.build(), &fwd).await;
    let status = r.status;
    let headers = r.headers.clone();
    let body = String::from_utf8_lossy(&r.body.collect().await).into_owned();
    await_post_effect(&done).await;
    let recorded = steps.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let verdict = s
        .expect
        .matches_body(&body)
        .and_then(|()| s.expect.matches_headers(&headers))
        .and_then(|()| s.expect.matches_extension(&recorded))
        .map_err(|e| format!("cassette_fallback · {}: {e} (served {status})", s.name));
    if let Err(e) = verdict {
        panic!("{e}");
    }
}

/// A test upstream that **never responds** — for timeout / cancel tests. Paired with a
/// paused clock it makes deadline behavior deterministic and instant: the gateway's
/// `Deadline` fires (tokio auto-advances the paused clock to it) with no real waiting.
struct HangingForwarder;

#[async_trait::async_trait]
impl Forwarder for HangingForwarder {
    async fn forward(&self, _req: &Request, _upstream: &ResolvedUpstream) -> Response {
        std::future::pending().await
    }
}

/// **Prove budget RESERVES an estimate in-flight (R8 true reservation), not just gates settled
/// spend.** Call A authenticates, reserves its per-call estimate, and parks at a *gated* dial
/// (estimate HELD, not yet settled). While A is parked, call B's reservation would breach the cap —
/// so B is rejected **402** even though no spend has settled yet. The old `current`-then-decide
/// would have let B through (settled spend is still 0). `config` must set `[plugins.budget]` with a
/// `micro_usd` cap and an `estimate_micro_usd` such that two in-flight estimates exceed the cap.
pub async fn assert_budget_reserves_in_flight(config: &str) {
    use crate::domain::names::RoutePath;
    use crate::domain::request::{Body, Headers, Method, Request};
    use std::sync::Arc;

    let gw = Arc::new(build_gateway_with_env(config, crate::credentials::EnvSource::Process));
    let make_req = || Request {
        method: Method::Post,
        path: RoutePath::new("/v1/proxy/anthropic/v1/messages"),
        query: None,
        headers: Headers::from_iter([("tensorzero-api-key", "sk-alice")]),
        body: Body::text(r#"{"model":"claude-opus-4-8","messages":[]}"#),
    };

    // A: authenticates, reserves its estimate, and parks at the gated dial (estimate held).
    let reached = Arc::new(tokio::sync::Notify::new());
    let gate = Arc::new(GateForwarder { reached: reached.clone() });
    let a = {
        let gw = gw.clone();
        let gate = gate.clone();
        let req_a = make_req();
        tokio::spawn(async move { gw.serve(req_a, &*gate).await })
    };
    reached.notified().await; // A reserved and is in flight (un-settled)

    // B: a second in-flight estimate would breach the cap → 402, before anything settled.
    let b = gw.serve(make_req(), &RecordingForwarder::returning(StatusCode(200), "ok")).await;
    assert_eq!(
        b.status,
        StatusCode(402),
        "budget: B must be 402 while A's estimate is HELD in-flight (settled spend is still 0), got {}",
        b.status,
    );
    a.abort();
    let _ = a.await;
}

/// A forwarder that SIGNALS when its dial is reached (so a concurrent test knows the request has
/// passed admission and is *holding its slot* at the dial), then hangs until the task is aborted.
struct GateForwarder {
    reached: std::sync::Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl Forwarder for GateForwarder {
    async fn forward(&self, _req: &Request, _upstream: &ResolvedUpstream) -> Response {
        self.reached.notify_one();
        std::future::pending().await
    }
}

/// **Prove a global concurrency cap (admission seam) rejects at capacity, then frees the slot.**
/// The concurrent-request primitive the rest of the suite lacks (every other driver is sequential):
/// request A passes admission (taking the only slot) and parks at a *gated* dial; while A holds it,
/// request B is rejected **503** before any dial; aborting A releases the slot (RAII), and a
/// follow-up C is admitted again. `config` must set `[plugins.concurrency] max = 1`.
pub async fn assert_concurrency_capped(config: &str) {
    use crate::domain::names::RoutePath;
    use crate::domain::request::{Body, Headers, Method, Request};
    use std::sync::Arc;

    let gw = Arc::new(build_gateway_with_env(config, crate::credentials::EnvSource::Process));
    let make_req = || Request {
        method: Method::Post,
        path: RoutePath::new("/v1/proxy/anthropic/v1/messages"),
        query: None,
        headers: Headers::default(),
        body: Body::text(r#"{"model":"claude-opus-4-8","messages":[]}"#),
    };

    // Request A: takes the only slot and parks at the gated dial.
    let reached = Arc::new(tokio::sync::Notify::new());
    let gate = Arc::new(GateForwarder { reached: reached.clone() });
    let a = {
        let gw = gw.clone();
        let gate = gate.clone();
        let req_a = make_req();
        tokio::spawn(async move { gw.serve(req_a, &*gate).await })
    };
    reached.notified().await; // A has passed admission and is holding the slot

    // Request B: at capacity → rejected 503, before any dial.
    let b = gw.serve(make_req(), &RecordingForwarder::returning(StatusCode(200), "ok")).await;
    assert_eq!(
        b.status,
        StatusCode(503),
        "concurrency: B should be rejected 503 while A holds the only slot, got {}",
        b.status,
    );

    // Release A → its slot frees (RAII drop); a follow-up C is admitted again.
    a.abort();
    let _ = a.await;
    let c = gw.serve(make_req(), &RecordingForwarder::returning(StatusCode(200), "ok")).await;
    assert_eq!(
        c.status,
        StatusCode(200),
        "concurrency: C should be admitted after A released its slot, got {}",
        c.status,
    );
}

/// **The admission slot is held until the response BODY drains — not just to headers (R3).** With
/// `max = 1`, request A's `serve` returns (headers ready) but its streamed body is left UNDRAINED;
/// while it's open, B must be rejected **503** — proving the slot rides the body, not the headers.
/// Draining A's body frees the slot and a follow-up C is admitted. (No gating needed: holding the
/// undrained `Response` is exactly the long-stream case.)
pub async fn assert_concurrency_held_until_body_eof(config: &str) {
    use crate::domain::names::RoutePath;
    use crate::domain::request::{Body, Headers, Method, Request};
    use std::sync::Arc;

    let gw = Arc::new(build_gateway_with_env(config, crate::credentials::EnvSource::Process));
    let make_req = || Request {
        method: Method::Post,
        path: RoutePath::new("/v1/proxy/anthropic/v1/messages"),
        query: None,
        headers: Headers::default(),
        body: Body::text(r#"{"model":"claude-opus-4-8","messages":[]}"#),
    };

    // A: serve returns with headers + a body, which we deliberately DO NOT drain yet.
    let resp_a = gw.serve(make_req(), &RecordingForwarder::returning(StatusCode(200), "streamed body")).await;
    assert_eq!(resp_a.status, StatusCode(200), "concurrency: A should be served 200");

    // B: A's body is still open → the slot is still held → B is rejected at the door.
    let b = gw.serve(make_req(), &RecordingForwarder::returning(StatusCode(200), "ok")).await;
    assert_eq!(
        b.status,
        StatusCode(503),
        "concurrency: B must be 503 while A's response BODY is undrained (slot held to EOF, not headers), got {}",
        b.status,
    );

    // Drain A's body to EOF → the held slot drops → C is admitted.
    let _ = resp_a.body.collect().await;
    let c = gw.serve(make_req(), &RecordingForwarder::returning(StatusCode(200), "ok")).await;
    assert_eq!(
        c.status,
        StatusCode(200),
        "concurrency: C should be admitted once A's body drained and freed the slot, got {}",
        c.status,
    );
}

/// A test upstream that yields one chunk then **errors mid-stream** — to prove a broken
/// stream releases the observer (`done` is fired) and suppresses post-effect.
struct ErroringForwarder;

#[async_trait::async_trait]
impl Forwarder for ErroringForwarder {
    async fn forward(&self, _req: &Request, _upstream: &ResolvedUpstream) -> Response {
        let body = futures::stream::unfold(0u8, |n| async move {
            match n {
                0 => Some((Ok::<Vec<u8>, std::io::Error>(b"partial".to_vec()), 1)),
                1 => Some((Err(std::io::Error::other("mid-stream boom")), 2)),
                _ => None,
            }
        });
        Response {
            status: StatusCode(200),
            headers: Headers::default(),
            body: crate::core::transport::forward::BodyStream::from_try_stream(body),
        }
    }
}

/// **Prove a mid-stream error releases the observer and suppresses post-effect.** The body
/// breaks after one chunk; `await_post_effect` (which now FAILS LOUD on timeout) must still
/// return — proving the broken-stream path fired `done` rather than dropping it (the bug) —
/// and a post-effect plugin (e.g. `usage`) must NOT have run (a truncated stream isn't a
/// completed call), so no `Extension` was recorded.
pub async fn assert_stream_error_releases_observer(config: &str, scenario: &str) {
    let s = parse_scenario(scenario);
    let mut gw = build_gateway_with_env(config, crate::credentials::EnvSource::Process);
    let steps: StepLog = Arc::new(Mutex::new(Vec::new()));
    let done = Arc::new(Notify::new());
    gw.observe(steps.clone(), done.clone());
    let r = gw.serve(s.request.build(), &ErroringForwarder).await;
    let _ = r.body.collect().await; // drains; the mid-stream Err breaks the body
    await_post_effect(&done).await; // panics if `done` was dropped on the error path
    let recorded = steps.lock().unwrap_or_else(|p| p.into_inner()).clone();
    assert!(
        !has_extension(&recorded),
        "stream-error · {}: post-effect ran on a truncated stream — it must be suppressed",
        s.name
    );
}

/// A test upstream that answers headers + a first chunk **immediately**, then hangs the
/// body forever — to prove the deadline covers the *streaming body*, not just time-to-
/// headers. Paired with a paused clock, the whole-call deadline fires mid-stream.
struct SlowBodyForwarder;

#[async_trait::async_trait]
impl Forwarder for SlowBodyForwarder {
    async fn forward(&self, _req: &Request, _upstream: &ResolvedUpstream) -> Response {
        let body = futures::stream::unfold(false, |sent| async move {
            if sent {
                std::future::pending::<()>().await; // body stalls forever after the first chunk
                unreachable!()
            } else {
                Some((Ok::<Vec<u8>, std::io::Error>(b"first-chunk".to_vec()), true))
            }
        });
        Response {
            status: StatusCode(200),
            headers: Headers::default(),
            body: crate::core::transport::forward::BodyStream::from_try_stream(body),
        }
    }
}

/// **Prove the deadline covers the streaming BODY, not just headers.** Run under a PAUSED
/// clock against an upstream that returns headers + a first chunk instantly, then hangs the
/// body. With only a headers-timeout, draining would hang forever; with the whole-call
/// deadline, the body is cut off mid-stream (the paused clock auto-advances to it) and
/// draining COMPLETES with the truncated content. The test finishing at all is the proof.
pub async fn assert_streaming_body_cut_off_at_deadline(config: &str, scenario: &str) {
    let s = parse_scenario(scenario);
    let gw = build_gateway_with_env(config, crate::credentials::EnvSource::Process);
    let r = gw.serve(s.request.build(), &SlowBodyForwarder).await;
    let status = r.status;
    // Completes ONLY if the deadline cuts the hanging body — else this awaits forever.
    let body = String::from_utf8_lossy(&r.body.collect().await).into_owned();
    assert_eq!(status, StatusCode(200), "headers arrived before the deadline, so the status is 200");
    assert!(
        body.contains("first-chunk"),
        "timeout · {}: expected the partial (pre-deadline) body, got {body:?}",
        s.name
    );
}

/// **Prove a hanging upstream is cut off at its deadline → 504.** Run the test under a
/// PAUSED clock — `#[tokio::test(start_paused = true)]` — so it's deterministic *and*
/// instant (no real sleep): the upstream never answers, the `timeout` plugin's `Deadline`
/// fires (tokio auto-advances the paused clock to the deadline because nothing else can
/// progress), and the gateway returns `504`. The scenario carries no `upstream:` — the
/// forwarder hangs by construction.
pub async fn assert_serve_times_out(config: &str, scenario: &str) {
    let s = parse_scenario(scenario);
    let gw = build_gateway_with_env(config, crate::credentials::EnvSource::Process);
    let resp = gw.serve(s.request.build(), &HangingForwarder).await;
    assert_eq!(
        resp.status,
        StatusCode(504),
        "timeout · {}: expected the deadline to fire (504), got {}",
        s.name,
        resp.status,
    );
}

/// **Boot the REAL gateway HTTP server** (the one `main` runs) from a config, on a random
/// local port, with the real `HttpForwarder` and secrets from `~/Development/.env`. Returns
/// the base URL; the server runs in a background task for the rest of the test. A client
/// then sends ordinary HTTP to it — exactly the production path — so a test can drive the
/// gateway the way a *customer* would (e.g. a loop of calls replaying committed cassettes).
/// Names no plugin: it just boots the engine and hands back an address.
pub async fn serve_http(config: &str) -> String {
    let cfg: ConfigSnapshot = toml::from_str(config).unwrap_or_else(|e| panic!("parse config: {e}"));
    let gw = Gateway::from_config_with_env(&cfg, dev_env()).unwrap_or_else(|e| panic!("build config: {e}"));
    let live: crate::server::LiveGateway = Arc::new(arc_swap::ArcSwap::from_pointee(gw));
    let app = crate::server::app(live, Arc::new(HttpForwarder::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// A booted server whose gateway generation can be **hot-reloaded** mid-test — for proving
/// that management routes / authz reflect a config swap (not just the data plane). Generic:
/// reload is a core feature, names no plugin.
pub struct ReloadableServer {
    pub base: String,
    live: crate::server::LiveGateway,
}

impl ReloadableServer {
    /// Swap the live gateway to a new config — exactly what the config-event loop does.
    pub fn reload(&self, config: &str) {
        let cfg: ConfigSnapshot = toml::from_str(config).unwrap_or_else(|e| panic!("parse config: {e}"));
        let next = self.live.load().reload(&cfg).unwrap_or_else(|e| panic!("reload: {e}"));
        self.live.store(std::sync::Arc::new(next));
    }
}

/// Like [`serve_http`], but returns a [`ReloadableServer`] so a test can hot-reload the
/// running gateway and assert management surfaces follow.
pub async fn serve_http_reloadable(config: &str) -> ReloadableServer {
    let cfg: ConfigSnapshot = toml::from_str(config).unwrap_or_else(|e| panic!("parse config: {e}"));
    let gw = Gateway::from_config_with_env(&cfg, dev_env()).unwrap_or_else(|e| panic!("build config: {e}"));
    let live: crate::server::LiveGateway = Arc::new(arc_swap::ArcSwap::from_pointee(gw));
    let app = crate::server::app(live.clone(), Arc::new(HttpForwarder::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    ReloadableServer { base: format!("http://{addr}"), live }
}

/// Send ONE request through the gateway and collect `(status, headers, body)` —
/// either in-process (`gw.serve`) or over a real axum socket. The forwarder is
/// whatever the caller chose (mock or real HTTP).
async fn drive_once(
    drive: Drive,
    gw: Gateway,
    forwarder: Arc<dyn Forwarder>,
    req: Request,
) -> (StatusCode, Headers, String) {
    match drive {
        Drive::InProcess => {
            let resp = gw.serve(req, &*forwarder).await;
            let status = resp.status;
            let headers = resp.headers;
            let body = String::from_utf8_lossy(&resp.body.collect().await).into_owned();
            (status, headers, body)
        }
        Drive::OverHttp => {
            let live: crate::server::LiveGateway = Arc::new(arc_swap::ArcSwap::from_pointee(gw));
            let app = crate::server::app(live, forwarder);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

            let client = reqwest::Client::new();
            // Carry the query verbatim — the inbound server must capture it and the
            // relay must forward it (dropping `?…` is silent data loss).
            let url = match &req.query {
                Some(q) => format!("http://{addr}{}?{}", req.path.as_str(), q),
                None => format!("http://{addr}{}", req.path.as_str()),
            };
            let mut rb = client.request(reqwest_method(req.method), url);
            for (k, v) in req.headers.iter() {
                rb = rb.header(k, v);
            }
            let resp = rb.body(req.body.0.clone()).send().await.unwrap();
            let status = StatusCode(resp.status().as_u16());
            let headers: Headers = resp
                .headers()
                .iter()
                .filter_map(|(k, v)| v.to_str().ok().map(|v| (k.as_str(), v)))
                .collect();
            let body = resp.text().await.unwrap();
            (status, headers, body)
        }
    }
}

// ── The local mock-provider server (the "httprecorder equivalent") ───────────
// A real localhost HTTP server that returns the scenario's canned upstream and
// RECORDS what it received — so the LocalHttp cell can drive the real transport
// and assert the gateway forwarded faithfully, all without touching the network.

/// One request the local mock-provider server received.
#[derive(Clone)]
struct ReceivedRequest {
    method: String,
    path: String,
    query: Option<String>,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

#[derive(Clone)]
struct MockUpstreamState {
    received: Arc<Mutex<Vec<ReceivedRequest>>>,
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

/// A booted local mock provider: where to reach it, and what it has received.
struct LocalUpstream {
    /// `http://127.0.0.1:<port>` — the providers are re-hosted to this.
    host: Hostname,
    received: Arc<Mutex<Vec<ReceivedRequest>>>,
}

impl LocalUpstream {
    fn received(&self) -> Vec<ReceivedRequest> {
        self.received.lock().unwrap().clone()
    }
}

async fn mock_upstream_handler(State(st): State<MockUpstreamState>, req: AxumRequest) -> AxumResponse {
    let method = req.method().to_string();
    let path = req.uri().path().to_string();
    let query = req.uri().query().map(|q| q.to_string());
    // Capture the headers the upstream RECEIVED — so a test can assert the gateway
    // injected the right upstream credential (and stripped the caller's).
    let headers: Vec<(String, String)> = req
        .headers()
        .iter()
        .filter_map(|(k, v)| v.to_str().ok().map(|v| (k.as_str().to_string(), v.to_string())))
        .collect();
    let body = axum::body::to_bytes(req.into_body(), usize::MAX).await.unwrap_or_default().to_vec();
    st.received.lock().unwrap().push(ReceivedRequest { method, path, query, headers, body });

    let mut resp = AxumResponse::new(axum::body::Body::from(st.body.clone()));
    *resp.status_mut() =
        axum::http::StatusCode::from_u16(st.status).unwrap_or(axum::http::StatusCode::OK);
    for (name, value) in &st.headers {
        if let (Ok(n), Ok(v)) = (
            axum::http::HeaderName::try_from(name),
            axum::http::HeaderValue::try_from(value),
        ) {
            resp.headers_mut().append(n, v);
        }
    }
    resp
}

/// Boot the local mock provider returning the scenario's `upstream:` (else a canned
/// 200). It serves every path; the gateway re-hosts its providers to it.
async fn boot_local_upstream(s: &Scenario) -> LocalUpstream {
    let (status, headers, body) = match &s.upstream {
        Some(u) => (
            u.status.get(),
            u.headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            u.body.as_bytes().to_vec(),
        ),
        None => (200u16, Vec::new(), b"canned-upstream-response".to_vec()),
    };
    let received = Arc::new(Mutex::new(Vec::new()));
    let state = MockUpstreamState { received: received.clone(), status, headers, body };
    let app = Router::new().fallback(any(mock_upstream_handler)).with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    LocalUpstream { host: Hostname::new(format!("http://{addr}")), received }
}

/// Build the gateway, then re-host EVERY provider to `host` (the local mock), so
/// the real `HttpForwarder` dials it. Uses only the public `ProviderMounts` API —
/// re-hosting is just the `base_url` override the gateway already supports.
/// Re-host every provider to `host` AND build with an explicit env source — so a
/// credential scenario can supply the gateway's upstream secrets via a `Fixed` map
/// (no process-env mutation, non-flaky).
fn build_gateway_rehosted_with_env(
    config: &str,
    host: &Hostname,
    env: crate::credentials::EnvSource,
) -> Gateway {
    let mut cfg: ConfigSnapshot = toml::from_str(config).unwrap_or_else(|e| panic!("parse config: {e}"));
    cfg.providers = cfg
        .providers
        .iter()
        .map(|(k, m)| {
            (k.clone(), ProviderMount { base_url: Some(host.clone()), plugins: m.plugins.clone() })
        })
        .collect();
    Gateway::from_config_with_env(&cfg, env).unwrap_or_else(|e| panic!("build config: {e}"))
}

/// Assert a `LocalHttp` execution — the strongest fidelity check, because a real
/// `HttpForwarder` really dialed a real server. The upstream must have RECEIVED the
/// client's request faithfully (method, path, body byte-for-byte; a reject dials
/// nothing), and the relayed RESPONSE (body + headers) must match. The host is not
/// asserted — it's the local mock; *which* host is routing, i.e. `decide`'s job.
fn matches_local(
    e: &Expect,
    received: &[ReceivedRequest],
    sent: &Request,
    status: StatusCode,
    body: &str,
    headers: &Headers,
) -> Result<(), String> {
    if let Some(want) = e.reject {
        if status != want {
            return Err(format!("status {status} ≠ {want}"));
        }
        if !received.is_empty() {
            return Err("rejected, but the upstream was still dialed".to_string());
        }
    } else if let Some(up) = &e.forward {
        let got = received
            .first()
            .ok_or_else(|| format!("expected the upstream to receive {}, but it got nothing", up.path))?;
        if got.path != up.path.as_str() {
            return Err(format!("upstream received path {}, expected {}", got.path, up.path));
        }
        // Explicit, scenario-pinned assertions (visible in the YAML's `forward:`).
        if let Some(method) = up.method {
            let want = reqwest_method(method);
            if got.method != want.as_str() {
                return Err(format!("upstream received method {}, expected {want}", got.method));
            }
        }
        if let Some(query) = &up.query {
            if got.query.as_deref() != Some(query.as_str()) {
                return Err(format!("upstream received query {:?}, expected {query:?}", got.query));
            }
        }
        // The client's BODY must reach the upstream byte-for-byte (verbatim relay).
        if got.body != sent.body.0 {
            return Err("upstream received a different body than the client sent".to_string());
        }
        // Credential injection: headers the upstream must have RECEIVED (the gateway's
        // key), header-name match case-insensitive. A `want` of the form `…suffix` is a
        // **hint match** (the value's last chars, like `Secret::hint()`) — so a secret's
        // plaintext never has to appear in a scenario; `…eway` matches `sk-gateway`.
        for (name, want) in &up.received_headers {
            let got_val = got
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str());
            // `…` marks the elided secret middle: `pre…suf` matches a received value that
            // starts with `pre` and ends with `suf` (so `…eway` ≈ `sk-gateway`, and
            // `Bearer …-oai` keeps the schema visible while hiding the key).
            let matches = |v: &str| match want.split_once('…') {
                Some((pre, suf)) => {
                    v.len() >= pre.len() + suf.len() && v.starts_with(pre) && v.ends_with(suf)
                }
                None => v == want,
            };
            match got_val {
                Some(v) if matches(v) => {}
                Some(v) => return Err(format!("upstream received {name}: {v:?}, expected {want:?}")),
                None => return Err(format!("upstream did not receive header {name:?} (wanted {want:?})")),
            }
        }
        // …and headers that must be ABSENT (the caller's inbound credential, stripped).
        for name in &up.absent_headers {
            if got.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(name)) {
                return Err(format!("upstream received header {name:?} that should have been stripped"));
            }
        }
        if let Some(want) = &up.received_body {
            let got_body = String::from_utf8_lossy(&got.body);
            if !got_body.contains(want.as_str()) {
                return Err(format!(
                    "upstream received body did not contain {want:?} (got {got_body:?})"
                ));
            }
        }
    }
    e.matches_body(body).and_then(|()| e.matches_headers(headers))
}

/// Assert a `Live` execution — a real call to the real provider. We don't control the
/// upstream, so we assert only the RESPONSE: a success (`200`) unless a `reject` is
/// expected, plus any `body`/`headers` substrings the scenario pins. A live success
/// IS the proof the injected upstream credential was accepted.
fn matches_live(e: &Expect, status: StatusCode, body: &str, headers: &Headers) -> Result<(), String> {
    match e.reject {
        Some(want) if status != want => return Err(format!("status {status} ≠ {want}; body: {body}")),
        None if status != StatusCode(200) => {
            return Err(format!("live call returned {status}, expected 200; body: {body}"))
        }
        _ => {}
    }
    e.matches_body(body).and_then(|()| e.matches_headers(headers))
}

// ── Harness self-tests: the matchers have teeth ──────────────────────────────────
// Proven ONCE here, centrally, instead of a `*_fails` test in every chapter: feed a
// deliberately-WRONG expectation and assert the matcher catches the *right*
// discrepancy. If any of these stops failing, a chapter's positive assertions could be
// silently vacuous. Behavioral negatives (a real 401/403/404) live in the chapters as
// ordinary `reject:`/`served:` scenarios — these only prove the *assertions* bite.
#[cfg(test)]
mod matcher_teeth {
    use super::*;
    use crate::credentials::EnvSource;

    /// The decision must FAIL to match, with a message containing `needle`.
    async fn decide_caught(config: &str, scenario: &str, needle: &str) {
        match try_decide(config, scenario, EnvSource::Process).await {
            Ok(()) => panic!("expected the assertion to be CAUGHT ({needle:?}), but it passed"),
            Err(e) => assert!(e.contains(needle), "caught a mismatch, but {e:?} lacked {needle:?}"),
        }
    }
    /// The executed scenario must FAIL to match, with a message containing `needle`.
    async fn execute_caught(drive: Drive, upstream: Upstream, config: &str, scenario: &str, needle: &str) {
        match try_execute(drive, upstream, config, scenario, EnvSource::Process).await {
            Ok(()) => panic!("expected the assertion to be CAUGHT ({needle:?}), but it passed"),
            Err(e) => assert!(e.contains(needle), "caught a mismatch, but {e:?} lacked {needle:?}"),
        }
    }
    /// A sequential scenario must FAIL to match when a step's expectation is wrong — the teeth for
    /// `execute_sequence` (it reuses `matches_*`, but this proves the per-step verdict actually bites).
    async fn sequence_caught(config: &str, scenario: &str, needle: &str) {
        match try_execute_sequence(config, scenario).await {
            Ok(()) => panic!("expected the assertion to be CAUGHT ({needle:?}), but it passed"),
            Err(e) => assert!(e.contains(needle), "caught a mismatch, but {e:?} lacked {needle:?}"),
        }
    }

    #[tokio::test]
    async fn sequence_matcher_catches_a_wrong_step() {
        // No rate limit configured, so the call forwards (200) — but the step expects a 429.
        // If the sequence matcher were vacuous, this would pass; it must be caught.
        sequence_caught(
            "[providers.openai]\n",
            r#"
steps:
  - request: { method: POST, path: /v1/proxy/openai/v1/chat/completions, body: '{"model":"gpt-5","messages":[]}' }
    upstream: { status: 200, body: ok }
    expect: { reject: 429 }
"#,
            "429",
        )
        .await;
    }

    #[tokio::test]
    async fn resolve_matcher_catches_wrong_model() {
        decide_caught(
            "[providers.anthropic]\n",
            r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages, body: '{"model":"claude-haiku-4-5","messages":[]}' }
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  actions:
    - resolve: { provider: anthropic, model: gpt-4 }
    - forward: { host: api.anthropic.com, path: /v1/messages }
"#,
            "gpt-4",
        )
        .await;
    }

    #[tokio::test]
    async fn forward_matcher_catches_wrong_host() {
        decide_caught(
            "[providers.anthropic]\n",
            r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages }
expect: { forward: { host: wrong.example.com, path: /v1/messages } }
"#,
            "wrong.example.com",
        )
        .await;
    }

    #[tokio::test]
    async fn reject_matcher_catches_wrong_code() {
        // A valid call forwards; claiming a 404 is caught.
        decide_caught(
            "[providers.anthropic]\n",
            r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages }
expect: { reject: 404 }
"#,
            "expected Reject(404)",
        )
        .await;
    }

    #[tokio::test]
    async fn enrich_matcher_catches_wrong_id() {
        decide_caught(
            r#"
[providers.anthropic]

[users.alice]
tenant      = "acme"
credentials = { api-key = ["sk-alice"] }

[plugins.apikey]
"#,
            r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages, headers: { tensorzero-api-key: sk-alice }, body: '{"model":"claude-haiku-4-5","messages":[]}' }
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  actions:
    - resolve: { provider: anthropic }
    - enrich:  { id: bob }
    - forward: { host: api.anthropic.com, path: /v1/messages }
"#,
            "enrich identity id",
        )
        .await;
    }

    #[tokio::test]
    async fn delegation_matcher_catches_wrong_principal() {
        let token = mint_hs256("idp-secret", r#"{"sub":"alice","act":{"sub":"claude"}}"#);
        let scenario = r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages, headers: { tensorzero-delegation: "__TOKEN__" }, body: '{"model":"claude-haiku-4-5","messages":[]}' }
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  actions:
    - resolve:    { provider: anthropic }
    - enrich:     { id: alice }
    - delegation: { principal: bob, actors: [claude] }
    - forward:    { host: api.anthropic.com, path: /v1/messages }
"#
        .replace("__TOKEN__", &token);
        decide_caught(
            r#"
[providers.anthropic]

[plugins.delegation]

[plugins.delegation.backend]
kind   = "shared-secret"
secret = "idp-secret"
"#,
            &scenario,
            "delegation principal",
        )
        .await;
    }

    #[tokio::test]
    async fn extension_matcher_catches_wrong_value() {
        // The generic `extension` matcher (kind + JSON subset) must bite: the answer
        // carries 31 input tokens, so claiming 99 is caught — proving the harness reads
        // the plugin's real `ContextValue`, no plugin-specific code.
        execute_caught(
            Drive::InProcess,
            Upstream::Mock,
            "[providers.anthropic]\n[plugins.usage]\n",
            r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages, body: '{"model":"claude-opus-4-8","messages":[]}' }
upstream: { status: 200, body: '{"usage":{"input_tokens":31,"output_tokens":8}}' }
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  extension: { kind: "usage.value/v1", value: { tokens_in: 99 } }
"#,
            "99",
        )
        .await;
    }

    #[tokio::test]
    async fn no_extension_matcher_catches_an_unexpected_one() {
        // The "didn't happen" arm must bite: usage WAS extracted, so claiming there's no
        // `usage.value/v1` extension is caught.
        execute_caught(
            Drive::InProcess,
            Upstream::Mock,
            "[providers.anthropic]\n[plugins.usage]\n",
            r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages, body: '{"model":"claude-opus-4-8","messages":[]}' }
upstream: { status: 200, body: '{"usage":{"input_tokens":31,"output_tokens":8}}' }
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  no_extension: "usage.value/v1"
"#,
            "expected NO Extension",
        )
        .await;
    }

    #[tokio::test]
    async fn body_matcher_catches_wrong_body() {
        execute_caught(
            Drive::InProcess,
            Upstream::Mock,
            "[providers.anthropic]\n",
            r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages }
upstream: { status: 200, body: 'Tokyo' }
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  body: Sapporo
"#,
            "did not contain",
        )
        .await;
    }

    #[tokio::test]
    async fn received_headers_matcher_catches_wrong_value() {
        // Real transport: the localhost upstream records what it actually received.
        execute_caught(
            Drive::InProcess,
            Upstream::LocalHttp,
            "[providers.anthropic]\n",
            r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages, headers: { x-api-key: sk-real }, body: 'x' }
upstream: { body: "ok" }
expect:
  forward:
    host: api.anthropic.com
    path: /v1/messages
    received_headers: { x-api-key: sk-WRONG }
"#,
            "x-api-key",
        )
        .await;
    }

    #[tokio::test]
    async fn received_headers_hint_matcher_catches_wrong_hint() {
        // The `pre…suf` HINT arm must bite too (the exact arm is covered above): the
        // upstream received `sk-real`, so claiming the hint `…WRONG` is caught.
        execute_caught(
            Drive::InProcess,
            Upstream::LocalHttp,
            "[providers.anthropic]\n",
            r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages, headers: { x-api-key: sk-real }, body: 'x' }
upstream: { body: "ok" }
expect:
  forward:
    host: api.anthropic.com
    path: /v1/messages
    received_headers: { x-api-key: "…WRONG" }
"#,
            "x-api-key",
        )
        .await;
    }

    #[tokio::test]
    async fn served_matcher_catches_wrong_status() {
        // A cassette hit is served from within the gateway (no dial, 200); claiming a
        // `served: 204` is caught — proves the in-gateway status arm has teeth.
        execute_caught(
            Drive::InProcess,
            Upstream::Mock,
            r#"
[providers.anthropic]

[plugins.recorder.backend]
kind = "filesystem"
dir = "tests/fixtures/cassettes"
"#,
            r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { tensorzero-vcr: capital-of-japan }
  body: '{"model":"claude-haiku-4-5-20251001","max_tokens":16,"messages":[{"role":"user","content":"What is the capital of Japan? Answer in one word."}]}'
expect: { served: 204 }
"#,
            "served status",
        )
        .await;
    }
}
