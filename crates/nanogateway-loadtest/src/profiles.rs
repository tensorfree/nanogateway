//! Named test profiles for the bench. Each profile names a specific question
//! to answer ("what's the floor overhead?", "what does p99 look like with
//! 10K SSE streams in flight?").
//!
//! ## Adding a new profile
//!
//! 1. Define a `const NEW_PROFILE: Profile = Profile { ... };` in this file.
//! 2. Add it to [`ALL`].
//!
//! The bench iterates [`ALL`] mechanically — no other code changes required.
//! Profile names are stable strings so CI regression tracking can compare
//! apples to apples across runs.

use std::time::Duration;

/// One named scenario the bench drives end-to-end against the in-process
/// gateway.
pub struct Profile {
    /// Stable identifier. Do not rename without breaking CI continuity.
    pub name: &'static str,
    /// One-sentence description of the question this profile answers.
    pub description: &'static str,
    /// Concurrent in-flight workers (closed-loop).
    pub concurrency: usize,
    /// Per-worker delay between consecutive requests. `None` = no think time.
    pub think_time: Option<Duration>,
    /// Per-request sleep inside the mock upstream. `None` = no upstream wait.
    pub mock_sleep: Option<Duration>,
    /// Use SSE streaming (`stream: true` in the request body) rather than
    /// unary JSON. SSE is the default mode for production LLM chat traffic
    /// so we want at least one streaming profile in the catalog.
    pub streaming: bool,
    /// Configure the gateway with `special_routes = [openai_v1_chat_completions]`
    /// so the response-tee + body-parse pipeline runs. Disable to A/B-test
    /// how much overhead that pipeline contributes vs blind-proxy.
    pub special_routes: bool,
    /// Measurement window per profile.
    pub duration: Duration,
    /// Warmup window per profile (samples discarded).
    pub warmup: Duration,
}

/// Irreducible per-request cost. Tiny load, no upstream wait — the floor.
pub const FLOOR_OVERHEAD: Profile = Profile {
    name: "floor_overhead",
    description: "Irreducible per-request cost; tiny load, no upstream wait, unary.",
    concurrency: 10,
    think_time: None,
    mock_sleep: None,
    streaming: false,
    special_routes: true,
    duration: Duration::from_secs(10),
    warmup: Duration::from_secs(2),
};

/// Max rps per gateway instance when not waiting on upstream. Unary.
pub const THROUGHPUT_CEILING: Profile = Profile {
    name: "throughput_ceiling",
    description: "Max rps per gateway instance; no upstream wait, unary.",
    concurrency: 1_000,
    think_time: None,
    mock_sleep: None,
    streaming: false,
    special_routes: true,
    duration: Duration::from_secs(10),
    warmup: Duration::from_secs(2),
};

/// Burst load: 5K closed-loop workers, no think time, 500 ms upstream.
/// Probes how the gateway scales with sustained high concurrency without
/// the burst-mitigating effect of think time. (10K closed-loop saturates
/// inbound state on a single instance — that's beyond what real traffic
/// shapes produce per-gateway-instance, so we measure at 5K instead.)
pub const BURST_5K: Profile = Profile {
    name: "burst_5k",
    description: "5K closed-loop, no think time, 500 ms upstream — sustained burst.",
    concurrency: 5_000,
    think_time: None,
    mock_sleep: Some(Duration::from_millis(500)),
    streaming: false,
    special_routes: true,
    duration: Duration::from_secs(15),
    warmup: Duration::from_secs(3),
};

/// Same shape as [`BURST_5K`] but with `special_routes` disabled, so the
/// gateway's response-tee + body-parse pipeline does NOT run. A/B-pair with
/// `BURST_5K` to isolate how much of the burst-load overhead comes from
/// the OTel-extraction pipeline (which currently runs even without an OTel
/// subscriber installed, as long as the route is configured).
pub const PASSTHROUGH_BURST_5K: Profile = Profile {
    name: "passthrough_burst_5k",
    description: "5K closed-loop, no think time, 500 ms upstream, no special_routes — blind-proxy A/B vs burst_5k.",
    concurrency: 5_000,
    think_time: None,
    mock_sleep: Some(Duration::from_millis(500)),
    streaming: false,
    special_routes: false,
    duration: Duration::from_secs(15),
    warmup: Duration::from_secs(3),
};

/// 10K users at ~1 req/s each, 500 ms upstream, **SSE streaming** — the
/// streaming-path version of [`MANY_USERS_FEW_RPS`]. Streaming is the
/// default mode for real LLM chat traffic, so we need at least one
/// streaming profile at realistic concurrency. (10K closed-loop SSE — no
/// think time — saturated the gateway's per-task state at this
/// concurrency; with think time the in-flight load is ~3.3K, which is in
/// the working range.)
pub const STREAMING_USERS: Profile = Profile {
    name: "streaming_users",
    description: "10K users at 1 req/s each, 500 ms upstream, SSE — streaming under realistic load.",
    concurrency: 10_000,
    think_time: Some(Duration::from_secs(1)),
    mock_sleep: Some(Duration::from_millis(500)),
    streaming: true,
    special_routes: true,
    duration: Duration::from_secs(15),
    warmup: Duration::from_secs(3),
};

/// 10K users at ~1 req/s each, 500 ms upstream — the actual enterprise
/// customer pattern: many users with sparse traffic.
pub const MANY_USERS_FEW_RPS: Profile = Profile {
    name: "many_users_few_rps",
    description: "10K users at 1 req/s each; 500 ms upstream; unary.",
    concurrency: 10_000,
    think_time: Some(Duration::from_secs(1)),
    mock_sleep: Some(Duration::from_millis(500)),
    streaming: false,
    special_routes: true,
    duration: Duration::from_secs(15),
    warmup: Duration::from_secs(3),
};

/// All profiles, in the order the bench runs them. Add new profiles here;
/// nothing else needs to change.
pub const ALL: &[&Profile] = &[
    &FLOOR_OVERHEAD,
    &THROUGHPUT_CEILING,
    &BURST_5K,
    &PASSTHROUGH_BURST_5K,
    &STREAMING_USERS,
    &MANY_USERS_FEW_RPS,
];
