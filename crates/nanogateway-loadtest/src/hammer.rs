//! Concurrent load tester driving the in-process gateway.
//!
//! Spawns N Tokio tasks each in a hot loop. Uses a **persistent**
//! `reqwest::Client` (passed in by the caller) so connections are reused
//! across all profile runs in a single process — no Client churn, no
//! TIME_WAIT thrash. Records per-request latency in HDR histograms,
//! derives gateway overhead from the mock's `x-mock-elapsed-us` header.

use hdrhistogram::Histogram;
use reqwest::Client;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::task::JoinSet;

use crate::mock::MOCK_ELAPSED_HEADER;

#[derive(Debug, Clone)]
pub struct HammerConfig {
    /// Full URL to hammer (gateway endpoint).
    pub target: String,
    /// Concurrent in-flight workers (closed-loop).
    pub concurrency: usize,
    /// Measurement duration (warmup excluded).
    pub duration: Duration,
    /// Warmup duration. Samples during warmup are discarded.
    pub warmup: Duration,
    /// OpenAI model name to put in the request body's `model` field.
    pub model: String,
    /// SSE streaming mode (sets `stream: true` in the request body and
    /// consumes the full SSE stream per request).
    pub streaming: bool,
    /// Optional Authorization header value.
    pub auth: Option<String>,
    /// Per-worker think time between consecutive requests. `None` = no
    /// think time (closed-loop tight loop).
    pub think_time: Option<Duration>,
}

impl HammerConfig {
    /// Build the OpenAI-shaped request body for this config.
    pub fn body_json(&self) -> String {
        let stream = if self.streaming { "true" } else { "false" };
        format!(
            r#"{{"model":"{model}","messages":[{{"role":"user","content":"hi"}}],"stream":{stream}}}"#,
            model = self.model,
        )
    }
}

#[derive(Debug)]
pub struct HammerResult {
    pub wall_clock: Duration,
    /// End-to-end (client-side) per-request latency in μs.
    pub total: Histogram<u64>,
    /// Gateway overhead (`total_us - mock_elapsed_us`) in μs.
    pub overhead: Histogram<u64>,
    pub ok: u64,
    pub err: u64,
    pub no_mock_header: u64,
    pub worker_init_errors: u64,
    pub worker_join_errors: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("histogram creation failed")]
    Histogram(#[from] hdrhistogram::errors::CreationError),
}

/// Run the hammer to completion using the caller-supplied persistent
/// `Client`. The Client is *not* dropped at the end — the caller owns it
/// and can reuse it for subsequent profile runs, which keeps the connection
/// pool warm and avoids TIME_WAIT churn between runs.
pub async fn run(client: Client, config: HammerConfig) -> Result<HammerResult, Error> {
    let target: Arc<str> = Arc::from(config.target.as_str());
    let body: Arc<String> = Arc::new(config.body_json());
    let auth: Arc<Option<String>> = Arc::new(config.auth.clone());
    let streaming = config.streaming;
    let think_time = config.think_time;

    let stop = Arc::new(AtomicBool::new(false));
    let warm = Arc::new(AtomicBool::new(false));

    let mut set: JoinSet<Result<WorkerResult, hdrhistogram::errors::CreationError>> =
        JoinSet::new();

    for _ in 0..config.concurrency {
        let client = client.clone();
        let target = target.clone();
        let body = body.clone();
        let auth = auth.clone();
        let stop = stop.clone();
        let warm = warm.clone();

        set.spawn(async move {
            run_worker(WorkerArgs {
                client,
                target,
                body,
                auth,
                streaming,
                think_time,
                stop,
                warm,
            })
            .await
        });
    }

    tokio::time::sleep(config.warmup).await;
    warm.store(true, Ordering::Relaxed);

    let start = Instant::now();
    tokio::time::sleep(config.duration).await;
    stop.store(true, Ordering::Relaxed);
    let wall_clock = start.elapsed();

    let mut total = new_hist()?;
    let mut overhead = new_hist()?;
    let mut ok = 0u64;
    let mut err = 0u64;
    let mut no_mock_header = 0u64;
    let mut worker_init_errors = 0u64;
    let mut worker_join_errors = 0u64;

    while let Some(joined) = set.join_next().await {
        match joined {
            Ok(Ok(w)) => {
                let _ = total.add(&w.total);
                let _ = overhead.add(&w.overhead);
                ok += w.ok;
                err += w.err;
                no_mock_header += w.no_mock_header;
            }
            Ok(Err(_)) => worker_init_errors += 1,
            Err(_) => worker_join_errors += 1,
        }
    }

    Ok(HammerResult {
        wall_clock,
        total,
        overhead,
        ok,
        err,
        no_mock_header,
        worker_init_errors,
        worker_join_errors,
    })
}

