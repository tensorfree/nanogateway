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

use crate::domain::names::{Hostname, RoutePath};
use crate::domain::provider::{MountsRoutes, Provider, RouteMount};
use crate::domain::targets::{ProviderId, Upstream};
use crate::domain::transport::Transport;

pub mod anthropic;
pub mod github;
pub mod openai;

/// The key a provider registers under — the `[providers.<key>]` table name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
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

/// A provider mount in config — keyed by name in a `[providers.<name>]` table.
/// An empty body means "this provider, all defaults"; add a key to override
/// (FINDING F30). One uniform syntax for both:
///
/// ```toml
/// [providers.anthropic]                      # public Anthropic, all defaults
///
/// [providers.anthropic]                      # …or re-host it in place:
/// base_url = "https://vllm.internal/v1"      # SDK base_url unchanged — transparent
/// ```
///
/// The mount carries only operational overrides; the provider's vendor facts
/// (transport, hostname, wire format, catalog, SDK paths) live in code, selected
/// by the table key.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProviderMount {
    /// Re-host this provider (corporate proxy, PrivateLink, vLLM, CI mock).
    /// `None` → the vendor's public default host.
    #[serde(default)]
    pub base_url: Option<crate::domain::names::Hostname>,
    /// **Per-provider plugin config** — `[providers.<name>.plugins.<plugin>]`.
    /// Exactly the shape of the top-level `[plugins.<plugin>]` map, but scoped to
    /// *this* provider's routes (`/v1/proxy/<name>/…`). A plugin reads its slice
    /// here to attach to this provider only; the same plugin reading the global
    /// `[plugins.<plugin>]` attaches everywhere. **The mount names no plugin** —
    /// it is a generic, opaque map, so adding a per-provider plugin never edits
    /// this struct. This is the attach point Models and Deployments reuse.
    #[serde(default)]
    pub plugins: std::collections::HashMap<crate::domain::names::PluginName, serde_yaml::Value>,
}

impl ProviderMount {
    /// Mount with the vendor's public defaults (the common case).
    pub fn defaults() -> Self {
        Self::default()
    }

}

/// The set of mounted providers — `[providers.<name>]` tables in config. A named
/// type, not a bare map: callers build it with [`ProviderMounts::defaults`] or
/// [`ProviderMounts::from`], never by spelling out a collection.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProviderMounts(std::collections::BTreeMap<ProviderKey, ProviderMount>);

impl ProviderMounts {
    /// Mount these providers, all with vendor defaults.
    pub fn defaults<'a>(names: impl IntoIterator<Item = &'a str>) -> Self {
        names
            .into_iter()
            .map(|n| (ProviderKey(n.to_string()), ProviderMount::defaults()))
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The mounted provider keys (each projects `/v1/proxy/<key>/…`).
    pub fn keys(&self) -> impl Iterator<Item = &ProviderKey> {
        self.0.keys()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&ProviderKey, &ProviderMount)> {
        self.0.iter()
    }

}

impl FromIterator<(ProviderKey, ProviderMount)> for ProviderMounts {
    fn from_iter<I: IntoIterator<Item = (ProviderKey, ProviderMount)>>(it: I) -> Self {
        Self(it.into_iter().collect())
    }
}

