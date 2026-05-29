//! Cassette recorder — record/replay at the `Forwarder` seam, keyed by **run**.
//!
//! The third test layer (external, *with* calls). Two `Forwarder` wrappers:
//!   * [`Recorder`] — forwards via an inner `Forwarder`, **times** it, and
//!     persists the response under `(cassette label, run)`.
//!   * [`Replayer`] — serves the **baked answer** for `(label, run)` with no
//!     inner call, no network. (This is `Fulfill` at the forward layer.)
//!
//! **The `run` concept.** LLM responses are non-deterministic. A single recorded
//! call (one run) can get lucky or unlucky. A **run** lets you record the *same*
//! logical call many times — `run = "a"`, `run = "b"`, … — capturing a
//! distribution of real responses, then **replay any run deterministically**.
//! That sits between "one live call to test" and a full eval / runtime
//! evaluation. The run is selected per request by the
//! `TENSORZERO_CASSETTE_RUN_ID` header.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;

use crate::domain::names::StatusCode;
use crate::domain::request::Request;
use crate::domain::targets::Upstream;
use crate::core::transport::forward::{Forwarder, Response};

/// Header naming the cassette (which logical call this is).
pub const HEADER_CASSETTE: &str = "tensorzero-cassette";
/// Header selecting the run — record into / replay from this run.
pub const HEADER_RUN_ID: &str = "tensorzero-cassette-run-id";

/// Which logical call a recording belongs to. A label has many runs.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CassetteLabel(pub String);

/// One recording of a logical call — *which* run distinguishes repeats.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RunId(pub String);

/// A recorded forward: the baked response (status + collected bytes) + how long
/// the real call took. Bytes, not a live `Response` — a recording is at rest.
#[derive(Debug, Clone)]
pub struct Recording {
    pub status: StatusCode,
    pub body: Vec<u8>,
    pub latency: Duration,
}

/// `(label, run) → recording`. A label maps to MANY runs.
pub trait Cassettes: Send + Sync {
    fn put(&self, label: &CassetteLabel, run: &RunId, rec: Recording);
    fn get(&self, label: &CassetteLabel, run: &RunId) -> Option<Recording>;
}

/// In-memory store (spike). A real store persists per `(label, run)` to disk/S3.
#[derive(Default)]
pub struct MemoryCassettes {
    inner: Mutex<HashMap<(CassetteLabel, RunId), Recording>>,
}

impl Cassettes for MemoryCassettes {
    fn put(&self, label: &CassetteLabel, run: &RunId, rec: Recording) {
        self.inner.lock().unwrap().insert((label.clone(), run.clone()), rec);
    }
    fn get(&self, label: &CassetteLabel, run: &RunId) -> Option<Recording> {
        self.inner.lock().unwrap().get(&(label.clone(), run.clone())).cloned()
    }
}

/// Read `(label, run)` off the request, if both headers are present.
fn cassette_key(req: &Request) -> Option<(CassetteLabel, RunId)> {
    let label = req.headers.get(HEADER_CASSETTE)?;
    let run = req.headers.get(HEADER_RUN_ID)?;
    Some((CassetteLabel(label.0.clone()), RunId(run.0.clone())))
}

/// **Record mode.** Forward via the inner forwarder, time it, persist under
/// `(label, run)`. Untagged requests pass through unrecorded.
pub struct Recorder<F: Forwarder> {
    inner: F,
    store: std::sync::Arc<dyn Cassettes>,
}

impl<F: Forwarder> Recorder<F> {
    pub fn new(inner: F, store: std::sync::Arc<dyn Cassettes>) -> Self {
        Self { inner, store }
    }
}

#[async_trait]
impl<F: Forwarder> Forwarder for Recorder<F> {
    async fn forward(&self, req: &Request, upstream: &Upstream) -> Response {
        let start = Instant::now();
        let Response { status, body } = self.inner.forward(req, upstream).await;
        let latency = start.elapsed();
        match cassette_key(req) {
            // Recording buffers (collects the stream) — it's not the hot path.
            Some((label, run)) => {
                let bytes = body.collect().await;
                self.store.put(&label, &run, Recording { status, body: bytes.clone(), latency });
                Response::unary(status, bytes)
            }
            // Untagged → stream straight through, unrecorded.
            None => Response { status, body },
        }
    }
}

/// **Replay mode.** Serve the baked answer for `(label, run)` — no inner call,
/// no network. A missing recording is a loud 404 (don't silently hit upstream).
pub struct Replayer {
    store: std::sync::Arc<dyn Cassettes>,
}

impl Replayer {
    pub fn new(store: std::sync::Arc<dyn Cassettes>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl Forwarder for Replayer {
    async fn forward(&self, req: &Request, _upstream: &Upstream) -> Response {
        match cassette_key(req) {
            Some((label, run)) => match self.store.get(&label, &run) {
                Some(rec) => Response::unary(rec.status, rec.body),
                None => Response::unary(
                    StatusCode(404),
                    format!("no recording for cassette {:?} run {:?}", label.0, run.0).into_bytes(),
                ),
            },
            None => Response::unary(
                StatusCode(400),
                format!("replay needs {HEADER_CASSETTE} + {HEADER_RUN_ID} headers").into_bytes(),
            ),
        }
    }
}
