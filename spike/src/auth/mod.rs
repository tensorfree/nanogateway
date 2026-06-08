//! Auth — the Auth service subsystem (ports & adapters).
//!
//! `AuthService` (the domain **core**) over an `IdentityStore` (the persistence
//! **port**) and a `ContextCache` (the cache **port**, built from config);
//! `InMemoryStore` is the test/local backend and the seed surface scenarios use to
//! DEFINE a user population. Authenticator plugins (`apikey`, `idp`) and the
//! management routes share one `AuthService` via the `Services` registry, handing it
//! an opaque [`AuthKey`] (the cacheable interface their credential types implement).
//! Postgres/Redis backends slot in later behind the same ports.
//!
//! See `AUTH-SERVICE-PLAN.md` for the full design + build order.

pub mod authkey;
pub mod authz;
pub mod cache;
pub mod directory;
pub mod service;
pub mod store;

use serde::{Deserialize, Serialize};

pub use authkey::{AuthCredential, AuthKey};
pub use authz::{authz_target, AuthzEngine, AuthzTarget, Decision, RequestFacts, RuleConfig};
pub use cache::{CacheConfig, ContextCache, InMemoryCache};
pub use directory::{seed_in_memory, UserSpec};
pub use service::AuthService;
pub use store::{IdentityStore, InMemoryStore, StoreResult};

/// `[authz]` config — the gateway's authorization policy: a flat list of rules that
/// guard **both** planes (data-plane `Llm` targets, control-plane `Management`
/// targets). Built into the shared `AuthzEngine` by the composition root, like
/// `[users]` builds the directory.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AuthzConfig {
    #[serde(default)]
    pub rules: Vec<RuleConfig>,
}

/// `[auth]` config — the Auth subsystem's own settings (cache backend today; store
/// backend, IdP anchors later). Selected from config like every other backend.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AuthConfig {
    #[serde(default)]
    pub cache: CacheConfig,
}

/// Parse an `Authorization: Bearer <token>` header value → the token. The scheme is
/// **case-insensitive** (RFC 7235 §2.1) and the token is trimmed. `None` if the
/// value isn't a Bearer credential. Shared by every adapter that reads a bearer
/// credential (api-key fallback, IdP) so they parse it identically.
pub fn parse_bearer(value: &str) -> Option<&str> {
    match value.get(..7) {
        Some(scheme) if scheme.eq_ignore_ascii_case("bearer ") => Some(value[7..].trim()),
        _ => None,
    }
}
