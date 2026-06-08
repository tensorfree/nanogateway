//! AuthService — the Auth domain **core**. Behavior over the `IdentityStore` + cache.
//!
//! **Adapter-agnostic by construction.** The service exposes ONE resolution entry,
//! [`resolve`](AuthService::resolve), over an opaque [`AuthKey`]. It never
//! names api-key / OIDC / SPIFFE — an adapter verifies its credential its own way,
//! computes a `AuthKey`, and (for an external assertion) hands over the
//! asserted Identity. **Adding an authenticator changes nothing here** (the F18/F19
//! rule). The service owns the directory reconciliation (directory wins / JIT) and
//! the cache (so its own writes invalidate precisely).

use std::sync::Arc;

use crate::domain::auth::{ExecutionContext, Identity, IdentityId};

use super::cache::{ContextCache, InMemoryCache};
use super::authkey::AuthKey;
use super::store::IdentityStore;

#[derive(Clone)]
pub struct AuthService {
    store: Arc<dyn IdentityStore>,
    /// The service **owns** the resolved-context cache, so its own writes (the
    /// management API) can invalidate precisely. Keyed by the adapter's opaque
    /// `AuthKey`.
    cache: Arc<dyn ContextCache>,
}

impl AuthService {
    /// Build with the default in-memory cache.
    pub fn new(store: Arc<dyn IdentityStore>) -> Self {
        Self::with_cache(store, Arc::new(InMemoryCache::new()))
    }

    /// Build with an explicit cache (the config-selected backend; Redis / multi-layer
    /// later).
    pub fn with_cache(store: Arc<dyn IdentityStore>, cache: Arc<dyn ContextCache>) -> Self {
        Self { store, cache }
    }

    /// **The one generic resolution entry.** An adapter hands over:
    ///   * `cred` — its opaque, hashable credential key (the cache key). For an api
    ///     key it's the key hash; for OIDC the subject. The service never inspects
    ///     the kind.
    ///   * `assertion` — `None` for a **stored** credential (it must already map to a
    ///     user, else not-found); `Some(identity)` for an **external assertion** (the
    ///     adapter cryptographically verified it), which enables first-contact bind /
    ///     JIT-provision.
    ///
    /// Cache-first; on a miss, look the credential up (always fresh, so revocation is
    /// immediate), resolve WHAT from the directory (directory wins), or first-contact
    /// for an unbound assertion. Caches the result. `Ok(None)` is resolve-or-absent;
    /// `Err` is a store failure (the adapter surfaces it as 5xx, never silent anon).
    pub async fn resolve(
        &self,
        cred: AuthKey,
        assertion: Option<Identity>,
    ) -> anyhow::Result<Option<ExecutionContext>> {
        if let Some(ctx) = self.cache.get(&cred) {
            return Ok(Some(ctx));
        }
        let ctx = match self.store.find_user_by_credential(&cred).await? {
            // Known credential → the directory is authoritative for WHAT.
            Some(user) => self.store.find_identity(&user).await?.map(ExecutionContext::of),
            // Unknown credential.
            None => match assertion {
                // Stored credential (api key) not found → no identity (e.g. revoked).
                None => None,
                // External assertion (OIDC) on first contact → bind, directory-wins
                // or JIT.
                Some(asserted) => Some(self.first_contact(cred.clone(), asserted).await?),
            },
        };
        if let Some(ctx) = &ctx {
            self.cache.put(cred, ctx.clone());
        }
        Ok(ctx)
    }

    /// An external assertion whose credential isn't bound yet: link it to an existing
    /// directory user (**directory wins** — the assertion's claimed traits are
    /// ignored) or **JIT-provision** a brand-new one. Then bind the credential so the
    /// next login is a plain lookup.
    async fn first_contact(
        &self,
        cred: AuthKey,
        asserted: Identity,
    ) -> anyhow::Result<ExecutionContext> {
        let ctx = match self.store.find_identity(&asserted.id).await? {
            Some(existing) => ExecutionContext::of(existing),
            None => {
                self.store.provision_identity(&asserted).await?;
                ExecutionContext::of(asserted.clone())
            }
        };
        self.store.bind_credential(&cred, &ctx.identity.id).await?;
        Ok(ctx)
    }

    // ── Management (control plane) ──────────────────────────────────────────────
    // Generic over `AuthKey`, so they're shared by every authenticator's management
    // routes — the service still names no adapter. Both invalidate the cache (the
    // service owns it), so a mutation takes effect immediately.

    /// Bind a credential to a user — **key minting**. The adapter generated the key
    /// and computed its `AuthKey`; the service persists the binding and clears any
    /// stale cache entry for it.
    pub async fn bind_credential(&self, cred: AuthKey, user: &IdentityId) -> anyhow::Result<()> {
        self.store.bind_credential(&cred, user).await?;
        self.cache.invalidate(&cred);
        Ok(())
    }

