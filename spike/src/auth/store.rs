//! IdentityStore — the driven **persistence port** for the Auth service.
//!
//! The Auth core depends on THIS trait; a backend implements it. `InMemoryStore` is
//! the test/local backend — and the **seed surface** scenarios use to DEFINE a user
//! population. A `PostgresStore` (sqlx) is a later backend behind the same port. The
//! port is **persistence-ignorant**: only domain types + a domain `Result` cross it,
//! never a driver/SQL type. `#[async_trait]` because the service holds
//! `Arc<dyn IdentityStore>` (native async-in-trait isn't dyn-compatible).
//!
//! Credentials are **generic**: one `find_user_by_credential` / `bind_credential`
//! keyed by an opaque [`AuthKey`], NOT a method per credential type. Adding an
//! authenticator (api-key, OIDC, SPIFFE, …) adds no method here — it's a row in the
//! credentials table, the Kratos shape.

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;

use crate::domain::auth::{Identity, IdentityId};

use super::authkey::AuthKey;

/// A store failure. Domain-level on purpose — a real backend maps its driver error
/// into this, never leaks `sqlx::Error` (or any concrete type) through the port.
pub type StoreResult<T> = anyhow::Result<T>;

#[async_trait]
pub trait IdentityStore: Send + Sync {
    /// The full Identity for a user — WHAT (memberships/roles/attributes). The store
    /// is **authoritative** for this, overriding anything a credential claimed.
    async fn find_identity(&self, user: &IdentityId) -> StoreResult<Option<Identity>>;

    /// The user a verified credential maps to — credential → WHO. **Generic** over
    /// credential kind: a new authenticator adds no method (it's a lookup by
    /// `(kind, id)`, not a per-type call).
    async fn find_user_by_credential(&self, cred: &AuthKey) -> StoreResult<Option<IdentityId>>;

    /// Persist a new identity — **JIT provisioning** (first contact for a user the
    /// directory hasn't seen). Idempotent by id.
    async fn provision_identity(&self, identity: &Identity) -> StoreResult<()>;

    /// Bind a credential to a user — key minting, or linking an external assertion
    /// (OIDC first contact) to an existing/new identity.
    async fn bind_credential(&self, cred: &AuthKey, user: &IdentityId) -> StoreResult<()>;

    /// Remove a credential binding — key **revocation**. After this the credential
    /// resolves to nothing. Idempotent (revoking an absent credential is fine).
    async fn unbind_credential(&self, cred: &AuthKey) -> StoreResult<()>;
}

/// The in-memory backend: the test/local store, and the seed surface a scenario's
/// `[users]` block (or a Tier-1 test) populates. Identities (the directory) and
/// credential bindings are separate tables — one user can have many credentials.
#[derive(Default)]
pub struct InMemoryStore {
    identities: Mutex<HashMap<IdentityId, Identity>>,
    credentials: Mutex<HashMap<AuthKey, IdentityId>>,
}

impl InMemoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Seed an identity into the directory. The single seed path both Tier-1 tests
    /// and the scenario `[users]` loader go through.
    pub fn add_identity(&self, identity: Identity) {
        self.identities.lock().unwrap_or_else(|p| p.into_inner()).insert(identity.id.clone(), identity);
    }

    /// Seed a credential → user binding (sync convenience for tests + the directory
    /// loader). The async `bind_credential` is the runtime path (JIT / minting).
    pub fn bind(&self, cred: AuthKey, user: &IdentityId) {
        self.credentials.lock().unwrap_or_else(|p| p.into_inner()).insert(cred, user.clone());
    }
}

#[async_trait]
impl IdentityStore for InMemoryStore {
    async fn find_identity(&self, user: &IdentityId) -> StoreResult<Option<Identity>> {
        Ok(self.identities.lock().unwrap_or_else(|p| p.into_inner()).get(user).cloned())
    }

    async fn find_user_by_credential(&self, cred: &AuthKey) -> StoreResult<Option<IdentityId>> {
        Ok(self.credentials.lock().unwrap_or_else(|p| p.into_inner()).get(cred).cloned())
    }

    async fn provision_identity(&self, identity: &Identity) -> StoreResult<()> {
        self.identities.lock().unwrap_or_else(|p| p.into_inner()).insert(identity.id.clone(), identity.clone());
        Ok(())
    }

    async fn bind_credential(&self, cred: &AuthKey, user: &IdentityId) -> StoreResult<()> {
        self.credentials.lock().unwrap_or_else(|p| p.into_inner()).insert(cred.clone(), user.clone());
        Ok(())
    }

    async fn unbind_credential(&self, cred: &AuthKey) -> StoreResult<()> {
        self.credentials.lock().unwrap_or_else(|p| p.into_inner()).remove(cred);
        Ok(())
    }
}
