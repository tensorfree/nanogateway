//! ActionContext — the per-call carrier.
//!
//! Per the RFC-pushback discussion: ActionContext is *not* a narrow seam
//! between LLM and MCP handlers. It's *the* per-call Information Source
//! bundle for every traffic shape — LLM calls, MCP tool calls, A2A messages,
//! vendor agent submissions all carry the same shape, with different fields
//! populated by different Middlewares.
//!
//! Middlewares read this read-only. The Executor applies `ContextUpdate`
//! Actions between Middleware invocations.

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::sync::Arc;

use crate::domain::auth::{DelegationChain, Identity, Tenant, Workspace};
use crate::domain::cost::Tags;
use crate::domain::names::{AnnotationKey, CallId, Hostname, RoutePath, StatusCode};
use crate::domain::request::{Headers, Request};
use crate::domain::targets::{DeploymentId, ModelId, ProviderId, Target, TranslationVerdict, Upstream};
use crate::domain::unified::{UnifiedCall, UnifiedResponse};
use crate::domain::work::{Session, Task};
use crate::core::runtime::policy::AuthorizationDecision;

/// Identifies which Source kinds a Middleware reads — declared as Capability
/// requires. The Composer verifies a Source is populated (by an earlier
/// Middleware's ContextUpdate Action) before invoking the reader.
///
/// These are the **gateway's core domain primitives** — the strong, typed
/// foundation every call shares (Identity, Usage, Target, …). They are
/// deliberately first-class, NOT loose map entries: making `Usage` or an IP an
/// arbitrary field would be absurd. *Plugin-specific* state that isn't a core
/// primitive goes in the open [`Extensions`] map instead (FINDING F20) — strong
/// foundation, with room to extend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SourceKind {
    Identity,
    Tenant,
    Workspace,
    Target,
    DispatchTarget,
    UnifiedCall,
    UnifiedResponse,
    Task,
    Session,
    TranslationVerdict,
    AuthorizationDecision,
    Tags,
    Annotations,
}

/// A plugin-produced value carried in the typed [`Extensions`] map (FINDING
/// F20). The core never enumerates these: any plugin defines its own type, puts
/// it via `ContextUpdate::Extension`, and another fetches it by type. Requires a
/// JSON projection (for the audit envelope) and a stable kind name.
pub trait ContextValue: Any + Send + Sync + std::fmt::Debug {
    fn kind(&self) -> &'static str;
    fn to_json(&self) -> serde_json::Value;
    fn as_any(&self) -> &dyn Any;
}

/// Typed, plugin-extensible context state, keyed by `TypeId`. Producers `set`
/// their value; consumers `get::<T>()`. The core enumerates nothing — this is
/// how a new plugin carries cross-middleware state without editing any core
/// type (the F20 fix). Core domain values stay first-class fields below.
#[derive(Debug, Clone, Default)]
pub struct Extensions {
    map: HashMap<TypeId, Arc<dyn ContextValue>>,
}

impl Extensions {
    pub fn set(&mut self, value: Arc<dyn ContextValue>) {
        self.map.insert(value.as_any().type_id(), value);
    }

    pub fn get<T: ContextValue>(&self) -> Option<&T> {
        self.map
            .get(&TypeId::of::<T>())
            .and_then(|v| v.as_any().downcast_ref::<T>())
    }

    pub fn contains<T: ContextValue>(&self) -> bool {
        self.map.contains_key(&TypeId::of::<T>())
    }

}

/// A request **deadline** — the maximum wall-clock the EFFECT (the upstream call) may take
/// before the gateway cuts it off with a `504`. A GENERIC in-flight-control primitive: it
/// rides the open [`Extensions`] seam (no core enum grows), and `serve` enforces it around
/// the forward, naming no plugin. It's *mechanism* the core owns; the **policy** (which
/// call gets which deadline) is a plugin's — the `timeout` plugin computes it from CEL, and
/// `budgets`/cancel will set it the same way. (In-flight control is the third concern,
/// after the pre- and post-effect planes, that the boundary-pushing chapters surfaced.)
#[derive(Debug, Clone, Copy)]
pub struct Deadline(pub std::time::Duration);

