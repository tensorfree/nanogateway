//! HTTP-level tests — REAL gateway server (the same `server::app` `main` boots),
//! real requests over a socket, the chain evaluated, the terminal Action
//! executed. Two "make an HTTP request" levels for the `Forward` effector:
//!
//!   * Level 3 — **httprecorder** (`RecordingForwarder`): canned upstream, no net.
//!   * Level 4 — **recorder** (`Recorder`/`Replayer`): record a call by run, then
//!     replay it deterministically — no inner call on replay.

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

// ── Level 4 — recorder (record by run, replay deterministically) ─────────────

#[tokio::test]
async fn http_record_then_replay_by_run() {
    use spike::recorder::{Cassettes, MemoryCassettes, Recorder, Replayer, HEADER_CASSETTE, HEADER_RUN_ID};

    let store: Arc<dyn Cassettes> = Arc::new(MemoryCassettes::default());
    let client = reqwest::Client::new();

    // RECORD: the server forwards through a Recorder wrapping a (stand-in) real
    // upstream; the response is persisted under (cassette label, run).
    let upstream = RecordingForwarder::returning(StatusCode(200), "real-answer-run-a");
    let recorder = Arc::new(Recorder::new(upstream, store.clone()));
    let rec_base = boot_with(anthropic_gateway(), recorder).await;

    let recorded = client
        .post(format!("{rec_base}/v1/proxy/anthropic/v1/messages"))
        .header(HEADER_CASSETTE, "summarize")
        .header(HEADER_RUN_ID, "a")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(recorded.status(), 200);
    assert_eq!(recorded.text().await.unwrap(), "real-answer-run-a");

    // REPLAY: a fresh server whose forwarder is a Replayer over the SAME store —
    // no inner upstream. The same (cassette, run) replays the recorded body.
    let replayer = Arc::new(Replayer::new(store.clone()));
    let rep_base = boot_with(anthropic_gateway(), replayer).await;

    let replayed = client
        .post(format!("{rep_base}/v1/proxy/anthropic/v1/messages"))
        .header(HEADER_CASSETTE, "summarize")
        .header(HEADER_RUN_ID, "a")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(replayed.status(), 200);
    assert_eq!(replayed.text().await.unwrap(), "real-answer-run-a", "replay is deterministic");

    // An un-recorded run is a loud miss — never silently hits a real upstream.
    let miss = client
        .post(format!("{rep_base}/v1/proxy/anthropic/v1/messages"))
        .header(HEADER_CASSETTE, "summarize")
        .header(HEADER_RUN_ID, "zzz")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(miss.status(), 404);
}