    /// Remove a credential binding — **revocation**. Unbinds in the store AND
    /// invalidates the cache, so the very next request with that credential fails
    /// (no stale cache hit). This is why the service owns the cache.
    pub async fn revoke_credential(&self, cred: &AuthKey) -> anyhow::Result<()> {
        self.store.unbind_credential(cred).await?;
        self.cache.invalidate(cred);
        Ok(())
    }

    /// Invalidate one credential's cached context — the management API calls this
    /// right after a mutation (revoke a key; later, a membership change resolves to
    /// the affected credentials). Distributed: a Redis watcher fires the same call.
    pub fn invalidate(&self, cred: &AuthKey) {
        self.cache.invalidate(cred);
    }

}

#[cfg(test)]
mod tests {
    //! Tier-1: the service + store + cache as plain async units — **no gateway, no
    //! HTTP**. A test DEFINES its user population by seeding the in-memory store, then
    //! exercises `AuthService` directly. This is the bulk of auth testing.

    use super::*;
    use crate::auth::store::InMemoryStore;
    use crate::domain::auth::{
        AccountType, Authorship, Identity, IdentityId, Scope, TenantId, WorkspaceId,
    };
    use async_trait::async_trait;
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn alice() -> Identity {
        Identity {
            id: IdentityId("alice".into()),
            account_type: AccountType::User,
            tenant: TenantId("acme".into()),
            authorship: Authorship::human_root(),
            memberships: vec![WorkspaceId("platform".into())],
            max_scope: Scope::universal(),
            roles: BTreeSet::from(["engineer".to_string()]),
            attributes: BTreeMap::from([("tier".to_string(), "premium".to_string())]),
        }
    }

    /// A bare identity carrying only WHO — the kind an external assertion (OIDC token)
    /// maps to before the directory fills in WHAT.
    fn who_only(id: &str, tenant: &str) -> Identity {
        Identity {
            id: IdentityId(id.into()),
            account_type: AccountType::User,
            tenant: TenantId(tenant.into()),
            authorship: Authorship::human_root(),
            memberships: vec![],
            max_scope: Scope::universal(),
            roles: BTreeSet::new(),
            attributes: BTreeMap::new(),
        }
    }

    /// A scenario author defines users like this — seed the directory, bind keys.
    fn seeded() -> AuthService {
        let store = InMemoryStore::new();
        store.add_identity(alice());
        store.bind(AuthKey::new("api-key", "sk-alice"), &IdentityId("alice".into()));
        AuthService::new(Arc::new(store))
    }

    #[tokio::test]
    async fn api_key_resolves_to_the_full_identity() {
        let ctx = seeded()
            .resolve(AuthKey::new("api-key", "sk-alice"), None)
            .await
            .unwrap()
            .expect("alice resolves");
        let id = ctx.identity();
        assert_eq!(id.id.0, "alice");
        assert_eq!(id.tenant.0, "acme");
        assert!(id.roles.contains("engineer"));
        assert_eq!(id.attributes.get("tier").map(String::as_str), Some("premium"));
        assert_eq!(id.memberships, vec![WorkspaceId("platform".into())]);
    }

