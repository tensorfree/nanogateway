//! HTTP-level tests — REAL gateway server (the same `server::app` `main` boots),
//! real requests over a socket, the chain evaluated, the terminal Action
//! executed against an **httprecorder** (`RecordingForwarder`): canned upstream,
//! no network.
//!
//! NOTE: record/replay (the cassette) is a **plugin** (F33), not a `Forwarder`
//! wrapper — and it operates on the *parsed* response, which a Chapter-1 raw
//! passthrough never produces. So that level lands in a later chapter, tested
//! through the chain (the recorder plugin), not here.

use std::sync::Arc;

use arc_swap::ArcSwap;
use spike::core::transport::forward::{Forwarder, RecordingForwarder};
use spike::domain::names::StatusCode;
use spike::gateway::Gateway;
use spike::server;

/// Boot `server::app` on an ephemeral port with the given forwarder; return the
/// base URL.
async fn boot_with(gateway: server::LiveGateway, forwarder: Arc<dyn Forwarder>) -> String {
    let app = server::app(gateway, forwarder);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

fn anthropic_gateway() -> server::LiveGateway {
    Arc::new(ArcSwap::from_pointee(Gateway::with_providers(&["anthropic"])))
}

// ── Level 3 — httprecorder ───────────────────────────────────────────────────

#[tokio::test]
async fn http_forward_executes_against_httprecorder() {
    let recorder = Arc::new(RecordingForwarder::returning(StatusCode(200), "canned-upstream-body"));
    let base = boot_with(anthropic_gateway(), recorder.clone()).await;

    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/proxy/anthropic/v1/messages"))
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.text().await.unwrap(), "canned-upstream-body");

    let dialed = recorder.dialed();
    assert_eq!(dialed.len(), 1, "exactly one upstream dialed");
    assert_eq!(dialed[0].host.as_str(), "api.anthropic.com");
    assert_eq!(dialed[0].path.as_str(), "/v1/messages");
}

#[tokio::test]
async fn http_unknown_provider_is_404_and_dials_nothing() {
    let recorder = Arc::new(RecordingForwarder::returning(StatusCode(200), "unused"));
    let base = boot_with(anthropic_gateway(), recorder.clone()).await;

    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/proxy/nope/v1/messages"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
    assert!(recorder.dialed().is_empty(), "a rejected request dials no upstream");
}
