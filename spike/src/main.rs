//! nanogateway v3-spike — the gateway binary. Three lines of dependency
//! injection; everything else is encapsulated:
//!
//!   1. a `ConfigManager` — where configs come from (first impl: read a file);
//!   2. `GatewayServer::create(config)` — builds the gateway via the factory
//!      and wires hot-reload;
//!   3. `gateway.start(addr)` — serve.

use anyhow::Result;
use spike::config::file::{FileConfigManager, WatchedFileConfigManager};
use spike::config::provider::ConfigManager;
use spike::server::GatewayServer;

#[tokio::main]
async fn main() -> Result<()> {
    let config = select_config_manager(); // 1. where configs come from (DI)
    let gateway = GatewayServer::create(config).await?; // 2. build + hot-reload
    gateway.start("127.0.0.1:8787").await // 3. serve
}

/// The config source. Default: read `config.toml` once. `SPIKE_CONFIG_WATCH=1`
/// → watch it and emit a new event on change (live hot-reload).
fn select_config_manager() -> Box<dyn ConfigManager> {
    if std::env::var("SPIKE_CONFIG_WATCH").is_ok() {
        Box::new(WatchedFileConfigManager::new(
            "config.toml",
            std::time::Duration::from_millis(500),
        ))
    } else {
        Box::new(FileConfigManager::new("config.toml"))
    }
}
