//! Stage — the invariant Pipeline shape.
//!
//! Per behavior.md, the Stage sequence is *invariant across every traffic
//! shape*. Middlewares attach at Stages; different traffic shapes get
//! different Middleware compositions at the same Stages, never different
//! Stage sequences.
//!
//! Spike subset of the full 14-Stage list (`-1..=12`). The full list lives in
//! behavior.md; here we include enough to demonstrate every architectural
//! corner the spike exercises.

use serde::{Deserialize, Serialize};

/// A pipeline ordering priority — *lower runs first*. A newtype over a uint, not
/// a bare integer: the domain carries no naked primitives. Wide-spaced (Stages
/// step by 100) so values can be inserted between without renumbering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Priority(pub u32);

impl Priority {
    pub fn get(self) -> u32 {
        self.0
    }
}

impl std::fmt::Display for Priority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Stage {
    /// Ingress — parse the call. Establishes route + traffic shape.
    /// Per-call composition base is resolved here.
    Ingress,
    /// Resolve verified Identity chain (RFC 8693 token shape).
    AuthResolve,
    /// Resolve Tenant + Workspace memberships. Composition refinement completes here.
    ScopeResolve,
    /// Mint Task + Session.
    WorkSetup,
    /// Allow/Deny gates: rate-limit, ACL, Workspace state, authorization.
    PreDispatchPolicy,
    /// Choice Policy picks a Deployment.
    Routing,
    /// Wire-Format conversion + cross-Model translation.
    Translate,
    /// Pre-dispatch fulfillment — a cache / replay / mock plugin may serve a
    /// response here (a "fulfill" short-circuit). If one does, the Dispatch
    /// Stage is skipped: a response already exists, so there's nothing to
    /// dispatch. The core names no plugin here — it's just "the place a stored
    /// response can stand in for the upstream call." Inserted between Translate
    /// (600) and Dispatch (700); the wide-spaced priorities (650) made adding
    /// it a non-event — no renumbering.
    PreDispatch,
    /// Send the call downstream.
    Dispatch,
    /// Response streams back (or single-shot).
    ResponseStream,
    /// Imperative: write the two-chain audit record + delegation source per Action.
    AuditEmit,
}

impl Stage {
    pub const ALL: &'static [Stage] = &[
        Stage::Ingress,
        Stage::AuthResolve,
        Stage::ScopeResolve,
        Stage::WorkSetup,
        Stage::PreDispatchPolicy,
        Stage::Routing,
        Stage::Translate,
        Stage::PreDispatch,
        Stage::Dispatch,
        Stage::ResponseStream,
        Stage::AuditEmit,
    ];

    /// Wide-spaced priority number — THE ordering authority for the pipeline.
    ///
    /// This is the point: **config never orders Middlewares.** A plugin
    /// declares its Stage; the Stage's priority orders it; the Capability DAG
    /// breaks ties within a Stage. Config is a *set* of enabled plugins, not
    /// an ordered chain — listing order in config is meaningless.
    ///
    /// Gaps of 100 leave room to insert a new Stage between two existing ones
    /// (e.g. a `spawn-authority` Stage at -200, or a stage at 450) without
    /// renumbering anything — the init.d / BASIC-line-number trick.
    pub fn priority(self) -> Priority {
        Priority(match self {
            Stage::Ingress => 0,
            Stage::AuthResolve => 100,
            Stage::ScopeResolve => 200,
            Stage::WorkSetup => 300,
            Stage::PreDispatchPolicy => 400,
            Stage::Routing => 500,
            Stage::Translate => 600,
            Stage::PreDispatch => 650,
            Stage::Dispatch => 700,
            Stage::ResponseStream => 800,
            Stage::AuditEmit => 900,
        })
    }

    /// True once the auth context + scope are settled. Per-call composition
    /// refinement happens here; Stages after this run only the resolved
    /// (refined) Middleware composition.
    pub fn composition_frozen_after(self) -> bool {
        self >= Stage::ScopeResolve
    }
}
