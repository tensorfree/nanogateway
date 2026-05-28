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

/// Look up a Layer by name. New Layer = new arm here. Real plugin model would
/// dynamic-discover; spike hardcodes the wiring.
pub fn instantiate(name: &str, deps: &LayerDeps) -> Result<Arc<dyn Layer>> {
    match name {
        "auth-resolve" => Ok(Arc::new(auth_resolve::AuthResolveLayer)),
        "scope-resolve" => Ok(Arc::new(scope_resolve::ScopeResolveLayer)),
        "authorize" => Ok(Arc::new(authorize::AuthorizeLayer)),
        "rate-limit" => Ok(Arc::new(rate_limit::RateLimitLayer)),
        "routing" => Ok(Arc::new(routing::RoutingLayer)),
        "translation" => Ok(Arc::new(translation::TranslationLayer)),
        "dispatch-llm" => Ok(Arc::new(dispatch_llm::DispatchLlmLayer)),
        "dispatch-mcp" => Ok(Arc::new(dispatch_mcp::DispatchMcpLayer)),
        "extract-usage" => Ok(Arc::new(extract_usage::ExtractUsageLayer)),
        "pricing" => {
            let config: pricing::PricingConfig =
                deps.plugin_config("pricing")?.unwrap_or_default();
            Ok(Arc::new(pricing::PricingLayer::new(config)))
        }
        "audit" => Ok(Arc::new(audit::AuditLayer)),
        "cross-session" => Ok(Arc::new(cross_session::CrossSessionLayer {
            registry: deps.session_registry.clone(),
        })),
        "budget" => {
            let config: budget::BudgetConfig = deps
                .plugin_config("budget")?
                .unwrap_or_default();
            Ok(Arc::new(budget::BudgetLayer::new(
                config,
                deps.session_registry.clone(),
            )))
        }
        "vcr-replay" => Ok(Arc::new(vcr_replay::VcrReplayLayer {
            store: deps.fixture_store.clone(),
        })),
        "vcr-record" => Ok(Arc::new(vcr_record::VcrRecordLayer {
            store: deps.fixture_store.clone(),
        })),
        _ => Err(anyhow!("unknown layer: {}", name)),
    }
}
