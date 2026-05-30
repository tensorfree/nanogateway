//! HTTP-level tests — REAL gateway server (the same `server::app` `main` boots),
//! real requests over a socket, the chain evaluated, the terminal Action
//! executed against an **httprecorder** (`RecordingForwarder`): canned upstream,
//! no network.
//!
//! Record/replay (the cassette) is a chain **plugin** (F33), not a `Forwarder`
//! wrapper, and it operates on **raw bytes** (stream or unary — no parsing). It's
//! driven through the real server here too: `http_recorder_records_then_replays_
//! without_redial` records on the first call and replays from the cassette on the
//! second, proving (via `dialed()`) the upstream is never re-dialed on replay.

use std::sync::Arc;

use arc_swap::ArcSwap;
use spike::config::manager::ConfigSnapshot;
use spike::core::transport::forward::{Forwarder, RecordingForwarder};
use spike::domain::names::{LayerName, StatusCode};
use spike::gateway::Gateway;
use spike::providers::ProviderMounts;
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

/// A gateway whose chain is `recorder` + the implicit forward.
fn recorder_gateway() -> server::LiveGateway {
    let cfg = ConfigSnapshot {
        enable: vec![LayerName::new("recorder"), LayerName::new("relay")],
        providers: ProviderMounts::defaults(["anthropic"]),
        ..Default::default()
    };
    Arc::new(ArcSwap::from_pointee(Gateway::from_config(&cfg).expect("valid config")))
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

// ── Recorder — record once, replay deterministically, PROVE no re-dial ───────
//
// LLM CI testing as a capability of the gateway itself: the SAME request, run
// twice through the real server. First run records (dials the model); the
// second replays from the cassette and NEVER dials. Proven by `dialed()`.
#[tokio::test]
async fn http_recorder_records_then_replays_without_redial() {
    use spike::layers::recorder::HEADER_VCR;

    let upstream = Arc::new(RecordingForwarder::returning(StatusCode(200), "model-answer"));
    let base = boot_with(recorder_gateway(), upstream.clone()).await;
    let client = reqwest::Client::new();
    let send = || {
        client
            .post(format!("{base}/v1/proxy/anthropic/v1/messages"))
            .header(HEADER_VCR, "cassette-1")
            .body("the-same-request-body")
            .send()
    };

    // First run: cassette MISS → terminal Forward → dial the model + record.
    let first = send().await.unwrap();
    assert_eq!(first.status(), 200);
    assert_eq!(first.text().await.unwrap(), "model-answer");
    assert_eq!(upstream.dialed().len(), 1, "record run dials the real model once");

    // Second run (identical request): cassette HIT → terminal FetchRecording →
    // served from the cassette, the HTTP client is NEVER triggered.
    let second = send().await.unwrap();
    assert_eq!(second.status(), 200);
    assert_eq!(second.text().await.unwrap(), "model-answer");
    assert_eq!(upstream.dialed().len(), 1, "replay serves the cassette — NO new dial");
}

// ── Auth — the same engine over a real socket (Chapter 2) ────────────────────
//
// Built from the SAME `chapter-2/single.toml` the scenarios run against. A
// credential-less call is rejected before any forward; a valid one authenticates
// and forwards once. Proves CEL auth works end-to-end over HTTP, not just in
// `evaluate`.
fn auth_gateway() -> server::LiveGateway {
    let toml = std::fs::read_to_string("scenarios/chapter-2/single.toml")
        .expect("read chapter-2/single.toml");
    let cfg: ConfigSnapshot = toml::from_str(&toml).expect("parse chapter-2 auth config");
    Arc::new(ArcSwap::from_pointee(Gateway::from_config(&cfg).expect("valid auth config")))
}

#[tokio::test]
async fn http_auth_blocks_without_credential_then_forwards_with_it() {
    let upstream = Arc::new(RecordingForwarder::returning(StatusCode(200), "model-answer"));
    let base = boot_with(auth_gateway(), upstream.clone()).await;
    let client = reqwest::Client::new();
    let url = format!("{base}/v1/proxy/anthropic/v1/messages");

    // No credential → 401 over the wire; the upstream is never dialed.
    let denied = client.post(&url).body("{}").send().await.unwrap();
    assert_eq!(denied.status(), 401);
    assert!(upstream.dialed().is_empty(), "a rejected request dials no upstream");

    // With the credential → authenticated, forwarded exactly once.
    let ok = client.post(&url).header("x-api-key", "sk-alice").body("{}").send().await.unwrap();
    assert_eq!(ok.status(), 200);
    assert_eq!(ok.text().await.unwrap(), "model-answer");
    assert_eq!(upstream.dialed().len(), 1, "authenticated request forwards exactly once");
}
