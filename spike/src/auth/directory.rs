//! The user **directory** — the config-facing shape of `[users]`, and how it seeds
//! the in-memory store.
//!
//! This is the surface a **scenario author uses to DEFINE a population of users**
//! (alice/bob/carol + memberships, roles, attributes) plus the credentials that
//! authenticate as them — so a test reads as "here is my directory, now exercise
//! it." It's the Tier-2 (config) seed path; Tier-1 tests seed `InMemoryStore`
//! programmatically. A real deployment's directory lives in the Postgres store.
//!
//! **Credentials are generic** (`kind → [id]`), so the directory enumerates no
//! adapter: `api-key = ["sk-alice"]` binds an `AuthKey { kind: "api-key", id:
//! "sk-alice" }`, and the api-key adapter resolves the same `AuthKey` at runtime.
//! Adding a credential kind needs no change here. (The id is the raw material today;
//! an adapter-owned transform like hashing is a noted refinement — it would route
//! both the seed and the resolve through the adapter's credential type.)

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::domain::auth::{
    AccountType, Authorship, Identity, IdentityId, Scope, TenantId, WorkspaceId,
};

use super::authkey::AuthKey;
use super::store::InMemoryStore;

/// One `[users.<id>]` entry — a user's full auth context plus the credentials that
/// authenticate as them. The `<id>` table key is the identity id.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UserSpec {
    pub tenant: String,
    #[serde(default)]
    pub account_type: Option<AccountType>,
    #[serde(default)]
    pub roles: BTreeSet<String>,
    /// Workspace memberships (the WHO/WHAT the directory is authoritative for).
    #[serde(default)]
    pub workspaces: Vec<String>,
    /// Open metadata bag (`tier`, `team`, …) — policy keys on it.
    #[serde(default)]
    pub attributes: BTreeMap<String, String>,
    /// Credentials that authenticate as this user, **keyed by kind** (`api-key`,
    /// `oidc`, …). Generic: the directory names no adapter; each kind's adapter
    /// resolves the matching `AuthKey`. One user, many credentials of many kinds.
    #[serde(default)]
    pub credentials: BTreeMap<String, Vec<String>>,
}

impl UserSpec {
    fn to_identity(&self, id: &str) -> Identity {
        Identity {
            id: IdentityId(id.to_string()),
            account_type: self.account_type.unwrap_or(AccountType::User),
            tenant: TenantId(self.tenant.clone()),
            // Fixture: directory users are roots. A real store carries the true
            // authorship chain; `max_scope` universal (slice doesn't gate on scope).
            authorship: Authorship::human_root(),
            // Workspace memberships are **named, nested** nodes. A `/`-path
            // (`engineering/platform`) expands to its ancestors, so a member of a
            // child is also a member of every parent — that's how a policy on a
            // parent applies to descendants (auth.md subtree semantics) with the
            // spike's flat membership list + exact matching.
            memberships: expand_memberships(&self.workspaces),
            max_scope: Scope::universal(),
            roles: self.roles.clone(),
            attributes: self.attributes.clone(),
        }
    }
}

/// Expand `/`-nested workspace paths into the full ancestor set: `engineering/platform`
/// → `[engineering, engineering/platform]`. Deduped, order-preserving. Each segment is
/// a **named** node; the path is the **nesting**. A flat node like `prod` is just itself.
fn expand_memberships(workspaces: &[String]) -> Vec<WorkspaceId> {
    let mut out: Vec<WorkspaceId> = Vec::new();
    for w in workspaces {
        let mut prefix = String::new();
        for seg in w.split('/').filter(|s| !s.is_empty()) {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(seg);
            let node = WorkspaceId(prefix.clone());
            if !out.contains(&node) {
                out.push(node);
            }
        }
    }
    out
}

/// Build an in-memory directory from `[users]`: each entry becomes an identity (the
/// directory) plus its credential bindings (`AuthKey { kind, id } → user`). The
/// single seed path the gateway's composition root uses to populate the shared store.
pub fn seed_in_memory(users: &BTreeMap<String, UserSpec>) -> InMemoryStore {
    let store = InMemoryStore::new();
    for (id, spec) in users {
        let user = IdentityId(id.clone());
        store.add_identity(spec.to_identity(id));
        for (kind, ids) in &spec.credentials {
            for cred_id in ids {
                store.bind(AuthKey::new(kind.clone(), cred_id.clone()), &user);
            }
        }
    }
    store
}
