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

use std::collections::HashMap;

use crate::domain::auth::{DelegationChain, Identity, IdentityId, Tenant, Workspace, WorkspaceId};
use crate::domain::cost::Tags;
use crate::domain::names::{AnnotationKey, CallId, RoutePath};
use crate::domain::targets::{DeploymentId, Target, TranslationVerdict};
use crate::domain::unified::{UnifiedCall, UnifiedResponse};
use crate::domain::work::{Session, Task};
use crate::pipeline::policy::AuthorizationDecision;

/// Identifies which Source kinds a Middleware reads — declared as Capability
/// requires. The Composer verifies a Source is populated (by an earlier
/// Middleware's ContextUpdate Action) before invoking the reader.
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

/// The per-call carrier. Read-only inside Middlewares; the Executor applies
/// `ContextUpdate` Actions between Middleware invocations.
#[derive(Debug, Clone, Default)]
pub struct ActionContext {
    pub call_id: CallId,
    pub route: RoutePath,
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