/// Literal construction: `ProviderMounts::from([("anthropic", ProviderMount::default())])`.
impl<const N: usize> From<[(&str, ProviderMount); N]> for ProviderMounts {
    fn from(entries: [(&str, ProviderMount); N]) -> Self {
        entries
            .into_iter()
            .map(|(name, mount)| (ProviderKey(name.to_string()), mount))
            .collect()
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

    /// Factory: build the provider a [`ProviderMount`] references, applying its
    /// `base_url` override (F30) if set. The override is a transparent wrapper —
    /// the provider crate never knows it was re-hosted; only `hostname()` differs.
    pub fn build_mount(&self, key: &ProviderKey, mount: &ProviderMount) -> Result<Box<dyn Provider>> {
        let provider = self.build(key)?;
        Ok(match &mount.base_url {
            Some(host) => Box::new(HostOverride { inner: provider, host: host.clone() }),
            None => provider,
        })
    }
}

/// A provider with its host overridden (F30). Delegates everything to `inner`
/// except `hostname()`, so a config `base_url` takes effect without the provider
/// crate participating.
struct HostOverride {
    inner: Box<dyn Provider>,
    host: Hostname,
}

impl MountsRoutes for HostOverride {
    fn routes(&self) -> Vec<RouteMount> {
        self.inner.routes()
    }
}

impl Provider for HostOverride {
    fn id(&self) -> &ProviderId {
        self.inner.id()
    }
    fn transport(&self) -> Transport {
        self.inner.transport()
    }
    fn hostname(&self) -> &Hostname {
        &self.host
    }
}

/// Resolves an inbound route → the upstream to relay to: which mounted provider
/// serves the path, its host, and the SDK-native path (the `/v1/proxy/<name>`
/// prefix stripped). Built from the mounted providers and injected as a service
/// the `relay` plugin reads — so route→upstream is data the plugin looks up, not
/// logic the core knows.
pub struct ProviderResolver {
    providers: Vec<Box<dyn Provider>>,
}

impl ProviderResolver {
    /// Build the resolver from config — each mount becomes a fully-formed
    /// Provider (override applied), exactly as the gateway serves it.
    pub fn from_mounts(mounts: &ProviderMounts) -> Result<Self> {
        let reg = registry();
        let providers = mounts.iter().map(|(k, m)| reg.build_mount(k, m)).collect::<Result<_>>()?;
        Ok(Self { providers })
    }

    /// The upstream for a route, or `None` if **no provider owns the prefix**
    /// (the only 404 the gateway itself produces — an unknown sub-path under a
    /// KNOWN provider still resolves and forwards). The upstream path is the
    /// request path with the `/v1/proxy/{id}` prefix stripped; the inbound Wire
    /// Format is the provider's modeled lookup for that path (`None` → forward
    /// unmodeled, no extraction).
    pub fn resolve(&self, route: &RoutePath) -> Option<Upstream> {
        let provider = self.providers.iter().find(|p| p.routes().iter().any(|m| m.serves(route)))?;
        let route_mount = provider.routes().into_iter().find(|m| m.serves(route))?;
        let path = strip_proxy_prefix(route, provider.id().0.as_str());
        let wire_format = provider.wire_format(&path);
        Some(Upstream {
            provider: provider.id().clone(),
            host: provider.hostname().clone(),
            path,
            wire_format,
            traffic_kind: route_mount.traffic_kind,
        })
    }

    /// Resolve a provider BY NAME (not by inbound route) → its canonical `Upstream`. This is
    /// how a fallback target named `openai` becomes a concrete dial (`api.openai.com` +
    /// `/v1/chat/completions` + its wire format) without an inbound path. `None` if no such
    /// provider is mounted, or it models nothing (a byte-blind passthrough has no canonical path).
    pub fn resolve_provider(&self, provider: &str) -> Option<Upstream> {
        let p = self.providers.iter().find(|p| p.id().0 == provider)?;
        let path = p.canonical_path()?;
        let wire_format = p.wire_format(&path);
        let traffic_kind = p.routes().first().map(|m| m.traffic_kind)?;
        Some(Upstream {
            provider: p.id().clone(),
            host: p.hostname().clone(),
            path,
            wire_format,
            traffic_kind,
        })
    }
}

/// `/v1/proxy/anthropic/v1/messages` + provider `anthropic` → `/v1/messages`.
/// Anchored on the path-SEGMENT boundary: the stripped remainder must be empty or
/// start with `/`, so `/v1/proxy/anthropic-eu/...` is never mis-stripped to
/// `-eu/...` by the `anthropic` prefix. (Today's matching is exact, so this is
/// belt-and-suspenders — but the strip must not be able to disagree with it.)
fn strip_proxy_prefix(path: &RoutePath, provider: &str) -> RoutePath {
    let prefix = format!("/v1/proxy/{provider}");
    match path.as_str().strip_prefix(&prefix) {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => RoutePath::new(rest),
        _ => RoutePath::new(path.as_str()),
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
