//! # Chapter 1 — Passthrough: the complete test
//!
//! Everything Chapter 1 promises, tested at every level, in order — from the
//! basic Action a request produces, all the way to cassettes. Read it top to
//! bottom as the chapter's executable spec. The gateway is the INPUT (built here,
//! passed in); the forwarder is a mock (`RecordingForwarder`) so no network is
//! touched — `dialed()` tells us what *would* have gone upstream.
//!
//!   * **Level 1 — the decision** (`evaluate`): the terminal Action + the resolved
//!     chain + the per-stage Action trace. No server, no network. The most precise.
//!   * **Level 2 — served, no network** (`serve` + recording forwarder): the same
//!     decisions, executed; assert the response and exactly what was dialed.
//!   * **Hot reload**: a new config is a new gateway generation; the same request
//!     decides differently — proven inside and out.
//!   * **Level 3 — end to end over HTTP**: the real server, then record/replay
//!     (cassettes) — record once, replay with no re-dial.

mod common;

use std::sync::Arc;

use common::{boot, live};
use spike::config::manager::ConfigSnapshot;
use spike::core::runtime::action::{ActionKind, ReactiveAction};
use spike::core::transport::forward::RecordingForwarder;
use spike::domain::names::{MiddlewareName, RoutePath, StatusCode};
use spike::domain::request::{Body, Method, Request};
use spike::gateway::Gateway;
use spike::layers::recorder::HEADER_VCR;
use spike::providers::{ProviderMount, ProviderMounts};
use spike::scenarios::passthrough::{run, Mode};

const SCENARIOS: &str = "scenarios/chapter-1/passthrough.yaml";
const RELOADED: &str = "scenarios/chapter-1/passthrough-reloaded.yaml";
const MESSAGES: &str = "/v1/proxy/anthropic/v1/messages";

fn post(path: &str) -> Request {
    Request { method: Method::Post, path: RoutePath::new(path), headers: Default::default(), body: Body::default() }
}

/// A recorder config built from TOML — NO `enable`: the `[plugins.recorder]` block
/// turns the recorder on (resolve+relay are automatic), and it picks the
/// **filesystem** backend under `dir` (our test backend). (Call `fresh_dir(dir)`
/// once at the start of a test to wipe it; `recorder_snapshot` itself does not, so
/// a reload to a new config keeps the recordings already on disk.)
fn recorder_snapshot(providers: &[&str], dir: &str) -> ConfigSnapshot {
    let mut toml = String::new();
    for p in providers {
        toml.push_str(&format!("[providers.{p}]\n"));
    }
    toml.push_str(&format!("[plugins.recorder.backend]\nkind = \"filesystem\"\ndir = \"{dir}\"\n"));
    toml::from_str(&toml).expect("recorder TOML parses")
}

/// Wipe a cassette dir so a test run starts clean (call once, at the start).
fn fresh_dir(dir: &str) -> &str {
    let _ = std::fs::remove_dir_all(dir);
    dir
}

// ── Level 1 — the decision ───────────────────────────────────────────────────

/// The YAML suite, asserting the terminal Action AND the resolved chain for every
/// case — no server, no network. This is where config validation is sharpest.
#[tokio::test]
async fn level_1_decisions() {
    let gw = Gateway::with_providers(&["anthropic"]);
    run(&gw, SCENARIOS, Mode::Internal).await;
}

/// The Action up close: `evaluate` hands back not just *which* middleware ran but
/// *what it decided* — `steps` (per-stage Actions), `chain` (names), `action`
/// (terminal). In Chapter 1 the chain is a single `relay`.
#[tokio::test]
async fn level_1_the_action_up_close() {
    let gw = Gateway::with_providers(&["anthropic"]);

    // A valid request → resolve decides the target, relay forwards. The chain
    // BEGINS with Resolve and ENDS with the terminal Forward.
    let d = gw.evaluate(post(MESSAGES)).await;
    assert!(matches!(d.action, ReactiveAction::Forward { .. }), "valid → Forward");
    assert_eq!(d.chain, vec![MiddlewareName::new("resolve"), MiddlewareName::new("relay")]);
    assert_eq!(d.steps.len(), 2, "two stages produced Actions: resolve, then relay");
    assert_eq!(d.steps[0].middleware, "resolve");
    assert!(matches!(d.steps[0].kind, ActionKind::Reactive(ReactiveAction::Resolve { .. })));
    assert_eq!(d.steps[1].middleware, "relay");
    assert!(matches!(d.steps[1].kind, ActionKind::Reactive(ReactiveAction::Forward { .. })));

    // An unknown provider → 404 before the chain even runs (empty chain, no steps).
    let d = gw.evaluate(post("/v1/proxy/nope/v1/messages")).await;
    assert!(matches!(&d.action, ReactiveAction::Reject { status, .. } if status.0 == 404));
    assert!(d.chain.is_empty() && d.steps.is_empty(), "no provider → chain never ran");
}

