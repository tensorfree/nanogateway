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

use crate::domain::auth::{DelegationChain, Identity, IdentityId, Tenant, Workspace, WorkspaceId};
use crate::domain::cost::Tags;
use crate::domain::names::{AnnotationKey, CallId, RoutePath};
use crate::domain::request::Request;
use crate::domain::targets::{DeploymentId, Target, TranslationVerdict};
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
    Usage,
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

    /// For audit: every plugin value present, as (kind, json).
    pub fn iter_json(&self) -> impl Iterator<Item = (&'static str, serde_json::Value)> + '_ {
        self.map.values().map(|v| (v.kind(), v.to_json()))
    }
}

/// The per-call carrier. Read-only inside Middlewares; the Executor applies
/// `ContextUpdate` Actions between Middleware invocations.
#[derive(Debug, Clone, Default)]
pub struct ActionContext {
    pub call_id: CallId,
    pub route: RoutePath,
    /// The raw inbound request. A plugin is `func(ctx)->Action` and may read it
    /// (headers, body) — and mutate it via a `RewriteRequest` Action (e.g. a
    /// credentials plugin injecting the provider's key). `None` only before
    /// ingress / in fixture-only governance scenarios.
    pub request: Option<Request>,
    pub identity: Option<Identity>,
    /// Full RFC 8693 delegation chain — Principal + ordered Actors.
    /// `None` for fixture-only scenarios; populated by `auth-resolve` in real
    /// flow. Authorization Middlewares read `delegation_chain.principal` for
    /// authority (per commitment #4).
    pub delegation_chain: Option<DelegationChain>,
    pub tenant: Option<Tenant>,
    pub workspace: Option<Workspace>,
    pub target: Option<Target>,
    pub dispatch_target: Option<DeploymentId>,
    /// The resolved upstream (provider + host + SDK path) for a passthrough call,
    /// set by the ingress `resolve` plugin and consumed by `relay` at Dispatch.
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
    /// Enrichment: token usage extracted from the response by `extract-usage`.
    /// Consumed by `pricing`, `attribution`, `audit` downstream.
    pub usage: Option<crate::domain::cost::Usage>,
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

    /// Authority-anchoring identity for the call (Auth commitment #4).
    /// Always returns the Principal of the delegation chain — never an Actor.
    /// This is what authorization Middlewares read.
    ///
    /// Resolution order: prefer the typed `DelegationChain.principal` when
    /// present (multi-Actor case); fall back to `identity` (fixture-only).
    /// Both should agree; the chain version is authoritative.
    pub fn authorizing_identity(&self) -> Option<&IdentityId> {
        self.delegation_chain
            .as_ref()
            .map(|c| c.authorizing_identity())
            .or_else(|| self.identity.as_ref().map(|i| &i.id))
    }

    pub fn current_workspace(&self) -> Option<&WorkspaceId> {
        self.workspace.as_ref().map(|w| &w.id)
    }
}
