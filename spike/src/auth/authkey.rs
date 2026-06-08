//! AuthKey — the adapter-agnostic, **hashable** handle a credential resolves to.
//!
//! The encapsulation seam between authenticator adapters and the Auth service. The
//! service **caches by and looks up by** an `AuthKey` and never branches on its
//! kind — so it has ONE generic `resolve`, and **adding an adapter changes nothing
//! in the core** (the F18/F19 rule: the core names no plugin).
//!
//! `AuthKey` enumerates **no** kind — it's just `{ kind, id }`. Each credential type
//! (`ApiKey`, `OidcToken`, … — owned by its adapter) implements [`AuthCredential`]
//! to produce its own `AuthKey`. So the *adapter* owns its kind string and how it
//! derives the id; the core just hashes/compares the result. (Named `AuthKey`, not
//! `CredentialKey`, to stay distinct from the future *credentials plugin* — that
//! one holds the upstream provider key, a different concept.)

/// `(kind, id)` — hashable, so it directly indexes the service cache and the store's
/// credentials table.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AuthKey {
    /// The credential KIND — each adapter owns its own string. Opaque to the core.
    pub kind: String,
    /// The opaque identifier within that kind (a raw key, a hash, a subject); the
    /// core never interprets it.
    pub id: String,
}

impl AuthKey {
    pub fn new(kind: impl Into<String>, id: impl Into<String>) -> Self {
        Self { kind: kind.into(), id: id.into() }
    }
}

/// The **cacheable interface** every credential type implements: produce the
/// `AuthKey` the service caches by. Both `ApiKey` and `OidcToken` (each in their
/// own adapter) implement this — "and that's all." The service depends on the
/// `AuthKey` they yield, never on the concrete credential.
pub trait AuthCredential {
    fn auth_key(&self) -> AuthKey;
}
