//! nanogateway v3-spike — the gateway binary.
//!
//! `main` boots the **real gateway**: it subscribes to a `ConfigProvider`'s
//! event stream, builds a `Gateway` from each snapshot via the **factory**
//! (`Gateway::from_config`), and serves HTTP against it. A new config event
//! hot-swaps the live gateway under the running server (MVCC). The HTTP server
//! runs the **same chain executor the tests drive** — there is one stack.
//!
//! ```text
//! provider.subscribe() ─▶ [snapshot] ─▶ Gateway::from_config (factory) ─▶ hot-swap ─┐
//!                         [snapshot] ─▶ Gateway::from_config (factory) ─▶ hot-swap ─┤
//!                                                                    axum serve ◀───┘
//! ```

use std::sync::Arc;

use anyhow::Result;
use arc_swap::ArcSwap;
use spike::config::file::{FileConfigProvider, WatchedFileConfigProvider};
use spike::config::provider::ConfigProvider;
use spike::core::transport::forward::HttpForwarder;
use spike::gateway::Gateway;
use spike::server;

const ADDR: &str = "127.0.0.1:8787";

#[tokio::main]
async fn main() -> Result<()> {
    println!("nanogateway v3-spike — booting");

    // The single DI seam for config (static file, or watched file → hot reload).
    let provider = select_provider();
    let mut events = provider.subscribe();

    // First config event → build the gateway via the factory.
    let first = events.recv().await.expect("at least one config event");
    let gateway: server::LiveGateway = Arc::new(ArcSwap::from_pointee(Gateway::from_config(&first)?));

    // Hot-reload: every later config event rebuilds via the factory and swaps
    // the live gateway under the running server. A bad config is rejected; the
    // previous generation stays live.
    {
        let gateway = gateway.clone();
        tokio::spawn(async move {
            while let Some(snapshot) = events.recv().await {
                match Gateway::from_config(&snapshot) {
                    Ok(g) => {
                        gateway.store(Arc::new(g));
                        println!("config reloaded — gateway hot-swapped");
                    }
                    Err(e) => eprintln!("config REJECTED (previous gateway stays live): {e}"),
                }
            }
        });
    }

    // The real upstream relay. Serve the chain over HTTP, forever.
    let forwarder = Arc::new(HttpForwarder::new());
    server::serve(gateway, forwarder, ADDR).await
}

fn select_provider() -> Box<dyn ConfigProvider> {
    if std::env::var("SPIKE_CONFIG_WATCH").is_ok() {
        println!("config source: watched file (hot-reload live)");
        Box::new(WatchedFileConfigProvider::new(
            "config.toml",
            std::time::Duration::from_millis(500),
        ))
    } else {
        println!("config source: static file (one-event stream)");
        Box::new(FileConfigProvider::new("config.toml"))
    }
}
