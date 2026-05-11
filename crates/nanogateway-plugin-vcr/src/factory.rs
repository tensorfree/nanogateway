//! [`PluginFactory`] for the VCR plugin.

use std::sync::Arc;

use async_trait::async_trait;
use nanogateway_plugin::{
    BlobStore, BuiltPlugin, InMemoryBlobStore, PluginBuildContext, PluginBuildError, PluginFactory,
};

use crate::config::{StoreConfig, VcrConfig};
use crate::plugin::VcrPlugin;
use crate::store_fs::FileSystemBlobStore;

pub const VCR_ID: &str = "vcr";

pub struct VcrFactory;

#[async_trait]
impl PluginFactory for VcrFactory {
    fn id(&self) -> &'static str {
        VCR_ID
    }

    async fn build(
        &self,
        _cx: PluginBuildContext<'_>,
        raw: toml::Value,
    ) -> Result<BuiltPlugin, PluginBuildError> {
        let cfg: VcrConfig = raw
            .try_into()
            .map_err(|e: toml::de::Error| PluginBuildError::invalid_config(self.id(), e.to_string()))?;
        let store = build_store(&cfg, self.id())?;
        // Recording is locked behind an env var so production / CI
        // gateways physically can't write, independent of any TOML
        // config. Local-dev operators flip it on intentionally.
        let allow_record = std::env::var("NANOGATEWAY_VCR_ALLOW_RECORD")
            .map(|v| matches!(v.as_str(), "1" | "true" | "TRUE" | "yes"))
            .unwrap_or(false);
        let plugin = VcrPlugin::new("vcr", cfg, Arc::clone(&store), allow_record);
        tracing::info!(plugin = "vcr", allow_record, "VCR plugin loaded");
        // Expose the BlobStore handle so the binary can hand it to the
        // admin `/v1/cassettes/...` route. `take_handle::<Arc<dyn
        // BlobStore>>()` is the contract.
        Ok(BuiltPlugin::new(Arc::new(plugin)).with_handle::<Arc<dyn BlobStore>>(store))
    }
}

fn build_store(cfg: &VcrConfig, id: &str) -> Result<Arc<dyn BlobStore>, PluginBuildError> {
    match &cfg.store {
        StoreConfig::InMemory => Ok(Arc::new(InMemoryBlobStore::new())),
        StoreConfig::FileSystem { root } => {
            let store = FileSystemBlobStore::new(root.as_str())
                .map_err(|e| PluginBuildError::construction(id, e))?;
            Ok(Arc::new(store))
        }
    }
}
