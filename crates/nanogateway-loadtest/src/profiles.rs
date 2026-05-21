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
    duration: Duration::from_secs(10),
    warmup: Duration::from_secs(2),
};

/// 10K simultaneous LLM calls in flight, 500 ms upstream — realistic steady
/// state, unary responses. p99 here is user-experienced latency.
pub const STEADY_IN_FLIGHT_10K: Profile = Profile {
    name: "steady_in_flight_10k",
    description: "10K calls in flight; 500 ms upstream; unary — user-experienced p99.",
    concurrency: 10_000,
    think_time: None,
    mock_sleep: Some(Duration::from_millis(500)),
    streaming: false,
    duration: Duration::from_secs(15),
    warmup: Duration::from_secs(3),
};

/// 10K SSE streams in flight, 500 ms upstream — the realistic LLM mode.
/// Stresses the gateway's streaming path (response tee, span recording,
/// chunk forwarding), not its unary path.
pub const STREAMING_IN_FLIGHT_10K: Profile = Profile {
    name: "streaming_in_flight_10k",
    description: "10K SSE streams in flight; 500 ms upstream — streaming path stress.",
    concurrency: 10_000,
    think_time: None,
    mock_sleep: Some(Duration::from_millis(500)),
    streaming: true,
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
    duration: Duration::from_secs(15),
    warmup: Duration::from_secs(3),
};

/// All profiles, in the order the bench runs them. Add new profiles here;
/// nothing else needs to change.
pub const ALL: &[&Profile] = &[
    &FLOOR_OVERHEAD,
    &THROUGHPUT_CEILING,
    &STEADY_IN_FLIGHT_10K,
    &STREAMING_IN_FLIGHT_10K,
    &MANY_USERS_FEW_RPS,
];