    #[tokio::test]
    async fn an_unknown_api_key_resolves_to_nothing() {
        // Stored credential (assertion = None), not found → None.
        assert!(seeded()
            .resolve(AuthKey::new("api-key", "sk-bogus"), None)
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn a_credential_bound_to_a_missing_identity_resolves_to_nothing() {
        let store = InMemoryStore::new();
        store.bind(AuthKey::new("api-key", "sk-ghost"), &IdentityId("ghost".into()));
        let svc = AuthService::new(Arc::new(store));
        assert!(svc
            .resolve(AuthKey::new("api-key", "sk-ghost"), None)
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn assertion_for_existing_user_lets_the_directory_override_claims() {
        // alice is in the directory with rich WHAT; the assertion carries only WHO.
        // The directory wins.
        let resolved = seeded()
            .resolve(AuthKey::new("oidc", "alice"), Some(who_only("alice", "acme")))
            .await
            .unwrap()
            .expect("resolves");
        let id = resolved.identity();
        assert!(id.roles.contains("engineer"), "roles from the directory, not the bare assertion");
        assert_eq!(id.attributes.get("tier").map(String::as_str), Some("premium"));
        assert_eq!(id.memberships, vec![WorkspaceId("platform".into())]);
    }

    #[tokio::test]
    async fn assertion_for_unknown_user_is_jit_provisioned_and_then_persists() {
        let svc = AuthService::new(Arc::new(InMemoryStore::new())); // empty directory
        let mut carol = who_only("carol", "acme");
        carol.roles = BTreeSet::from(["contractor".to_string()]);

        // First contact: not in the directory → provisioned + credential bound.
        let first = svc
            .resolve(AuthKey::new("oidc", "carol"), Some(carol))
            .await
            .unwrap()
            .expect("provisioned");
        assert!(first.identity().roles.contains("contractor"));

        // Re-login with a BARE assertion: the credential is now bound, so it's a plain
        // lookup → the provisioned WHAT persists (directory authoritative).
        let second = svc
            .resolve(AuthKey::new("oidc", "carol"), Some(who_only("carol", "acme")))
            .await
            .unwrap()
            .expect("resolves");
        assert!(second.identity().roles.contains("contractor"), "JIT-provisioned WHAT persisted");
    }

    // ── Caching ───────────────────────────────────────────────────────────────

    /// A store wrapper that counts `find_identity` calls — proves a cache hit serves
    /// WITHOUT a store round-trip (the whole point of the cache).
    struct CountingStore {
        inner: InMemoryStore,
        identity_lookups: AtomicUsize,
    }
    impl CountingStore {
        fn new(inner: InMemoryStore) -> Self {
            Self { inner, identity_lookups: AtomicUsize::new(0) }
        }
        fn lookups(&self) -> usize {
            self.identity_lookups.load(Ordering::SeqCst)
        }
    }
    #[async_trait]
    impl IdentityStore for CountingStore {
        async fn find_identity(&self, user: &IdentityId) -> StoreResult<Option<Identity>> {
            self.identity_lookups.fetch_add(1, Ordering::SeqCst);
            self.inner.find_identity(user).await
        }
        async fn find_user_by_credential(&self, c: &AuthKey) -> StoreResult<Option<IdentityId>> {
            self.inner.find_user_by_credential(c).await
        }
        async fn provision_identity(&self, identity: &Identity) -> StoreResult<()> {
            self.inner.provision_identity(identity).await
        }
        async fn bind_credential(&self, c: &AuthKey, user: &IdentityId) -> StoreResult<()> {
            self.inner.bind_credential(c, user).await
        }
        async fn unbind_credential(&self, c: &AuthKey) -> StoreResult<()> {
            self.inner.unbind_credential(c).await
        }
    }

    use crate::auth::store::StoreResult;

    fn counting_seeded() -> (Arc<CountingStore>, AuthService) {
        let inner = InMemoryStore::new();
        inner.add_identity(alice());
        inner.bind(AuthKey::new("api-key", "sk-alice"), &IdentityId("alice".into()));
        let store = Arc::new(CountingStore::new(inner));
        let svc = AuthService::new(store.clone());
        (store, svc)
    }

    #[tokio::test]
    async fn a_cache_hit_avoids_the_store() {
        let (store, svc) = counting_seeded();
        let cred = AuthKey::new("api-key", "sk-alice");
        svc.resolve(cred.clone(), None).await.unwrap().unwrap(); // miss → store
        svc.resolve(cred.clone(), None).await.unwrap().unwrap(); // hit → no store
        svc.resolve(cred, None).await.unwrap().unwrap(); //          hit → no store
        assert_eq!(store.lookups(), 1, "the directory was read once; the rest were cache hits");
    }

    #[tokio::test]
    async fn invalidate_forces_a_fresh_read() {
        let (store, svc) = counting_seeded();
        let cred = AuthKey::new("api-key", "sk-alice");
        svc.resolve(cred.clone(), None).await.unwrap().unwrap();
        svc.resolve(cred.clone(), None).await.unwrap().unwrap();
        assert_eq!(store.lookups(), 1, "second call was a cache hit");

        // The management API mutates the directory, then invalidates the credential —
        // the service owns the cache, so the next resolve reflects the change.
        svc.invalidate(&cred);
        svc.resolve(cred, None).await.unwrap().unwrap();
        assert_eq!(store.lookups(), 2, "invalidation forced a fresh directory read");
    }

    #[tokio::test]
    async fn bind_then_revoke_round_trip() {
        // Mint (bind) a fresh credential for an existing user, authenticate with it,
        // then revoke — and the very next resolve fails (no stale cache hit). The
        // management ops are tested in-process, no HTTP.
        let store = InMemoryStore::new();
        store.add_identity(alice());
        let svc = AuthService::new(Arc::new(store));
        let cred = AuthKey::new("api-key", "sk-fresh");

        svc.bind_credential(cred.clone(), &IdentityId("alice".into())).await.unwrap();
        let ctx = svc.resolve(cred.clone(), None).await.unwrap();
        assert!(ctx.is_some(), "the minted credential authenticates");

        svc.revoke_credential(&cred).await.unwrap();
        let after = svc.resolve(cred, None).await.unwrap();
        assert!(after.is_none(), "the revoked credential fails immediately (cache invalidated)");
    }
}
