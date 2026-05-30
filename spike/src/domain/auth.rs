//! Auth — Identity, Tenant, Workspace, Scope.
//!
//! Per auth.md: Identity carries *two* chains — Authorship (static, immutable,
//! bottoms-out at a human) and Delegation (dynamic, Principal+Actors, RFC 8693
//! shape, OBO-only). Plus four interface commitments:
//!   #1 OBO-only — Principal immutable across the chain.
//!   #2 Free policy keying — policies attach freely.
//!   #3 One Principal per call.
//!   #4 Authority from the Principal slot only.
//!
//! Spike simplification: DataBoundary + Group as separate concepts are TODO.
//! Workspace::memberships covers WHO via Identity's membership set for now.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct IdentityId(pub String);

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TenantId(pub String);

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct WorkspaceId(pub String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountType {
    User,
    ServiceAccount,
    Agent,
}

/// A capability scope — what the holder is allowed to do.
///
/// Per `competition/identity-authz.md` → RFC 8693 attenuation: authority shrinks
/// monotonically along the chain. Each Actor's scope must be a *subset* of its
/// Principal's scope. Enforced as a type-level invariant by `Identity::add_actor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scope {
    /// Permission set. `["*"]` is the universal scope (humans / blueprints typically).
    pub permissions: BTreeSet<String>,
    /// Workspaces the holder may operate in (empty = all workspaces in scope).
    pub workspaces: BTreeSet<WorkspaceId>,
}

impl Scope {
    pub fn universal() -> Self {
        Self {
            permissions: BTreeSet::from(["*".to_string()]),
            workspaces: BTreeSet::new(),
        }
    }

    pub fn empty() -> Self {
        Self {
            permissions: BTreeSet::new(),
            workspaces: BTreeSet::new(),
        }
    }

    /// True iff `self` is at most as permissive as `parent`. The monotonic-narrowing
    /// invariant: an Actor's scope must satisfy `narrower_or_equal(parent_scope)`.
    pub fn narrower_or_equal(&self, parent: &Scope) -> bool {
        let perms_ok = parent.permissions.contains("*")
            || self.permissions.is_subset(&parent.permissions);
        let ws_ok = parent.workspaces.is_empty() || self.workspaces.is_subset(&parent.workspaces);
        perms_ok && ws_ok
    }
}

/// Authorship — *who created this Identity*. Static, immutable. Chains
/// bottom out at humans (commitment #1 of authorship).
///
/// The blueprint-vs-instance distinction (commitment #3) is represented by
/// `instance_of`: an instance carries a reference to its blueprint AND its
/// spawning Identity.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Authorship {
    /// The Identity that created this one. `None` only for humans (account_type=User).
    pub created_by: Option<IdentityId>,
    /// If this is an instance (per-spawn), the blueprint it was derived from.
    pub instance_of: Option<IdentityId>,
    /// If this is an instance, the Identity that spawned it.
    pub spawned_by: Option<IdentityId>,
}

impl Authorship {
    pub fn human_root() -> Self {
        Self { created_by: None, instance_of: None, spawned_by: None }
    }

    pub fn created_by(creator: IdentityId) -> Self {
        Self { created_by: Some(creator), instance_of: None, spawned_by: None }
    }

    pub fn instance(blueprint: IdentityId, spawner: IdentityId) -> Self {
        Self {
            created_by: Some(blueprint.clone()),
            instance_of: Some(blueprint),
            spawned_by: Some(spawner),
        }
    }
}

/// A single link in the delegation chain — "Actor acting on behalf of someone".
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Actor {
    pub identity: IdentityId,
    /// The Actor's scope. Must satisfy `narrower_or_equal` against its parent
    /// (Principal for the first Actor, prior Actor for subsequent).
    pub scope: Scope,
    pub account_type: AccountType,
}

/// Delegation chain — *who's invoking the call*. Per-call, dynamic.
/// One Principal (commitment #3) + ordered list of Actors.
///
/// RFC 8693 wire format: `{ "sub": <principal>, "act": { "sub": <actor1>,
/// "act": { "sub": <actor2>, ... } } }` — nested `act` claims for multi-hop.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DelegationChain {
    pub principal: Actor,
    pub actors: Vec<Actor>,
}

impl DelegationChain {
    /// One-Identity chain (Principal == Actor).
    pub fn single(principal: Actor) -> Self {
        Self { principal, actors: vec![] }
    }

