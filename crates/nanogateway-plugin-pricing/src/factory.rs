//! [`PluginFactory`] for the pricing plugin.

use std::sync::Arc;

use async_trait::async_trait;
use nanogateway_plugin::{BuiltPlugin, PluginBuildContext, PluginBuildError, PluginFactory};

use crate::config::PricingConfig;
use crate::plugin::PricingPlugin;

pub const PRICING_ID: &str = "pricing";

pub struct PricingFactory;

#[async_trait]
impl PluginFactory for PricingFactory {
    fn id(&self) -> &'static str {
        PRICING_ID
    }

    async fn build(
        &self,
        _cx: PluginBuildContext<'_>,
        raw: toml::Value,
    ) -> Result<BuiltPlugin, PluginBuildError> {
        let cfg: PricingConfig = raw
            .try_into()
            .map_err(|e: toml::de::Error| PluginBuildError::invalid_config(self.id(), e.to_string()))?;
        let plugin = PricingPlugin::new("pricing", cfg);
        tracing::info!(plugin = "pricing", "plugin loaded");
        Ok(BuiltPlugin::new(Arc::new(plugin)))
    }
}
