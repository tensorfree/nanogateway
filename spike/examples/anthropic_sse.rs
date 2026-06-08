//! A **real** Anthropic call through the spike gateway. Key from the environment.
//!
//!   ANTHROPIC_API_KEY=sk-ant-... cargo run --example anthropic_sse
//!
//! Same gateway (a Chapter-1 NoOp passthrough) + the same `HttpForwarder`, two
//! response shapes:
//!   1. a single (non-streaming) response — the "capital of Japan" probe;
//!   2. a streamed SSE response — the lighthouse story, printed as it ARRIVES
//!      (the gateway streams chunks through; the client prints them live).
//!
//! The prompts come from `spike::samples` — saved, typed `LlmRequest`s, not
//! hand-rolled JSON.

use std::io::Write;

use futures::StreamExt;
use spike::config::manager::ConfigSnapshot;
use spike::core::transport::forward::{HttpForwarder, Response};
use spike::gateway::Gateway;
use spike::samples;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let api_key = std::env::var("ANTHROPIC_API_KEY")
        .map_err(|_| anyhow::anyhow!("set ANTHROPIC_API_KEY to run this example"))?;

    // The gateway: a passthrough exposing the `anthropic` provider, built from the
    // SAME config path `main` uses. It relays the caller's own key (here, ours from
    // the env) to api.anthropic.com.
    let cfg: ConfigSnapshot = toml::from_str("[providers.anthropic]\n")?;
    let gateway = Gateway::from_config(&cfg)?;

    // ── 1. single response (stream = false) — collect the one chunk ───────────
    println!("── capital-of-japan · single response ──");
    let req = samples::capital_of_japan().anthropic_proxy_request(&api_key, false);
    let Response { status, body, .. } = gateway.serve(req, &HttpForwarder::new()).await;
    let text = String::from_utf8_lossy(&body.collect().await).into_owned();
    println!("status {status} · {text}");
    anyhow::ensure!(text.contains("Tokyo"), "expected \"Tokyo\" in the response, got: {text}");
    println!("✓ response body contains \"Tokyo\"\n");

    // ── 2. SSE stream (stream = true) — print each chunk as it ARRIVES ────────
    println!("── lighthouse-story · SSE, streaming live ──");
    let req = samples::lighthouse_story().anthropic_proxy_request(&api_key, true);
    let Response { status, mut body, .. } = gateway.serve(req, &HttpForwarder::new()).await;
    let mut total = 0usize;
    while let Some(chunk) = body.next().await {
        // Body chunks carry a `Result` now — a mid-stream upstream error breaks the
        // stream instead of a silent truncation. Stop (and report) on the first error.
        let chunk = match chunk {
            Ok(c) => c,
            Err(e) => {
                eprintln!("\n[stream error: {e}]");
                break;
            }
        };
        print!("{}", String::from_utf8_lossy(&chunk));
        let _ = std::io::stdout().flush();
        total += chunk.len();
    }
    println!("\n\n[done · status {status} · {total} bytes streamed]");

    Ok(())
}