    /// Add an Actor on behalf of the current top-of-chain.
    ///
    /// Enforces the *capability-attenuation invariant* (RFC 8693 / `competition/
    /// identity-authz.md`): the new Actor's scope MUST be `narrower_or_equal`
    /// to the parent's scope. Rejected at construction otherwise — authority
    /// can be passed but never amplified.
    pub fn add_actor(&mut self, actor: Actor) -> anyhow::Result<()> {
        let parent_scope = self
            .actors
            .last()
            .map(|a| &a.scope)
            .unwrap_or(&self.principal.scope);
        if !actor.scope.narrower_or_equal(parent_scope) {
            anyhow::bail!(
                "capability-attenuation violation: actor {} has broader scope than parent",
                actor.identity.0
            );
        }
        self.actors.push(actor);
        Ok(())
    }

    /// The Identity that anchors authority for the call (commitment #4).
    /// Authorization Middlewares MUST read from Principal — never from Actors.
    pub fn authorizing_identity(&self) -> &IdentityId {
        &self.principal.identity
    }

    /// The most recent Actor — what we observe doing the action.
    /// Used for audit / observability only, never for authorization.
    pub fn observed_actor(&self) -> &Actor {
        self.actors.last().unwrap_or(&self.principal)
    }
}

/// An Identity — the unit of who/what is in the system.
///
/// Carries both chains. Memberships are taken from the Principal slot only at
/// authorization time (commitment #4) but the data lives on every Identity.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Identity {
    pub id: IdentityId,
    pub account_type: AccountType,
    pub tenant: TenantId,
    pub authorship: Authorship,
    pub memberships: Vec<WorkspaceId>,
    /// The maximum scope this Identity may hold (when acting as Principal).
    /// Per-Actor scopes attenuate from this when the Identity sits in an Actor slot.
    pub max_scope: Scope,
    /// RBAC roles, **produced by the configured `auth` plugin** (OIDC groups,
    /// API-key tier, SPIFFE selectors, …). A core auth domain value with a
    /// pluggable source. Operator policy (config `[[refine]]`) keys on these to
    /// shape the per-call middleware chain — e.g. role `admin` bypasses
    /// rate-limit. The plugins being bypassed never see roles (FINDING F23).
    #[serde(default)]
    pub roles: std::collections::BTreeSet<String>,
}

/// A Tenant — the structural root. Hard outer boundary.
///
/// Spike simplification: jurisdiction + compliance_baseline are TODO. The
/// real type carries the Data Boundary attachment for the Jurisdictional layer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tenant {
    pub id: TenantId,
    pub name: super::names::TenantName,
}

/// Reserved Workspace kinds + custom. Per auth.md → "Workspace trees", the
/// framework recognizes a fixed set; everything else is `Custom(WorkspaceKindName)`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkspaceKind {
    Project,
    Environment,
    Compliance,
    Criticality,
    Custom(super::names::WorkspaceKindName),
}

impl WorkspaceKind {
    pub fn as_str(&self) -> &str {
        match self {
            WorkspaceKind::Project => "project",
            WorkspaceKind::Environment => "environment",
            WorkspaceKind::Compliance => "compliance",
            WorkspaceKind::Criticality => "criticality",
            WorkspaceKind::Custom(name) => name.as_str(),
        }
    }
}

/// A Workspace — the WHAT-flavor categorization (Project / Environment /
/// Compliance / Criticality / custom kinds).
///
/// Spike simplification: only one Workspace tree (not per-kind). The real
/// model has many independent trees per Tenant.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Workspace {
    pub id: WorkspaceId,
    pub tenant: TenantId,
    pub kind: WorkspaceKind,
    pub state: WorkspaceState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceState {
    Active,
    Throttled,
    Frozen,
}

/// How a set of auth Rules combine into one verdict.
///
/// `Any` is OR (the first Rule that authenticates wins — a caller may present
/// *any* accepted credential); `All` is AND (every Rule must authenticate —
/// e.g. an API key *and* a tenant header). The mode is what makes the resolved
/// chain dynamic: under `Any` the later Rules drop out once one matches; under
/// `All` they all run. See [`AuthConfig`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthMode {
    /// OR — authenticated if *any* Rule matches (first match wins).
    #[default]
    Any,
    /// AND — authenticated only if *every* Rule matches (roles are unioned).
    All,
}

