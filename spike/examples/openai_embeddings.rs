//! A **real** OpenAI EMBEDDINGS call through the spike gateway — a NON-chat
//! endpoint, proving the passthrough isn't Messages/Chat-specific. Key from env:
//!
//!   OPENAI_API_KEY=sk-... cargo run --example openai_embeddings
//!
//! Same gateway (a Chapter-1 passthrough) + the same `HttpForwarder` as the
//! Anthropic example; only the provider, the endpoint (`/v1/embeddings`), and the
//! wire shape differ. The response is a unary JSON body carrying the vector — the
//! gateway relays it (and its `content-type`) straight back.

use spike::config::manager::ConfigSnapshot;
use spike::core::transport::forward::{HttpForwarder, Response};
use spike::gateway::Gateway;
use spike::samples;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let api_key = std::env::var("OPENAI_API_KEY")
        .map_err(|_| anyhow::anyhow!("set OPENAI_API_KEY to run this example"))?;

    // The gateway exposes the `openai` provider; it relays `/v1/embeddings` to
    // api.openai.com exactly like it relays chat — no endpoint-specific code.
    let cfg: ConfigSnapshot = toml::from_str("[providers.openai]\n")?;
    let gateway = Gateway::from_config(&cfg)?;

    println!("── openai embeddings · text-embedding-3-small ──");
    let req = samples::embed_greeting().openai_proxy_request(&api_key);
    let Response { status, body, .. } = gateway.serve(req, &HttpForwarder::new()).await;
    let bytes = body.collect().await;
    let json: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|e| anyhow::anyhow!("response wasn't JSON (status {status}): {e}"))?;

    // OpenAI returns `{ "data": [ { "embedding": [f32; N], … } ], … }`.
    let dims = json["data"][0]["embedding"].as_array().map(|v| v.len()).unwrap_or(0);
    println!("status {status} · embedding dimensions: {dims}");
    anyhow::ensure!(dims > 0, "expected a non-empty embedding vector, got: {json}");
    println!("✓ received a {dims}-dimensional embedding through the gateway");

    Ok(())
}
