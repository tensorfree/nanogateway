//! nanogateway v3-spike — the gateway binary. The bootstrap is a **meta-config**:
//! one small file says where the runtime config comes from (the `ConfigManager`),
//! where to serve, and which secrets to load — instead of a pile of flags.
//!
//!   1. [`MetaConfig::load`] — the bootstrap (`SPIKE_META` file, else `gateway.meta.toml`,
//!      else defaults). Loads secrets and builds the `ConfigManager` via a factory.
//!   2. `GatewayServer::create(manager)` — builds the gateway + wires hot-reload.
//!   3. `gateway.start(addr)` — serve.

use anyhow::Result;
use spike::config::meta::MetaConfig;
use spike::server::GatewayServer;

#[tokio::main]
async fn main() -> Result<()> {
    let meta = MetaConfig::load(); // the bootstrap — one meta-config, no flag soup
    meta.load_secrets(); // pull credential secrets into the env (dogfooding)
    println!("nanogateway: serving on {} (config: {:?})", meta.addr, meta.config);

    let manager = meta.config.clone().into_manager(); // factory: meta → ConfigManager
    let gateway = GatewayServer::create(manager).await?;
    gateway.start(&meta.addr).await
}
