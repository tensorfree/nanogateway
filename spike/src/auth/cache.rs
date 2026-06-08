//! ContextCache — the resolved-auth-context cache, behind a port, **built from config**.
//!
//! Resolving a credential to an `ExecutionContext` means a **store round-trip**
//! (Postgres in prod) to aggregate the user's memberships/roles/attributes — too
//! expensive per request. The Auth service caches the result, keyed by the adapter's
//! opaque [`AuthKey`] (so the service never branches on credential type).
//!
//! **The Auth service owns the cache because it owns the writes** — single writer →
//! precise invalidation. The management API mutates, then `invalidate(cred)`; the
//! next resolve reloads. The cache is **selected from config** like every other
//! backend (`[auth.cache] kind = "memory"`): `memory` now; a `redis` kind (with a
//! pub/sub watcher firing the same `invalidate`) or a multi-layer L1+L2 composite is
//! a later impl behind this same trait.

use std::collections::HashMap;
use std::sync::Mutex;

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

use crate::domain::auth::ExecutionContext;

use super::authkey::AuthKey;

/// A cache of `AuthKey → ExecutionContext`. A real backend (Redis, or a
/// multi-layer composite) implements the same trait; the service depends only on this.
pub trait ContextCache: Send + Sync {
    fn get(&self, cred: &AuthKey) -> Option<ExecutionContext>;
    fn put(&self, cred: AuthKey, ctx: ExecutionContext);
    /// Drop one credential's entry — the management API calls this after a mutation
    /// (e.g. revoking a key).
    fn invalidate(&self, cred: &AuthKey);
    /// Drop everything — a coarse reset (e.g. a directory-wide change; a precise
    /// per-user reverse index is a later refinement).
    fn clear(&self);
}

/// `[auth.cache]` config — selects the backend, like `[plugins.recorder.backend]`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheConfig {
    #[serde(default = "default_cache_kind")]
    pub kind: String,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self { kind: default_cache_kind() }
    }
}

fn default_cache_kind() -> String {
    "memory".to_string()
}

/// Build the configured cache backend. `memory` today; `redis` / multi-layer later.
pub fn build(cfg: &CacheConfig) -> Result<Box<dyn ContextCache>> {
    match cfg.kind.as_str() {
        "memory" => Ok(Box::new(InMemoryCache::new())),
        other => bail!("auth cache: unknown kind '{other}' (known: memory)"),
    }
}

/// The in-memory, single-process cache. The default/local backend (and a fine L1 in
/// production, fronting a distributed L2).
#[derive(Default)]
pub struct InMemoryCache {
    map: Mutex<HashMap<AuthKey, ExecutionContext>>,
}

impl InMemoryCache {
    pub fn new() -> Self {
        Self::default()
    }
}

impl ContextCache for InMemoryCache {
    fn get(&self, cred: &AuthKey) -> Option<ExecutionContext> {
        self.map.lock().unwrap_or_else(|p| p.into_inner()).get(cred).cloned()
    }
    fn put(&self, cred: AuthKey, ctx: ExecutionContext) {
        self.map.lock().unwrap_or_else(|p| p.into_inner()).insert(cred, ctx);
    }
    fn invalidate(&self, cred: &AuthKey) {
        self.map.lock().unwrap_or_else(|p| p.into_inner()).remove(cred);
    }
    fn clear(&self) {
        self.map.lock().unwrap_or_else(|p| p.into_inner()).clear();
    }
}