impl ContextValue for Deadline {
    fn kind(&self) -> &'static str {
        "core.deadline"
    }
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({ "millis": self.0.as_millis() as u64 })
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// One fallback **attempt target** — a fully-resolved alternate to try if the primary fails.
/// Carries the `Upstream` (provider + host + wire format) and the model to dispatch as, so the
/// re-dispatch can re-key EVERY target-sensitive concern (authz, credentials, translation,
/// timeout) on it — not just swap a URL.
#[derive(Debug, Clone)]
pub struct DispatchAttempt {
    pub upstream: Upstream,
    pub model: Option<ModelId>,
}

/// A **dispatch plan** — the ordered fallback targets to try after the primary, computed ONCE
/// (pre-effect) by a routing/fallback plugin. A GENERIC in-flight-control primitive, like
/// [`Deadline`]: it rides the open [`Extensions`] seam (no core enum grows), and `serve` walks
/// it in a bounded, NON-recursive loop — re-running the WHOLE pipeline for each attempt's
/// target, so the fallback is fully governed (not a naked side-call). Cycle-safe by
/// construction: the list is finite, captured once, and consumed left-to-right.
///
/// It's *mechanism* the core owns; the **policy** (which alternates, in what order) is the
/// plugin's — the `fallback` plugin resolves a configured chain into these candidates. `serve`
/// decides only what's *retryable* (generic HTTP semantics: 5xx/429, or a pre-dispatch
/// fidelity reject) and stops the moment bytes reach the client.
#[derive(Debug, Clone)]
pub struct DispatchPlan {
    pub candidates: Vec<DispatchAttempt>,
}

impl ContextValue for DispatchPlan {
    fn kind(&self) -> &'static str {
        "core.dispatch-plan/v1"
    }
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "candidates": self.candidates.iter().map(|a| serde_json::json!({
                "provider": a.upstream.provider.0,
                "model": a.model.as_ref().map(|m| m.0.clone()),
            })).collect::<Vec<_>>(),
        })
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// A generic marker: "if THIS attempt ends in a `Reject`, that rejection is a *fidelity*
/// failure — re-dispatch to the next target rather than returning it." Set by a plugin that
/// knows its reject means "try elsewhere" (the `translate` plugin on a `RejectAndFallBack`
/// verdict). `serve` honors it ONLY on a `Reject` terminal — so a POLICY reject (authz `403`),
/// which sets no marker, is returned to the caller, never re-dispatched. Names no plugin.
#[derive(Debug, Clone)]
pub struct RedispatchOnReject;

impl ContextValue for RedispatchOnReject {
    fn kind(&self) -> &'static str {
        "core.redispatch-on-reject"
    }
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!(true)
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// How a fan-out's N candidate outcomes are reconciled into ONE result. MECHANICAL names — the
/// product feature is a *configuration* (best-of-N = `CollectAll`; first-of-N = `FirstSuccess`;
/// consensus = `Quorum`; multi-sample eval = `AllSettled`). The spike models `CollectAll` first;
/// the rest are added when their chapter needs them (each a conscious `frozen_enums` change).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reconciliation {
    /// Run every candidate to completion, then a contributed `Selector` picks the winner; every
    /// candidate is billed. (best-of-N)
    CollectAll,
    /// Race the candidates; the first to complete with a 2xx wins. `cancel_losers` stops the rest
    /// (their usage is then UNKNOWN — the provider may bill mid-flight — never recorded as zero).
    /// (first-of-N / hedge)
    FirstSuccess { cancel_losers: bool },
}

