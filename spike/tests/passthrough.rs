//! Chapter 1 — passthrough scenarios. The gateway is the INPUT; the harness runs
//! the same YAML against it, internal or external. Hot reload = a new gateway
//! from a new config. No plumbing here.

use spike::config::provider::ConfigSnapshot;
use spike::domain::names::Hostname;
use spike::passthrough::Gateway;
use spike::providers::{ProviderKey, ProviderMount};
use spike::simulator::passthrough::{run, Mode};

const SCENARIOS: &str = "scenarios/chapter-1/passthrough.yaml";
const RELOADED: &str = "scenarios/chapter-1/passthrough-reloaded.yaml";

/// Inside / logical: assert the DECISION (Action) — no client, no socket.
#[tokio::test]
async fn decisions() {
    let gw = Gateway::with_providers(&["anthropic", "openai"]);
    run(&gw, SCENARIOS, Mode::Internal).await;
}

/// Outside / real: same scenarios through `serve` + a recording forwarder —
/// assert the response and the upstream actually dialed. No network.
#[tokio::test]
async fn served() {
    let gw = Gateway::with_providers(&["anthropic", "openai"]);
    run(&gw, SCENARIOS, Mode::External).await;
}

/// Hot reload: send a NEW config (anthropic's base_url overridden) and the same
/// request now forwards to the override — proven both inside and outside.
#[tokio::test]
async fn hot_reload_moves_the_upstream() {
    // Generation 1: default config — anthropic forwards to its public host.
    let gen1 = Gateway::with_providers(&["anthropic", "openai"]);
    run(&gen1, SCENARIOS, Mode::Internal).await;
    run(&gen1, SCENARIOS, Mode::External).await;

    // "Send a new config": anthropic now mounts with a base_url override.
    let reloaded = ConfigSnapshot {
        providers: vec![
            ProviderMount::Instance {
                key: ProviderKey("anthropic".into()),
                base_url: Some(Hostname::new("my-proxy.internal")),
            },
            ProviderMount::Name(ProviderKey("openai".into())),
        ],
        ..Default::default()
    };
    let gen2 = Gateway::from_config(&reloaded);

    // Same request, new generation → the upstream moved. Inside and outside.
    run(&gen2, RELOADED, Mode::Internal).await;
    run(&gen2, RELOADED, Mode::External).await;
}