fn new_hist() -> Result<Histogram<u64>, hdrhistogram::errors::CreationError> {
    // 1 μs to 60 s, 3 significant figures.
    Histogram::<u64>::new_with_bounds(1, 60_000_000, 3)
}

struct WorkerResult {
    total: Histogram<u64>,
    overhead: Histogram<u64>,
    ok: u64,
    err: u64,
    no_mock_header: u64,
}

struct WorkerArgs {
    client: Client,
    target: Arc<str>,
    body: Arc<String>,
    auth: Arc<Option<String>>,
    streaming: bool,
    think_time: Option<Duration>,
    stop: Arc<AtomicBool>,
    warm: Arc<AtomicBool>,
}

async fn run_worker(args: WorkerArgs) -> Result<WorkerResult, hdrhistogram::errors::CreationError> {
    let WorkerArgs {
        client,
        target,
        body,
        auth,
        streaming,
        think_time,
        stop,
        warm,
    } = args;

    let mut total = new_hist()?;
    let mut overhead = new_hist()?;
    let mut ok = 0u64;
    let mut err = 0u64;
    let mut no_mock_header = 0u64;

    while !stop.load(Ordering::Relaxed) {
        let started = Instant::now();
        let mut req = client
            .post(target.as_ref())
            .header("content-type", "application/json")
            .body((*body).clone());
        if let Some(a) = auth.as_ref() {
            req = req.header("authorization", a);
        }

        // For streaming requests we measure end-to-end including the
        // full SSE consumption — that's the user-experienced latency
        // for a chat completion. For unary we just await the response
        // and the body is small anyway.
        let outcome = match req.send().await {
            Ok(resp) => {
                let mock_us: Option<u64> = resp
                    .headers()
                    .get(MOCK_ELAPSED_HEADER)
                    .and_then(|h| h.to_str().ok())
                    .and_then(|s| s.parse::<u64>().ok());
                // Drain the body. For SSE streams this awaits the whole
                // stream (which is the user-experienced latency); for unary
                // responses it's a single small read. Either way the
                // measurement includes the full response time.
                let _ = streaming; // kept on HammerConfig for clarity & body shape
                let drained = resp.bytes().await.is_ok();
                Some((drained, mock_us))
            }
            Err(_) => None,
        };
        let elapsed = started.elapsed();

        if warm.load(Ordering::Relaxed) {
            match outcome {
                Some((true, mock_us)) => {
                    let total_us = u64::try_from(elapsed.as_micros())
                        .unwrap_or(u64::MAX)
                        .max(1);
                    let _ = total.record(total_us);
                    if let Some(m) = mock_us {
                        let oh = total_us.saturating_sub(m).max(1);
                        let _ = overhead.record(oh);
                    } else {
                        no_mock_header += 1;
                    }
                    ok += 1;
                }
                _ => err += 1,
            }
        }

        if let Some(t) = think_time
            && !stop.load(Ordering::Relaxed)
        {
            tokio::time::sleep(t).await;
        }
    }

    Ok(WorkerResult {
        total,
        overhead,
        ok,
        err,
        no_mock_header,
    })
}