// ── Level 2 — served, no network ─────────────────────────────────────────────

/// The same scenarios, now *executed* through a recording forwarder: assert the
/// response status and that a reject dials nothing while a forward dials once.
#[tokio::test]
async fn level_2_served() {
    let gw = Gateway::with_providers(&["anthropic"]);
    run(&gw, SCENARIOS, Mode::External).await;
}

// ── Hot reload — a new config is a new generation ────────────────────────────

/// "Ship a new config" → a new gateway built from it. The same request now
/// forwards to the re-hosted upstream — proven both inside (`evaluate`) and
/// outside (`serve`). (The live ArcSwap version, over a socket, is in Level 3.)
#[tokio::test]
async fn hot_reload_moves_the_upstream() {
    let gen1 = Gateway::with_providers(&["anthropic"]);
    run(&gen1, SCENARIOS, Mode::Internal).await;
    run(&gen1, SCENARIOS, Mode::External).await;

    let gen2 = Gateway::passthrough(ProviderMounts::from([(
        "anthropic",
        ProviderMount::re_hosted("my-proxy.internal"),
    )]));
    run(&gen2, RELOADED, Mode::Internal).await;
    run(&gen2, RELOADED, Mode::External).await;
}

// ── Level 3 — end to end over HTTP, up to cassettes ──────────────────────────

/// The full stack: boot the real server once and walk the chapter over a socket,
/// hot-swapping the live config between acts — forward → 404 → live hot reload →
/// record/replay (cassettes), the deepest level.
#[tokio::test]
async fn level_3_end_to_end_over_http() {
    let client = reqwest::Client::new();
    let upstream = Arc::new(RecordingForwarder::returning(StatusCode(200), "upstream-says-hi"));

    let gateway = live(Gateway::with_providers(&["anthropic"]));
    let base = boot(gateway.clone(), upstream.clone()).await;

    // Act 1 · Forward — a valid request relays to the real upstream, dialed once.
    let resp = client.post(format!("{base}{MESSAGES}")).body("{}").send().await.unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.text().await.unwrap(), "upstream-says-hi");
    let dialed = upstream.dialed();
    assert_eq!(dialed.len(), 1);
    assert_eq!(dialed[0].host.as_str(), "api.anthropic.com");
    assert_eq!(dialed[0].path.as_str(), "/v1/messages");

    // Act 2 · Reject — unknown provider → 404, nothing dialed.
    let resp = client.post(format!("{base}/v1/proxy/nope/v1/messages")).send().await.unwrap();
    assert_eq!(resp.status(), 404);
    assert_eq!(upstream.dialed().len(), 1, "a rejected request dials nothing new");

    // Act 3 · Hot reload (live) — push a new config into the RUNNING server; the
    // same request now forwards to the new host. No restart.
    gateway.store(Arc::new(Gateway::passthrough(ProviderMounts::from([(
        "anthropic",
        ProviderMount::re_hosted("my-proxy.internal"),
    )]))));
    let resp = client.post(format!("{base}{MESSAGES}")).body("{}").send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let dialed = upstream.dialed();
    assert_eq!(dialed.len(), 2);
    assert_eq!(dialed[1].host.as_str(), "my-proxy.internal", "live config moved the upstream");

    // Act 4 · Record / replay (cassettes) — hot-swap to a recorder chain; with a
    // `tensorzero-vcr` header the first call records (dials once), the identical
    // second call replays from the cassette and NEVER dials again.
    let dir = fresh_dir("target/test-cassettes/e2e");
    gateway.store(Arc::new(Gateway::from_config(&recorder_snapshot(&["anthropic"], dir)).unwrap()));
    let before = upstream.dialed().len();
    let send = || {
        client
            .post(format!("{base}{MESSAGES}"))
            .header(HEADER_VCR, "cassette-1")
            .body("the-same-request-body")
            .send()
    };

    let recorded = send().await.unwrap();
    assert_eq!(recorded.status(), 200);
    assert_eq!(recorded.text().await.unwrap(), "upstream-says-hi");
    assert_eq!(upstream.dialed().len(), before + 1, "record dials the model once");

    let replayed = send().await.unwrap();
    assert_eq!(replayed.status(), 200);
    assert_eq!(replayed.text().await.unwrap(), "upstream-says-hi");
    assert_eq!(upstream.dialed().len(), before + 1, "replay serves the cassette — NO new dial");
}