/// One authentication Rule — a named CEL expression of type `request → Identity`.
///
/// The expression is evaluated against the inbound `request` (`method`, `path`,
/// `headers`) and returns either a map of Identity attributes
/// (`{"id": ..., "tenant": ..., "roles": [...]}`) on a match, or `null` when the
/// Rule does not authenticate. This is the toy *and* the point: auth is a pure
/// `request → Identity` function the operator writes in config, evaluated by the
/// `auth` plugin (see `layers/auth.rs`). Extracting an Identity from a header is
/// a demo, not production — its job is to introduce CEL evaluation of the chain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthRule {
    /// Rule name — surfaces in the resolved chain as the Middleware `auth:<name>`,
    /// so a scenario can assert *which* Rule authenticated.
    pub name: String,
    /// The CEL expression: `request → (identity-map | null)`.
    pub cel: String,
}

/// The `auth` plugin's config slice — a `mode` + an ordered list of [`AuthRule`]s.
///
/// Lives wherever it is attached: `[plugins.auth]` (global — all routes) or
/// `[providers.<name>.auth]` (scoped — only that provider's routes). The same
/// shape in both places; *where* it sits is what sets the attach scope.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AuthConfig {
    #[serde(default)]
    pub mode: AuthMode,
    #[serde(default)]
    pub rules: Vec<AuthRule>,
}

#[cfg(test)]
mod tests {
    //! Exercises the capability-attenuation invariant (B2 in PLAN.md).
    //!
    //! The architectural commitment from `competition/identity-authz.md`:
    //! authority shrinks monotonically along the delegation chain. Each Actor's
    //! scope must be ⊆ its parent's scope. Enforced at *construction* time —
    //! a broader-scoped Actor is rejected, never silently admitted.

    use super::*;

    fn actor(id: &str, perms: &[&str]) -> Actor {
        Actor {
            identity: IdentityId(id.into()),
            scope: Scope {
                permissions: perms.iter().map(|s| s.to_string()).collect(),
                workspaces: BTreeSet::new(),
            },
            account_type: AccountType::Agent,
        }
    }

    fn principal(id: &str, perms: &[&str]) -> Actor {
        Actor {
            identity: IdentityId(id.into()),
            scope: Scope {
                permissions: perms.iter().map(|s| s.to_string()).collect(),
                workspaces: BTreeSet::new(),
            },
            account_type: AccountType::User,
        }
    }

    #[test]
    fn narrower_actor_is_admitted() {
        let mut chain = DelegationChain::single(principal("alice", &["read", "write"]));
        let result = chain.add_actor(actor("claude-code", &["read"]));
        assert!(result.is_ok(), "narrower scope must be admitted");
        assert_eq!(chain.actors.len(), 1);
        assert_eq!(chain.authorizing_identity().0, "alice");
        assert_eq!(chain.observed_actor().identity.0, "claude-code");
    }

    #[test]
    fn equal_scope_actor_is_admitted() {
        let mut chain = DelegationChain::single(principal("alice", &["read"]));
        let result = chain.add_actor(actor("agent-clone", &["read"]));
        assert!(result.is_ok(), "equal scope must be admitted (it's ⊆)");
    }

    #[test]
    fn broader_actor_is_rejected() {
        // The load-bearing invariant: an Actor with a *broader* scope than
        // its Principal cannot be added. This rules out the confused-deputy
        // attack — an agent invoked by a low-authority Principal can never
        // gain authority by virtue of its own credentials.
        let mut chain = DelegationChain::single(principal("alice", &["read"]));
        let result = chain.add_actor(actor("over-privileged", &["read", "write"]));
        assert!(
            result.is_err(),
            "broader scope must be rejected — attenuation is monotonic"
        );
        assert_eq!(chain.actors.len(), 0, "chain must be unchanged on rejection");
    }

    #[test]
    fn multi_hop_chain_must_narrow_at_each_step() {
        let mut chain = DelegationChain::single(principal("alice", &["read", "write", "admin"]));
        chain.add_actor(actor("subagent-1", &["read", "write"])).unwrap();
        chain.add_actor(actor("subagent-2", &["read"])).unwrap();

        // Cannot re-broaden mid-chain even if still within Principal's scope.
        let result = chain.add_actor(actor("subagent-3", &["read", "write"]));
        assert!(
            result.is_err(),
            "scope monotonic against parent (subagent-2), not Principal"
        );
    }

    #[test]
    fn principal_universal_admits_any_actor() {
        let mut chain = DelegationChain::single(principal("admin", &["*"]));
        assert!(chain.add_actor(actor("any-agent", &["specific-perm"])).is_ok());
    }
}