/// A **fan-out plan** — run these candidates CONCURRENTLY (each a fully-governed attempt through
/// the dispatch kernel), then [`reconcile`](Self::reconciliation) the outcomes into one served
/// response. A generic core primitive on the open [`Extensions`] seam (no provider/plugin name):
/// the engine owns the fan-out + the accounting (each candidate billed); the **policy** (which
/// candidates, which reconciliation, which selector) is a routing plugin's. The sibling of
/// [`DispatchPlan`] (sequential) — `serve` picks the strategy by which plan is present.
#[derive(Debug, Clone)]
pub struct FanOutPlan {
    pub candidates: Vec<DispatchAttempt>,
    pub reconciliation: Reconciliation,
}

impl ContextValue for FanOutPlan {
    fn kind(&self) -> &'static str {
        "core.fanout-plan/v1"
    }
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "reconciliation": reconciliation_label(self.reconciliation),
            "candidates": self.candidates.iter().map(|a| serde_json::json!({
                "provider": a.upstream.provider.0,
                "model": a.model.as_ref().map(|m| m.0.clone()),
            })).collect::<Vec<_>>(),
        })
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

fn reconciliation_label(r: Reconciliation) -> &'static str {
    match r {
        Reconciliation::CollectAll => "collect-all",
        Reconciliation::FirstSuccess { .. } => "first-success",
    }
}

/// One candidate's outcome in a fan-out: the target it ran + how it ended (`completed` /
/// `failed-status-NNN` / `timeout`). The engine's per-candidate record for the fan-out trace.
#[derive(Debug, Clone)]
pub struct FanOutCandidate {
    pub target: String,
    pub outcome: String,
}

/// The **fan-out decision trace** — the engine's record of a fan-out: how it reconciled, every
/// candidate's outcome, and which was selected. The audit twin of best-of-N. Generic core type;
/// `serve` records it on the observe seam like [`DispatchTrace`].
#[derive(Debug, Clone)]
pub struct FanOutTrace {
    pub reconciliation: Reconciliation,
    pub candidates: Vec<FanOutCandidate>,
    pub selected: Option<String>,
}

impl ContextValue for FanOutTrace {
    fn kind(&self) -> &'static str {
        "core.fanout-trace/v1"
    }
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "reconciliation": reconciliation_label(self.reconciliation),
            "candidates": self.candidates.iter().map(|c| serde_json::json!({
                "target": c.target,
                "outcome": c.outcome,
            })).collect::<Vec<_>>(),
            "selected": self.selected,
        })
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// One attempt's DECISION record in a dispatch sequence — the *semantic target* the gateway
/// chose (`provider`/`model`) AND the concrete *upstream* it dialed (`host`/`path`), plus the
/// `outcome`. The two answer different questions (what was decided vs where it actually went),
/// and for fallback both matter.
#[derive(Debug, Clone)]
pub struct AttemptRecord {
    /// The per-attempt index within the logical call (`0` = primary, `1..` = re-dispatches). Lets
    /// the trace stitch attempts back to one request while keeping each one distinct.
    pub attempt: u32,
    pub provider: ProviderId,
    pub model: Option<ModelId>,
    pub host: Hostname,
    pub path: RoutePath,
    /// A human-readable outcome LABEL for the audit trail (`completed` / `retryable-status-503`
    /// / `cancelled` / …) — a descriptive trace string, not a control-flow value (that's
    /// [`super::super::transport`]'s typed results); kept a `String` deliberately.
    pub outcome: String,
}

/// The **dispatch trace** — the engine's per-attempt decision record across a (possibly
/// re-dispatched) call. The audit twin of the wire-level dial log: the dials prove *execution*,
/// this proves the *decision* (which target, why each attempt ended, the final landing). A
/// GENERIC core record `serve` builds as it walks the [`DispatchPlan`]; recorded on the observe
/// seam so it's read back like any other plugin value. Names no plugin.
#[derive(Debug, Clone)]
pub struct DispatchTrace {
    pub attempts: Vec<AttemptRecord>,
}

