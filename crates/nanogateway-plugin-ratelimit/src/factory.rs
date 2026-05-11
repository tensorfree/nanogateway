//! [`PluginFactory`] for the rate-limit plugin.
//!
//! Decouples the binary from the plugin's concrete type — the binary
//! ships an ordered list of factories, this one handles `[plugins.ratelimit_standard]`.

use std::sync::Arc;

use async_trait::async_trait;
use nanogateway_plugin::{BuiltPlugin, PluginBuildContext, PluginBuildError, PluginFactory};

use crate::config::RateLimitConfig;
use crate::plugin::RateLimitPlugin;

/// Section key under `[plugins.<id>]`. Exported for the binary's
/// registry assembly and for documentation links.
pub const RATELIMIT_STANDARD_ID: &str = "ratelimit_standard";

pub struct RateLimitFactory;

#[async_trait]
impl PluginFactory for RateLimitFactory {
    fn id(&self) -> &'static str {
        RATELIMIT_STANDARD_ID
    }

    async fn build(
        &self,
        cx: PluginBuildContext<'_>,
        raw: toml::Value,
    ) -> Result<BuiltPlugin, PluginBuildError> {
        let cfg: RateLimitConfig = raw
            .try_into()
            .map_err(|e: toml::de::Error| PluginBuildError::invalid_config(self.id(), e.to_string()))?;
        let plugin = RateLimitPlugin::from_config("ratelimit.standard", cfg, cx.cel)
            .map_err(|e| PluginBuildError::construction(self.id(), e))?;
        tracing::info!(
            plugin = "ratelimit.standard",
            rules = plugin.num_rules(),
            "plugin loaded"
        );
        Ok(BuiltPlugin::new(Arc::new(plugin)))
    }
}
