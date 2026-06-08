//! Action — what Middlewares produce.
//!
//! Per behavior.md → Action: two kinds, distinguished by transport, not by
//! semantics.
//!
//!   * **Reactive**  — in-Pipeline; shape what the gateway returns for the
//!     current call. Examples: reject, modify, pick downstream, return 429.
//!   * **Imperative** — out-of-band; change external state. Examples: write
//!     audit, cancel session, mint a token, persist a Session.
//!
//! The spike adds **ContextUpdate** as a third variant — populates the
//! ActionContext for downstream Middlewares. Keeps Middlewares pure (they
//! return values, never mutate `ctx`); the Executor applies updates.
//!
//! **Every Action records its DelegationSource** — which customer Policy
//! authorized it, when authored, by whom. This is the load-bearing audit
//! property from properties.md → Auditability.

use chrono::{DateTime, Utc};
use serde::Serialize;
use std::collections::HashMap;

use std::sync::Arc;

use crate::domain::auth::{DelegationChain, Identity, IdentityId, Workspace};
use crate::domain::names::{
    AnnotationKey, DimensionKey, DimensionValue, PolicyName, Reason, StatusCode,
};
use crate::domain::secret::Secret;
use crate::domain::targets::{DeploymentId, ModelId, Target, TranslationVerdict, Upstream};
use crate::domain::unified::{UnifiedCall, UnifiedResponse};
use crate::domain::work::{Session, Task};
use crate::core::runtime::context::ContextValue;
use crate::core::runtime::policy::AuthorizationDecision;

/// Per-Action provenance: who authorized this Action to fire. Without this
/// field, the gateway can't claim "delegated control with audit replay" — see
/// properties.md and tool-governance.md.
///
/// Two variants make the customer-Policy vs gateway-default split structural:
/// the audit envelope can pattern-match on the variant rather than parsing a
/// `default:` string prefix.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum DelegationSource {
    /// A customer-authored Policy authorized this Action. The audit envelope
    /// will carry these fields verbatim — they ARE the audit-replay anchor.
    CustomerPolicy {
        policy_name: PolicyName,
        authored_by: IdentityId,
        authored_at: DateTime<Utc>,
    },
    /// No customer Policy applied; a gateway-shipped default fired. Still
    /// recorded — "no silent decisions."
    GatewayDefault { rule: &'static str },
}

impl DelegationSource {
    pub fn gateway_default(rule: &'static str) -> Self {
        Self::GatewayDefault { rule }
    }

