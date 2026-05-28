//! Provider registry — **vendor identity is CODE, not config.**
//!
//! FINDING F13: a customer must NOT have to know how Anthropic works. A
//! Provider's transport, hostname, wire format, and model catalog are *facts
//! about the vendor* — they belong in code, owned by the provider itself, never
//! re-specified in a gateway config. Config says only WHICH provider and WHERE:
//!
//! ```toml
//! [[providers]]
//! use = "anthropic"   # a known provider, defined in code
//! at  = "/v1/llm"     # where to mount it
//! ```
//!
//! Before F13, config carried `transport: http-sse`, `hostname:`, per-deployment
//! `wire_format:` — forcing the operator to re-state the vendor's protocol. That
//! is knowledge the code already has and the operator should never type.
//!
//! FINDING F14: each provider is an **orthogonal, additive unit** — in the real
//! nanogateway, its own crate (`nanogateway-provider-anthropic`). Adding OpenAI
//! is adding a crate that registers itself; the core never changes; config just
//! references it by key. Here each vendor is a module under `providers/` (a
//! crate stand-in), and the composition root [`registry`] lists them — the one
//! place that, across real crates, becomes `inventory`-style self-registration.

use std::collections::HashMap;

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};

use crate::domain::provider::Provider;

pub mod anthropic;
pub mod github;
pub mod openai;

/// The key a provider registers under — what config references via `use = "…"`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProviderKey(pub String);

impl ProviderKey {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ProviderKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// A provider crate's constructor: build the fully-formed `Provider` with ALL
/// vendor facts baked in — transport, hostname, wire format, model catalog, AND
/// its SDK-native paths. Config supplies nothing but the key (F13/F17): the
/// provider's surface is `/v1/proxy/{key}/{its-sdk-paths}`, so the operator's
/// only choice is *which* provider, never *where* or *how*.
pub type ProviderBuilder = fn() -> Box<dyn Provider>;

/// Maps a known provider key → its builder. Built once at boot (cheap) from the
/// composition root.
#[derive(Default)]
pub struct ProviderRegistry {
    builders: HashMap<ProviderKey, ProviderBuilder>,
}

impl ProviderRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// A provider crate calls this from its `register()` to make itself
    /// available to config. New crate → new `register` call in [`registry`].
    pub fn register(&mut self, key: &str, builder: ProviderBuilder) {
        self.builders.insert(ProviderKey(key.to_string()), builder);
    }

    /// Build the provider config references by key. Fails — by NAME, listing
    /// what IS known — if config names a provider no crate registered. (You
    /// can't use what isn't linked in.)
    pub fn build(&self, key: &ProviderKey) -> Result<Box<dyn Provider>> {
        let builder = self.builders.get(key).ok_or_else(|| {
            let mut known: Vec<&str> = self.builders.keys().map(|k| k.as_str()).collect();
            known.sort();
            anyhow!(
                "config names unknown provider '{}' — no such provider crate is registered. \
                 Known providers: {:?}",
                key,
                known
            )
        })?;
        Ok(builder())
    }
}

/// A provider module self-registers by submitting one of these (FINDING F18).
/// There is NO central list: the registry is assembled from every submission at
/// link time. Adding a provider = a new file with a `submit!` — nothing else,
/// nowhere else, ever.
pub struct ProviderRegistrar(pub fn(&mut ProviderRegistry));
inventory::collect!(ProviderRegistrar);

/// Assemble the registry from all link-time self-registrations. The core holds
/// no list of providers; this just folds the submissions together.
pub fn registry() -> ProviderRegistry {
    let mut r = ProviderRegistry::new();
    for registrar in inventory::iter::<ProviderRegistrar> {
        (registrar.0)(&mut r);
    }
    r
}
