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
use crate::pipeline::layer::Layer;
use crate::vcr::store::FixtureStore;

use crate::layers::cross_session::SessionRegistry;

pub mod audit;
pub mod auth_resolve;
pub mod authorize;
pub mod budget;
pub mod cross_session;
pub mod dispatch_llm;
pub mod dispatch_mcp;
pub mod extract_usage;
pub mod pricing;
pub mod rate_limit;
pub mod routing;
pub mod scope_resolve;
pub mod translation;
pub mod vcr_record;
pub mod vcr_replay;

/// Runtime dependencies a Layer may need. Bundled into a single struct so
/// instantiation stays string-keyed but Layers that need state get it via a
/// typed handle.
///
/// Per-plugin config lives in `plugins`; each Layer calls
/// `deps.plugin_config::<MyLayerConfig>("my-layer")` to read its slice with
/// type safety. Layers that don't need config ignore the field.
#[derive(Clone)]
pub struct LayerDeps {
    pub fixture_store: Arc<dyn FixtureStore>,
    /// Shared cross-call SessionRegistry. Multiple Layers participate
    /// (`cross-session-cancel-on-tag` writes; `budget` reads + writes via
    /// CancelSession). Lifting it to `LayerDeps` ensures all Layers see
    /// the SAME registry — not separate per-Layer instances.
    pub session_registry: SessionRegistry,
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

/// The composition root — the ONE place listing which Layer plugins are linked
/// in. Like `providers::registry()`, this is plugin-wiring, NOT core: the
/// `pipeline/` core never changes when a Layer is added. Explicit (over
/// `inventory` self-registration) on purpose — a security gateway's active
/// plugin set should be auditable at a glance, in one readable list.
pub fn registry() -> LayerRegistry {
    let mut r = LayerRegistry::new();
    auth_resolve::register(&mut r);
    scope_resolve::register(&mut r);
    authorize::register(&mut r);
    rate_limit::register(&mut r);
    routing::register(&mut r);
    translation::register(&mut r);
    dispatch_llm::register(&mut r);
    dispatch_mcp::register(&mut r);
    extract_usage::register(&mut r);
    pricing::register(&mut r);
    audit::register(&mut r);
    cross_session::register(&mut r);
    budget::register(&mut r);
    vcr_replay::register(&mut r);
    vcr_record::register(&mut r);
    r
}