    pub fn customer(name: PolicyName, by: IdentityId, at: DateTime<Utc>) -> Self {
        Self::CustomerPolicy {
            policy_name: name,
            authored_by: by,
            authored_at: at,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Action {
    pub kind: ActionKind,
    pub delegation_source: DelegationSource,
    /// The Middleware that produced this Action. `&'static str` because every
    /// Middleware's name is a string literal (per `Middleware::name()`); no
    /// per-Action allocation. `Action` is serialize-only (audit emits JSON;
    /// nothing reads Actions back into Rust).
    pub middleware: &'static str,
}

impl Action {
    /// A gateway-originated Action from middleware `name`: fills the `delegation_source`
    /// (`gateway_default(name)`) and `middleware` (`name`) tail every plugin otherwise repeats —
    /// so a plugin writes `Action::gateway(kind, "x")` instead of spelling both fields (and the
    /// name twice). The standard constructor for a plugin's own Actions.
    pub fn gateway(kind: ActionKind, name: &'static str) -> Self {
        Self { kind, delegation_source: DelegationSource::gateway_default(name), middleware: name }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ActionKind {
    /// Populate the ActionContext for downstream Middlewares. Pure-value
    /// alternative to mutable `ctx`. The Executor applies these between
    /// Middleware invocations.
    Context(ContextUpdate),
    /// Affect the current call: reject, modify, pick a downstream, etc.
    Reactive(ReactiveAction),
    /// Affect external state. Outlives the call; carries authority.
    Imperative(ImperativeAction),
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "set", rename_all = "kebab-case")]
pub enum ContextUpdate {
    /// Carries the *whole* Identity — fixes the latent bug where ID-only
    /// updates would no-op against an empty Option slot.
    Identity(Identity),
    /// The per-call delegation chain — *who's acting for whom* (one Principal +
    /// an ordered Actor chain, RFC 8693 nested `act`). Produced by `delegation`;
    /// authorization still reads the **Principal** (commitment #4), the full chain
    /// is carried for audit. A generic auth-domain value, like `Identity`.
    DelegationChain(DelegationChain),
    Workspace(Workspace),
    Target(Target),
    DispatchTarget(DeploymentId),
    Task(Task),
    Session(Session),
    TranslationVerdict(TranslationVerdict),
    /// The per-action authorization decision, recorded as an Information
    /// Source for downstream Middlewares (audit consumes it). Per
    /// tool-governance.md Phase 1 deliverable: `(Identity chain, Target, Args)
    /// → Verdict` is a typed shape, not a side effect.
    AuthorizationDecision(AuthorizationDecision),
    UnifiedCall(UnifiedCall),
    UnifiedResponse(UnifiedResponse),
    /// Free-form annotations from Annotation Policies (pricing, tagging, etc.).
    Annotation { key: AnnotationKey, value: serde_json::Value },
    /// Set a **typed, non-core plugin value** in the context's Extensions map
    /// (FINDING F20). The core enumerates none of these — any plugin defines its
    /// own type, produces it here, and another reads it by type. Serialized for
    /// audit as `{ kind, value }` via the value's own JSON projection.
    Extension(#[serde(serialize_with = "serialize_extension")] Arc<dyn ContextValue>),
}

fn serialize_extension<S>(value: &Arc<dyn ContextValue>, s: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    use serde::ser::SerializeMap;
    let mut m = s.serialize_map(Some(2))?;
    m.serialize_entry("kind", value.kind())?;
    m.serialize_entry("value", &value.to_json())?;
    m.end()
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum ReactiveAction {
    /// **Resolve** — the ingress decision: *what* this call is for. Carries the
    /// resolved `Upstream` (provider + host + SDK path, from the route) and the
    /// requested `model` (`None` until a wire-format parse reads the body — a
    /// byte-blind passthrough leaves it `None`). Non-terminal: it's the chain's
    /// FIRST action, populating `ctx.upstream` so later stages (here `relay`;
    /// later routing / pricing / scope) act on a single, recorded resolution.
    Resolve { upstream: Upstream, model: Option<ModelId> },
    /// **Reject** the call with an error status — terminates it (404 unknown
    /// provider, 401 no key, 403 denied, 429 rate-limited). The deny outcome.
    Reject { status: StatusCode, reason: Reason },
    /// **Fulfill** — terminate by *serving a response* (a cache hit, a VCR
    /// replay, a canned mock). Sets `ctx.unified_response`; the call continues
    /// (audit, usage still run) but the Effect Stage is skipped — a response
    /// already exists. The success short-circuit, distinct from `Reject`. No
    /// core knowledge of any plugin: cache / replay / mock all produce this.
    Fulfill { response: UnifiedResponse },
    /// Modify the in-flight UnifiedCall (translation, header injection, etc.).
    RewriteCall(UnifiedCall),
    /// **RewriteRequest** — mutate the raw OUTBOUND request's headers before
    /// effect. Non-terminal. The credentials plane uses it to inject the gateway's
    /// upstream key (`set_headers`) and strip the caller's inbound credential
    /// (`remove_headers`) so it never leaks upstream. Generic header ops — the core
    /// names no plugin; anticipated by `context.rs`. The executor applies it to
    /// `ctx.request`, and `serve` forwards the mutated request.
    ///
    /// Header VALUES are [`Secret`] — they serialize as an audit-safe **hint** (`…eway`,
    /// last-4) into the decision trace + audit, so injecting a credential can never leak
    /// the plaintext (yet the hint still says *which* key); the executor calls
    /// `.expose()` to put the real value on the wire. `source` is audit-safe provenance
    /// (WHICH credential + WHY it matched, e.g. `"ANTHROPIC_API_KEY (scope: tenant ==
    /// \"acme\")"`) — `None` for a non-credential rewrite.
    RewriteRequest {
        set_headers: Vec<(String, Secret)>,
        remove_headers: Vec<String>,
        /// Optional new OUTBOUND body. Rewriting the body is as generic as rewriting headers
        /// (translation re-serializes the call into the target's format; credentials only
        /// touch headers, so they leave this `None`). The executor applies it to
        /// `ctx.request.body`; `serve` forwards the result. Not a `Secret` — a request body
        /// isn't a credential. Keeps the wire-format work in the plugin, not the core.
        #[serde(skip_serializing_if = "Option::is_none")]
        set_body: Option<Vec<u8>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    /// **Forward** the call to an upstream Provider — the happy path (this is
    /// what a passthrough produces). Carries the resolved `Upstream` (provider +
    /// host + SDK path) to relay to.
    Forward { upstream: Upstream },
    /// **FetchRecording** — terminate by serving a previously-stored raw response
    /// (a replay/cache **Shortcut**). The Effect Stage is skipped and no upstream
    /// is dialed; the executor fetches the bytes from whatever store produced this
    /// key. The `key` is an **opaque string owned by the plugin that emitted the
    /// action** — core attaches no meaning to it (it never names a concrete store).
    /// Wire-format-agnostic: raw bytes in, raw bytes out.
    FetchRecording { key: String },
    /// Continue without changing the call.
    Continue,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum ImperativeAction {
    // Boxed: `AuditRecord` is by far the largest variant (two chains + dimensions), so box it to
    // keep `ImperativeAction` small.
    EmitAudit(Box<AuditRecord>),
    /// Persist a Session for later resumption / replay.
    PersistSession(Session),
    /// **Custom** — an open imperative effect a plugin defines and performs itself
    /// (cancel a vendor session, call 3 APIs, write to a sink). The executor runs
    /// `perform()` and names nothing: the effect holds its own deps. This is the
    /// imperative twin of the reactive `Effector` (F33) and the open-variant
    /// pattern of `ContextUpdate::Extension` (F20) — a new effect never edits core.
    Custom(#[serde(serialize_with = "serialize_effect")] Arc<dyn ImperativeEffect>),
}

/// An out-of-band side effect a plugin defines (the open imperative plane, F33).
/// It carries its own dependencies and performs itself, so `LiveExecutor` names no
/// plugin. Serialized for audit as `{ kind }` (mirrors `ContextValue`).
#[async_trait::async_trait]
pub trait ImperativeEffect: Send + Sync + std::fmt::Debug {
    /// A stable label for audit/trace.
    fn kind(&self) -> &'static str;
    /// Perform the effect (write, cancel, notify, …). Holds its own deps.
    async fn perform(&self);
}

fn serialize_effect<S>(effect: &Arc<dyn ImperativeEffect>, s: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    use serde::ser::SerializeMap;
    let mut m = s.serialize_map(Some(1))?;
    m.serialize_entry("kind", effect.kind())?;
    m.end()
}

/// Typed audit envelope. Per properties.md → Auditability: "every Action
/// traceable to a delegation source." This is the shape an audit-replay
/// consumer reads — no `serde_json::Value` escape hatches at this layer.
#[derive(Debug, Clone, Serialize)]
pub struct AuditRecord {
    /// Who / what / which-call — the shared provenance (`call_id`, `attempt`, identity, tenant,
    /// model). Flattened, so the audit row stays flat; a new dimension is added on `Attribution`.
    #[serde(flatten)]
    pub attribution: crate::domain::attribution::Attribution,
    pub delegation_chain: DelegationChainAudit,
    pub authorship_chain: AuthorshipChainAudit,
    /// Every Action that fired, with its DelegationSource — replayable.
    pub policies_fired: Vec<PolicyFired>,
    /// Bounded-cardinality dimensions only (per properties.md → Observability).
    pub dimensions: HashMap<DimensionKey, DimensionValue>,
    /// Per-action authorization decision, typed (per tool-governance.md Phase 1).
    pub authorization: Option<AuthorizationDecision>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DelegationChainAudit {
    pub principal: IdentityId,
    pub actors: Vec<IdentityId>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AuthorshipChainAudit {
    pub identity: IdentityId,
    pub created_by: Option<IdentityId>,
}

/// One Policy outcome on a call. The outcome enum is typed — no string-tag
/// pattern-matching at consumers.
#[derive(Debug, Clone, Serialize)]
pub struct PolicyFired {
    pub policy: PolicyName,
    pub outcome: PolicyOutcome,
    pub delegation_source: DelegationSource,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "outcome", rename_all = "kebab-case")]
pub enum PolicyOutcome {
    Passed,
    Denied { reason: Reason },
    Picked { dispatch_target: DeploymentId },
    Annotated { key: AnnotationKey },
}
