//! A **real** Anthropic call through the spike gateway. Key from the environment.
//!
//!   ANTHROPIC_API_KEY=sk-ant-... cargo run --example anthropic_sse
//!
//! Same gateway (a Chapter-1 NoOp passthrough) + the same `HttpForwarder`, two
//! response shapes:
//!   1. a single (non-streaming) response — the "capital of Japan" probe;
//!   2. a streamed SSE response — the lighthouse story, printed as it arrives.
//!
//! The prompts come from `spike::samples` — saved, typed `LlmRequest`s, not
//! hand-rolled JSON.

use spike::core::transport::forward::HttpForwarder;
use spike::passthrough::Gateway;
use spike::samples;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let api_key = std::env::var("ANTHROPIC_API_KEY")
        .map_err(|_| anyhow::anyhow!("set ANTHROPIC_API_KEY to run this example"))?;

    // The gateway: a NoOp passthrough exposing the `anthropic` provider. It
    // relays the caller's own key (here, ours from the env) to api.anthropic.com.
    let gateway = Gateway::with_providers(&["anthropic"]);

    // ── 1. single response (stream = false) ──────────────────────────────────
    println!("── capital-of-japan · single response ──");
    let req = samples::capital_of_japan().anthropic_proxy_request(&api_key, false);
    let resp = gateway.serve(&req, &HttpForwarder::new()).await;
    println!("status {} · {}", resp.status, resp.body.as_str());
    // The real call is only useful if we VALIDATE it — assert the answer.
    anyhow::ensure!(
        resp.body.as_str().contains("Tokyo"),
        "expected the response to contain \"Tokyo\", got: {}",
        resp.body.as_str()
    );
    println!("✓ response body contains \"Tokyo\"\n");

    // ── 2. SSE stream (stream = true) ────────────────────────────────────────
    println!("── lighthouse-story · SSE, streaming live ──");
    let req = samples::lighthouse_story().anthropic_proxy_request(&api_key, true);
    let forwarder = HttpForwarder::new().echoing(); // echoes each chunk as it lands
    let resp = gateway.serve(&req, &forwarder).await;
    println!("\n\n[done · status {} · {} bytes streamed]", resp.status, resp.body.0.len());

    Ok(())
}
