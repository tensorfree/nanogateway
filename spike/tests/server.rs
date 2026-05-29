//! Level 3 — ACTUAL HTTP calls through the real gateway server, with an
//! httprecorder (`RecordingForwarder`) standing in for the upstream.
//!
//! This is the SAME stack `main` boots (`server::app` over the `Gateway`): a
//! real socket, a real HTTP request, the chain evaluated, and the terminal
//! `Forward` Action EXECUTED against the recorder — no upstream network.

use std::sync::Arc;

use arc_swap::ArcSwap;
use spike::core::transport::forward::RecordingForwarder;
use spike::domain::names::StatusCode;
use spike::gateway::Gateway;
use spike::server;

/// Boot `server::app` on an ephemeral port; return the base URL + the recorder.
async fn boot() -> (String, Arc<RecordingForwarder>) {
    let gateway = Arc::new(ArcSwap::from_pointee(Gateway::with_providers(&["anthropic"])));
    let recorder = Arc::new(RecordingForwarder::returning(StatusCode(200), "canned-upstream-body"));
    let app = server::app(gateway, recorder.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), recorder)
}

#[tokio::test]
async fn http_forward_executes_against_httprecorder() {
    let (base, recorder) = boot().await;
    let client = reqwest::Client::new();

    // Valid → the chain forwards; the recorder returns its canned 200 and the
    // gateway dialed exactly the resolved upstream.
    let resp = client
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
    let (base, recorder) = boot().await;
    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/proxy/nope/v1/messages"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
    assert!(recorder.dialed().is_empty(), "a rejected request dials no upstream");
}