impl ContextValue for DispatchTrace {
    fn kind(&self) -> &'static str {
        "core.dispatch-trace/v1"
    }
    fn to_json(&self) -> serde_json::Value {
        let attempts: Vec<serde_json::Value> = self
            .attempts
            .iter()
            .map(|a| {
                serde_json::json!({
                    "attempt": a.attempt,
                    "target": target_label(&a.provider, &a.model),
                    "upstream": { "host": a.host.as_str(), "path": a.path.as_str() },
                    "outcome": a.outcome,
                })
            })
            .collect();
        let final_attempt = self.attempts.last();
        serde_json::json!({
            "attempts": attempts,
            "final_target": final_attempt.map(|a| target_label(&a.provider, &a.model)),
            "final_upstream": final_attempt.map(|a| serde_json::json!({ "host": a.host.as_str(), "path": a.path.as_str() })),
        })
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// `anthropic/claude-opus-4-8` (or just `anthropic` when no model) — the human-readable target.
fn target_label(provider: &ProviderId, model: &Option<ModelId>) -> String {
    match model {
        Some(m) => format!("{}/{}", provider.0, m.0),
        None => provider.0.clone(),
    }
}

/// The **collected upstream response** — the raw answer, gathered at end-of-stream
/// for the *post-effect* plane. Symmetric with [`ActionContext::request`] (the raw
/// inbound bytes): post-effect middlewares read this the way pre-effect ones read
/// the request. `chunks` preserves the on-wire boundaries (one per SSE event, one for
/// a unary body) so a recorder replays faithfully; `body()` is the flattened view a
/// usage/parse reader wants. Set by `serve` once the response stream has been observed
/// to completion — `None` on the decision path (no answer exists pre-effect).
#[derive(Debug, Clone)]
pub struct CollectedResponse {
    pub status: StatusCode,
    pub headers: Headers,
    pub chunks: Vec<Vec<u8>>,
}

impl CollectedResponse {
    /// The whole body, chunk boundaries flattened — for a reader that parses the
    /// full answer (usage extraction). The recorder keeps `chunks` instead.
    pub fn body(&self) -> Vec<u8> {
        self.chunks.concat()
    }
}

/// The per-call carrier. Read-only inside Middlewares; the Executor applies
/// `ContextUpdate` Actions between Middleware invocations.
#[derive(Debug, Clone, Default)]
pub struct ActionContext {
    pub call_id: CallId,
    /// The per-attempt index within ONE logical call (`call_id`). `0` = the primary attempt
    /// (route-resolved); `1..` = sequential fallback re-dispatches OR fan-out candidates. The
    /// logical `call_id` is SHARED across every attempt of a request — the audit/billing
    /// correlation key — while `attempt` distinguishes them: fallback/fan-out spend rolls up to
    /// one request, yet each governed attempt stays individually accountable. A per-attempt id is
    /// the projection `call_id#attempt` (see [`ActionContext::attempt_id`]).
    pub attempt: u32,
    pub route: RoutePath,
    /// The raw inbound request. A plugin is `func(ctx)->Action` and may read it
    /// (headers, body) — and mutate it via a `RewriteRequest` Action (e.g. a
    /// credentials plugin injecting the provider's key). `None` only before
    /// ingress / in fixture-only governance scenarios.
    pub request: Option<Request>,
    /// The **authority slot**: the resolved Principal's *full* Execution Context
    /// (roles, memberships, attributes). This is what `authorize` evaluates — the
    /// CEL `identity.*` facts come from here (commitment #4). An authenticator places
    /// the **Principal** here, never an Actor; for delegated calls it is derived from
    /// the same resolved Principal as `delegation_chain.principal`, so the two agree
    /// by construction.
    pub identity: Option<Identity>,
    /// Full RFC 8693 delegation chain — Principal + ordered Actors — the *who-acted-
    /// for-whom* audit structure. `None` for non-delegated calls. Authority still
    /// flows through `identity` (above); the chain carries the Actors (id + scope)
    /// for audit and attenuation, never the authorization decision.
    pub delegation_chain: Option<DelegationChain>,
    pub tenant: Option<Tenant>,
    pub workspace: Option<Workspace>,
    pub target: Option<Target>,
    pub dispatch_target: Option<DeploymentId>,
    /// The resolved upstream (provider + host + SDK path) for a passthrough call,
    /// set by the ingress `resolve` plugin and consumed by `relay` at Effect.
    /// Keeps resolution in ONE place: `resolve` decides *where*, `relay` just dials.
    pub upstream: Option<crate::domain::targets::Upstream>,
    /// The requested model, **extracted** (not translated) from the request body by
    /// `resolve` — a cheap read of the field the LLM wire formats share. `None` when
    /// the body carries none. Downstream plugins (auth/policy, later routing/pricing)
    /// read it; the relay still forwards the body untouched.
    pub model: Option<crate::domain::targets::ModelId>,
    pub task: Option<Task>,
    pub session: Option<Session>,
    pub unified_call: Option<UnifiedCall>,
    pub unified_response: Option<UnifiedResponse>,
    /// Set when a **terminal shortcut** (a `FetchRecording` cassette replay, a future cache
    /// hit) has claimed the response *without* dialing — so the pipeline must SKIP the
    /// Effect Stage (the relay must not also run and emit a phantom `Forward` that never
    /// executes). The raw-bytes twin of "`unified_response` is set": `serve` fulfils the
    /// terminal via an effector, the upstream is never dialed, and the decision trace stays
    /// honest (no `Forward` after a cassette hit). Generic; names no plugin.
    pub response_shortcut: bool,
    /// The raw collected upstream response (status + headers + chunks), set by
    /// `serve` at end-of-stream and read by the **post-effect** plane (`usage`,
    /// `recorder`). `None` pre-effect — the answer doesn't exist yet.
    pub response: Option<CollectedResponse>,
    pub translation_verdict: Option<TranslationVerdict>,
    pub authorization_decision: Option<AuthorizationDecision>,
    pub tags: Tags,
    pub annotations: HashMap<AnnotationKey, serde_json::Value>,
    /// Open, typed, plugin-extensible state (FINDING F20). Core domain
    /// primitives are the fields above; anything a *custom* plugin needs to
    /// carry across middlewares lives here, keyed by type — no core edit.
    pub extensions: Extensions,
}

impl ActionContext {
    pub fn new(call_id: CallId, route: RoutePath) -> Self {
        Self {
            call_id,
            route,
            ..Default::default()
        }
    }

    /// The per-attempt id — the logical `call_id` qualified by the attempt index (`call_id#N`).
    /// Trace/audit stitching keys on this: every attempt of one request shares the `call_id`
    /// prefix, so a reader rolls them up; the `#N` suffix keeps each attempt distinct.
    pub fn attempt_id(&self) -> String {
        format!("{}#{}", self.call_id, self.attempt)
    }

    /// The resolved provenance of THIS attempt — who/what/which-call — as a single
    /// [`Attribution`](crate::domain::attribution::Attribution) value. Every accounting/audit
    /// row embeds this instead of re-extracting the fields, so a new provenance dimension is added
    /// in ONE place (the `Attribution` type + here) and flows to every row without touching a plugin.
    pub fn attribution(&self) -> crate::domain::attribution::Attribution {
        crate::domain::attribution::Attribution {
            call_id: self.call_id.clone(),
            attempt: self.attempt,
            identity: self.identity.as_ref().map(|i| i.id.clone()),
            tenant: self.identity.as_ref().map(|i| i.tenant.0.clone()),
            model: self.model.clone(),
        }
    }
}