// ── Record/replay is faithful for STREAMS, not just unary ────────────────────

/// An SSE-shaped (multi-chunk) upstream, recorded then replayed: the replay
/// re-streams the SAME chunks — record/replay preserves event boundaries, not
/// just the flattened bytes — and never re-dials.
#[tokio::test]
async fn recorder_replays_a_stream_chunk_for_chunk() {
    use spike::domain::request::{Body, Method, Request};

    let upstream = Arc::new(RecordingForwarder::returning_stream(
        StatusCode(200),
        &["data: one\n\n", "data: two\n\n", "data: [DONE]\n\n"],
    ));
    let gw = Gateway::from_config(&recorder_snapshot(&["anthropic"], fresh_dir("target/test-cassettes/sse"))).unwrap();
    let req = || Request {
        method: Method::Post,
        path: RoutePath::new(MESSAGES),
        headers: [(HEADER_VCR, "sse-1")].into_iter().collect(),
        body: Body::text("same-streaming-request"),
    };

    // Record: dial once, capture the 3 chunks.
    let recorded = gw.serve(req(), &*upstream).await.body.collect_chunks().await;
    assert_eq!(recorded.len(), 3, "the stream was captured as 3 events");
    assert_eq!(upstream.dialed().len(), 1);

    // Replay: same 3 chunks, no new dial.
    let replayed = gw.serve(req(), &*upstream).await.body.collect_chunks().await;
    assert_eq!(replayed, recorded, "replay re-streams the exact events");
    assert_eq!(upstream.dialed().len(), 1, "replay served the cassette — NO re-dial");
}

// ── Bonus — hot reload preserves plugin STATE ────────────────────────────────

/// The point of *Layer-granular* reload: a config change re-composes the chain
/// but must NOT wipe plugin state. The recorder owns its store in the persistent
/// registry; `reload` carries it through every generation, so a recording made
/// before the swap is still replayable after it. (A wholesale rebuild would lose
/// the recording — exactly the model we reject.)
#[tokio::test]
async fn hot_reload_preserves_plugin_state() {
    let dir = fresh_dir("target/test-cassettes/hot-reload");
    let upstream = Arc::new(RecordingForwarder::returning(StatusCode(200), "model-answer"));

    // Generation 1: a recorder chain.
    let gateway = live(Gateway::from_config(&recorder_snapshot(&["anthropic"], dir)).unwrap());
    let base = boot(gateway.clone(), upstream.clone()).await;
    let client = reqwest::Client::new();
    let send = || {
        client
            .post(format!("{base}{MESSAGES}"))
            .header(HEADER_VCR, "cassette-1")
            .body("the-same-request-body")
            .send()
    };

    // Record under generation 1 — dials the model once.
    assert_eq!(send().await.unwrap().status(), 200);
    assert_eq!(upstream.dialed().len(), 1, "record dials once");

    // HOT RELOAD via the SAME `reload` the server uses: it rebuilds from the
    // previous generation, carrying its persistent plugin state forward. The new
    // config even differs (now mounts openai too); the recorder's state does not.
    let next = gateway.load().reload(&recorder_snapshot(&["anthropic", "openai"], dir)).unwrap();
    gateway.store(Arc::new(next));

    // Same request after the reload → still a HIT → NO new dial. Plugin state
    // survived the swap.
    assert_eq!(send().await.unwrap().status(), 200);
    assert_eq!(upstream.dialed().len(), 1, "after reload: replay still hits — plugin state survived");
}
