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

impl AccountType {
    /// The stable wire/policy string (matches the `snake_case` serde form). One
    /// definition so the CEL value and the config form can't drift apart.
    pub fn as_str(&self) -> &'static str {
        match self {
            AccountType::User => "user",
            AccountType::ServiceAccount => "service_account",
            AccountType::Agent => "agent",
        }
    }
}

/// A capability scope — what the holder is allowed to do.
///
/// Per `competition/identity-authz.md` → RFC 8693 attenuation: authority shrinks
/// monotonically along the chain. Each Actor's scope must be a *subset* of its
/// Principal's scope. Enforced at runtime by [`DelegationChain::add_actor`], which
/// returns `Err` on any attempt to amplify (see its unit tests).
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
    /// The **open attribute bag** (auth.md → Identity "Attributes"): typed metadata
    /// that isn't membership — `tier`, `team`, `locale`, contractor flag, anything
    /// relevant to policy. Like `roles`, it's produced by the configured auth plugin
    /// and read by policy (`authorize` CEL keys on `identity.attributes[...]`).
    #[serde(default)]
    pub attributes: std::collections::BTreeMap<String, String>,
}

/// The **resolved, cacheable per-call auth context** — the combination of a
/// principal Identity and its resolved memberships/roles/attributes. This is what
/// an authenticator resolves a credential *to*, what the Auth service **caches**
/// (keyed by user, so a directory change invalidates exactly one entry), and the
/// unit the gateway carries for a call.
///
/// Today `Identity` already aggregates WHO (id/tenant) + WHAT (memberships/roles/
/// attributes), so an `ExecutionContext` holds one `Identity`. It is the **named
/// seam** the model grows into: the [delegation chain](#) (principal + actors) and
/// expanded Workspace-node data will live here, so callers depend on
/// `ExecutionContext`, not a bare `Identity`. Keeping the type now means that
/// growth doesn't ripple through every signature.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutionContext {
    pub identity: Identity,
}

impl ExecutionContext {
    pub fn of(identity: Identity) -> Self {
        Self { identity }
    }

    /// The authority-anchoring principal (today the sole Identity; later the
    /// delegation chain's Principal per commitment #4).
    pub fn identity(&self) -> &Identity {
        &self.identity
    }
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
