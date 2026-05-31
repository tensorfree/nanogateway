//! Layers — concrete plugin Layers, one per file.
//!
//! Per behavior.md + properties.md → Additivity / Pluggability: each Layer is
//! a small file. Adding a new feature = new file here + an entry in
//! `instantiate()`. **No edits to existing files** is the test of additivity.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use serde::de::DeserializeOwned;

use crate::domain::names::LayerName;
use crate::core::runtime::layer::Layer;
use crate::core::runtime::services::{Persistent, Services};

pub mod audit;
pub mod auth;
pub mod auth_resolve;
pub mod authorize;
pub mod budget;
pub mod cross_session;
pub mod dispatch_llm;
pub mod dispatch_mcp;
pub mod extract_usage;
pub mod pricing;
pub mod rate_limit;
pub mod risk_gate;
pub mod risk_score;
pub mod routing;
pub mod scope_resolve;
pub mod translation;
pub mod recorder;
pub mod relay;
pub mod resolve;

/// Runtime dependencies a Layer may need. Bundled into a single struct so
/// instantiation stays string-keyed but Layers that need state get it via a
/// typed handle.
///
/// Per-plugin config lives in `plugins`; each Layer calls
/// `deps.plugin_config::<MyLayerConfig>("my-layer")` to read its slice with
/// type safety. Layers that don't need config ignore the field.
/// Runtime dependencies a Layer may need — but the core names NONE of them
/// (FINDING F19). Shared services (session registry, cassette store, …) live in
/// the typed `services` registry; a plugin fetches what it needs by type. Only
/// generic, plugin-agnostic things appear as fields here.
#[derive(Clone)]
pub struct LayerDeps {
    /// Type-keyed shared services, **rebuilt per generation** (resolver, mounts).
    /// The composition root inserts the concrete ones; plugins fetch via
    /// `deps.services.require::<T>()`.
    pub services: Services,
    /// Type-keyed **persistent** services that survive a config reload — a plugin
    /// lazily creates its state via `deps.persistent.get_or_insert::<T>(…)`, so
    /// re-composing the chain never wipes it (e.g. the recorder's store).
    pub persistent: Persistent,
    pub plugins: HashMap<LayerName, serde_yaml::Value>,
}

impl LayerDeps {
    /// Read a Layer's typed config slice. Returns `Ok(None)` if the Layer
    /// has no config section (default-config case); `Err` if the slice exists
    /// but doesn't parse as the expected type (fail-fast on misconfiguration).
    pub fn plugin_config<T: DeserializeOwned>(&self, name: &str) -> Result<Option<T>> {
        let key = LayerName::new(name);
        match self.plugins.get(&key) {
            None => Ok(None),
            Some(value) => Ok(Some(
                serde_yaml::from_value(value.clone())
                    .with_context(|| format!("invalid config for plugin '{}'", name))?,
            )),
        }
    }
}

/// How a Layer builds itself from runtime deps + its own config slice. A plugin
/// owns this; the core never sees the construction logic. Non-capturing, so a
/// plain `fn` — a layer module hands one to the registry in its `register()`.
pub type LayerBuilder = fn(&LayerDeps) -> Result<Arc<dyn Layer>>;

/// Name → builder. The dual of `providers::ProviderRegistry` (FINDING F18):
/// adding a Layer is a new file + one `register` call in [`registry`] — never a
/// `match` arm, never a core edit. Each Layer owns its own construction.
#[derive(Default)]
pub struct LayerRegistry {
    builders: HashMap<LayerName, LayerBuilder>,
}

impl LayerRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// A Layer plugin registers itself under its name. Called from the module's
    /// own `register()` — construction logic lives WITH the plugin, not here.
    pub fn register(&mut self, name: &str, builder: LayerBuilder) {
        self.builders.insert(LayerName::new(name), builder);
    }

    /// Build the Layer config enabled by name. Fails — by NAME, listing what IS
    /// known — if config enables a Layer no plugin registered.
    pub fn build(&self, name: &LayerName, deps: &LayerDeps) -> Result<Arc<dyn Layer>> {
        let builder = self.builders.get(name).ok_or_else(|| {
            let mut known: Vec<&str> = self.builders.keys().map(|k| k.as_str()).collect();
            known.sort();
            anyhow!(
                "config enables unknown layer '{}' — no such Layer plugin is registered. \
                 Known layers: {:?}",
                name,
                known
            )
        })?;
        builder(deps)
    }
}

/// A Layer module self-registers by submitting one of these (FINDING F18).
/// There is NO central list: the registry is assembled from every submission at
/// link time. Adding a Layer = a new file with a `submit!` — the `pipeline/`
/// core and this module never change. The only thing the core fixes is the
/// `Stage` enum (the invariant middleware path); a plugin declares which Stage
/// it attaches to via `Middleware::stage()`.
pub struct LayerRegistrar(pub fn(&mut LayerRegistry));
inventory::collect!(LayerRegistrar);

/// Assemble the registry from all link-time self-registrations.
pub fn registry() -> LayerRegistry {
    let mut r = LayerRegistry::new();
    for registrar in inventory::iter::<LayerRegistrar> {
        (registrar.0)(&mut r);
    }
    r
}
