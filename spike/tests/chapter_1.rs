//! # Chapter 1 — Passthrough, end to end
//!
//! ONE e2e test that reads like the chapter: it boots the real gateway server
//! once and walks the whole Chapter-1 story over a socket, hot-swapping the live
//! config between acts. The forwarder is a mock (`RecordingForwarder`) so no
//! network is touched — `dialed()` tells us exactly what the gateway *would* have
//! sent upstream.
//!
//! (Levels 1–2 — asserting the decision and the resolved chain precisely — live
//! in the YAML scenario suite, `tests/passthrough.rs`. This is the full-stack
//! capstone: the same engine, behind a real HTTP server.)
//!
//! The acts:
//!   1. **Forward** — a valid request relays to the upstream.
//!   2. **Reject** — an unknown provider is 404, and nothing is dialed.
//!   3. **Hot reload** — push a new config into the *running* server; the same
//!      request now forwards somewhere new, with no restart and no dropped calls.
//!   4. **Record / replay** — hot-swap to a `recorder` config; record a real call
//!      once, then replay it from the cassette without dialing again.

mod common;

use std::sync::Arc;

use common::{boot, live};
use spike::config::manager::ConfigSnapshot;
use spike::core::transport::forward::RecordingForwarder;
use spike::domain::names::{LayerName, StatusCode};
use spike::gateway::Gateway;
use spike::layers::recorder::HEADER_VCR;
use spike::providers::{ProviderMount, ProviderMounts};

const MESSAGES: &str = "/v1/proxy/anthropic/v1/messages";

fn recorder_config() -> Gateway {
    Gateway::from_config(&ConfigSnapshot {
        enable: vec![LayerName::new("recorder"), LayerName::new("relay")],
        providers: ProviderMounts::defaults(["anthropic"]),
        ..Default::default()
    })
    .expect("recorder config builds")
}

#[tokio::test]
async fn passthrough_end_to_end() {
    let client = reqwest::Client::new();
    // One mock upstream for the whole run; `dialed()` accumulates, so we read it
    // by delta between acts. One canned body stands in for the model's reply.
    let upstream = Arc::new(RecordingForwarder::returning(StatusCode(200), "upstream-says-hi"));

    // The gateway behind the running server is hot-swappable. Generation 1 is a
    // plain passthrough mounting public Anthropic.
    let gateway = live(Gateway::with_providers(&["anthropic"]));
    let base = boot(gateway.clone(), upstream.clone()).await;

    // ── Act 1 · Forward ──────────────────────────────────────────────────────
    // A valid request relays untouched to the real upstream and streams the reply
    // back. Exactly one upstream dialed, at Anthropic's host + SDK path.
    let resp = client.post(format!("{base}{MESSAGES}")).body("{}").send().await.unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.text().await.unwrap(), "upstream-says-hi");
    let dialed = upstream.dialed();
    assert_eq!(dialed.len(), 1, "act 1: exactly one upstream dialed");
    assert_eq!(dialed[0].host.as_str(), "api.anthropic.com");
    assert_eq!(dialed[0].path.as_str(), "/v1/messages");

    // ── Act 2 · Reject ───────────────────────────────────────────────────────
    // No provider serves this path → 404 decided before dispatch → nothing dialed.
    let resp = client.post(format!("{base}/v1/proxy/nope/v1/messages")).send().await.unwrap();
    assert_eq!(resp.status(), 404);
    assert_eq!(upstream.dialed().len(), 1, "act 2: a rejected request dials nothing new");

    // ── Act 3 · Hot reload ───────────────────────────────────────────────────
    // "Ship a new config" while the server keeps running: re-host Anthropic behind
    // an internal proxy. The swap is atomic; the SAME request now forwards to the
    // new host — no restart, the app's URL unchanged.
    gateway.store(Arc::new(Gateway::passthrough(ProviderMounts::from([(
        "anthropic",
        ProviderMount::re_hosted("my-proxy.internal"),
    )]))));
    let resp = client.post(format!("{base}{MESSAGES}")).body("{}").send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let dialed = upstream.dialed();
    assert_eq!(dialed.len(), 2, "act 3: the reloaded gateway forwards again");
    assert_eq!(dialed[1].host.as_str(), "my-proxy.internal", "act 3: live config moved the upstream");

    // ── Act 4 · Record / replay ──────────────────────────────────────────────
    // Hot-swap once more to a gateway whose chain is `recorder` + relay. With a
    // `tensorzero-vcr` header, the first call records (dials the model); the second
    // identical call replays from the cassette and NEVER dials again — LLM CI
    // testing as a feature of the gateway itself, proven by the dial count.
    gateway.store(Arc::new(recorder_config()));
    let before = upstream.dialed().len();
    let send = || {
        client
            .post(format!("{base}{MESSAGES}"))
            .header(HEADER_VCR, "cassette-1")
            .body("the-same-request-body")
            .send()
    };

    let recorded = send().await.unwrap(); // MISS → Forward + tee into the cassette
    assert_eq!(recorded.status(), 200);
    assert_eq!(recorded.text().await.unwrap(), "upstream-says-hi");
    assert_eq!(upstream.dialed().len(), before + 1, "act 4: record dials the model once");

    let replayed = send().await.unwrap(); // HIT → FetchRecording, no dial
    assert_eq!(replayed.status(), 200);
    assert_eq!(replayed.text().await.unwrap(), "upstream-says-hi");
    assert_eq!(upstream.dialed().len(), before + 1, "act 4: replay serves the cassette — NO new dial");
}
