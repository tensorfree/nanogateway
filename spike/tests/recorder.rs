//! Cassette recorder — the `run` concept: record the same call many times,
//! replay any run deterministically. No network on replay.

use std::sync::Arc;

use spike::domain::names::{Hostname, RoutePath, StatusCode};
use spike::domain::request::{Headers, Method, Request};
use spike::domain::targets::{ProviderId, Upstream};
use spike::core::transport::forward::{Forwarder, Response};
use spike::recorder::{Cassettes, MemoryCassettes, Recorder, Replayer, HEADER_CASSETTE, HEADER_RUN_ID};

/// A stub upstream that returns a different answer per run — standing in for a
/// non-deterministic LLM (so two runs of the same call differ).
struct NonDeterministicUpstream;

#[async_trait::async_trait]
impl Forwarder for NonDeterministicUpstream {
    async fn forward(&self, req: &Request, _upstream: &Upstream) -> Response {
        let run = req.headers.get(HEADER_RUN_ID).map(|v| v.0.clone()).unwrap_or_default();
        Response::unary(StatusCode(200), format!("answer-{run}").into_bytes())
    }
}

/// The same logical call, tagged with a cassette label + a run id.
fn call(run: &str) -> Request {
    Request {
        method: Method::Post,
        path: RoutePath::new("/v1/proxy/anthropic/v1/messages"),
        headers: Headers::from_iter([(HEADER_CASSETTE, "summarize-doc"), (HEADER_RUN_ID, run)]),
        body: Default::default(),
    }
}

fn upstream() -> Upstream {
    Upstream {
        provider: ProviderId("anthropic".into()),
        host: Hostname::new("api.anthropic.com"),
        path: RoutePath::new("/v1/messages"),
    }
}

async fn body(r: Response) -> String {
    String::from_utf8(r.body.collect().await).unwrap()
}

#[tokio::test]
async fn runs_record_then_replay_deterministically() {
    let store: Arc<dyn Cassettes> = Arc::new(MemoryCassettes::default());

    // Record TWO runs of the SAME call (label "summarize-doc"). The upstream is
    // non-deterministic, so the runs differ — that's the point.
    let recorder = Recorder::new(NonDeterministicUpstream, store.clone());
    assert_eq!(body(recorder.forward(&call("a"), &upstream()).await).await, "answer-a");
    assert_eq!(body(recorder.forward(&call("b"), &upstream()).await).await, "answer-b");

    // Replay — no upstream, no network — and it's deterministic per run.
    let replayer = Replayer::new(store.clone());
    assert_eq!(body(replayer.forward(&call("a"), &upstream()).await).await, "answer-a");
    assert_eq!(body(replayer.forward(&call("b"), &upstream()).await).await, "answer-b");
    // Replaying run "a" again is byte-identical — deterministic across calls.
    assert_eq!(body(replayer.forward(&call("a"), &upstream()).await).await, "answer-a");

    // An un-recorded run is a loud miss — never silently hits the upstream.
    assert_eq!(replayer.forward(&call("zzz"), &upstream()).await.status, StatusCode(404));
}
