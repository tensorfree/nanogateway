//! Shared test helpers for the per-chapter end-to-end walkthroughs.
//!
//! These boot the REAL `server::app` (the same one `main` runs) on an ephemeral
//! port, so a chapter's e2e test drives the gateway exactly as production does —
//! over a socket, through the chain, executing the terminal Action against a
//! forwarder. The forwarder is a mock (`RecordingForwarder`) so no network is
//! touched; swap in the real `HttpForwarder` and the same test hits live upstreams.
#![allow(dead_code)] // each test binary uses a subset

use std::sync::Arc;

use arc_swap::ArcSwap;
use spike::config::manager::ConfigSnapshot;
use spike::core::transport::forward::Forwarder;
use spike::gateway::Gateway;
use spike::server::{self, LiveGateway};

/// Boot `server::app` on an ephemeral port with the given live gateway + mock
/// forwarder; return the base URL. The gateway is *hot-swappable* — store a new
/// generation into the returned handle's `ArcSwap` and the next request uses it.
pub async fn boot(gateway: LiveGateway, forwarder: Arc<dyn Forwarder>) -> String {
    let app = server::app(gateway, forwarder);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// Wrap a gateway in the hot-swappable handle the server holds.
pub fn live(gw: Gateway) -> LiveGateway {
    Arc::new(ArcSwap::from_pointee(gw))
}

/// Build a gateway from a TOML config file — the same path `main` loads through
/// the file config manager. Proves the config parses and boots.
pub fn gateway_from_toml(path: &str) -> Gateway {
    let toml = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {path}: {e}"));
    let cfg: ConfigSnapshot = toml::from_str(&toml).unwrap_or_else(|e| panic!("parse {path}: {e}"));
    Gateway::from_config(&cfg).unwrap_or_else(|e| panic!("build {path}: {e}"))
}
