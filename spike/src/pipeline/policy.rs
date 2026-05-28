//! Policy — pure decision rules consumed by Middlewares.
//!
//! Per behavior.md: Policies are *pure functions* of their inputs, with three
//! verdict shapes — Allow/Deny, Choice, Annotation. A Middleware composes
//! Policies; Policies don't act, the Middleware does.
//!
//! The Cedar-shape representation here (`PolicyRule` with `ContextPredicate`)
//! is the *spike's* simplification of a Cedar-compatible policy language.
//! The real codebase would embed Cedar (per `competition/identity-authz.md`)
//! and Policies would compile from customer-authored Cedar source.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::domain::auth::IdentityId;
use crate::domain::names::{PolicyName, Reason, ToolName};

/// Allow/Deny verdict — the most common Policy shape.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "kebab-case")]
pub enum Verdict {
    Allow,
    Deny { reason: Reason },
}

/// The authorization decision shape — per tool-governance.md Phase 1
/// deliverables: `(Identity chain, Action, Target, Args) → Verdict`.
/// Produced by the `authorize` Middleware as a typed ContextUpdate Action;
/// consumed by audit downstream (recorded in the audit envelope).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthorizationDecision {
    pub verdict: Verdict,
    pub policy: PolicyName,
    pub authorized_by: IdentityId,
}

/// A single customer-authored authorization rule. Cedar-shape.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyRule {
    pub name: PolicyName,
    /// The predicate against the current call's ActionContext.
    /// Cedar-shape: matches on `principal`, `action`, `resource` triples.
    pub when: ContextPredicate,
    pub verdict: Verdict,
    /// Per-Action delegation-source binding — recorded in audit.
    pub authored_by: IdentityId,
    pub authored_at: DateTime<Utc>,
}

/// The Target kinds a Predicate can match against. Distinct from `Target` —
/// this is a pattern, not a value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TargetKindPattern {
    Llm,
    McpTool,
}

/// Cedar-shape predicate. Real Cedar has a full grammar; the spike's
/// predicate is a typed struct with a small set of match fields.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextPredicate {
    /// Match if the call's authorizing Identity is in this set.
    pub principal_in: Option<Vec<IdentityId>>,
    /// Match a target variant by kind.
    pub target_kind: Option<TargetKindPattern>,
    /// Tool name match for McpTool variants.
    pub tool: Option<ToolName>,
}
