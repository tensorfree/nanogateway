//! Storage-backend trait for token-bucket consume / force-consume.
//!
//! Two methods cover the rate-limiter's needs:
//!
//! - [`RateLimitBackend::consume`] is *atomic, all-or-nothing*. It runs the
//!   pre-request check: each request asks to consume some amount against a
//!   bucket; if any bucket would go below zero, *none* of them are deducted
//!   and the caller learns which one failed. Used for `requests_per_X`
//!   (consume 1) and `tokens_per_X` (consume 0, just verifies balance > 0).
//!
//! - [`RateLimitBackend::force_consume`] is *per-key, allowed to overdraw*.
//!   Used after the upstream call when actual token usage is known. Tokens
//!   are debited even if it pushes the bucket negative — the spec calls this
//!   out explicitly ("we can overconsume tokens and cost").
//!
//! Both methods take pre-computed alignment math (`intervals_elapsed`,
//! `new_last_refilled_at_micros`) so the storage layer never has to do date
//! arithmetic. Calendar week/month support lives in `align.rs`.
//!
//! ## TTL
//!
//! Implementations should set a TTL on each bucket key of roughly
//! `max(2 * refill_interval, 48h)` so abandoned buckets are garbage-collected
//! without affecting active ones.

pub mod valkey;

use crate::align::AlignError;
use nanogateway_config::Interval;
use nanogateway_core::Resource;

/// A single bucket update inside an atomic `consume` batch.
#[derive(Debug, Clone)]
pub struct ConsumeRequest {
    /// Fully-qualified bucket key (see [`crate::scope::bucket_key`]).
    pub key: String,
    /// How many tickets to consume. `0` means "check balance > 0 but don't
    /// deduct" — used by `tokens_per_X` pre-checks.
    pub requested: u64,
    /// Bucket parameters and pre-computed refill math.
    pub bucket: BucketParams,
    /// Diagnostic context propagated back into [`ConsumeReceipt`] when the
    /// request fails so callers can build a useful 429 body.
    pub label: ConsumeLabel,
}

/// Identifies which bucket this consume request came from. Echoed back
/// inside [`ConsumeReceipt`] so the manager can translate a failure into a
/// user-facing `RateLimitError::Exceeded`. The `path` is the tree path
/// returned by [`crate::scope::MatchedBucket`] (e.g.
/// `"rules.workspaces.acme.inference.providers.openai.requests_per_minute"`).
#[derive(Debug, Clone)]
pub struct ConsumeLabel {
    pub path: String,
    pub resource: Resource,
    pub interval: Interval,
}

/// Bucket parameters and time-window math.
#[derive(Debug, Clone, Copy)]
pub struct BucketParams {
    pub capacity: u64,
    pub refill_rate: u64,
    /// Monotonic per-aligned-window index from [`crate::align::window_index`].
    /// Adjacent windows differ by 1, so the backend can compute
    /// `intervals_elapsed = now_window_index - stored_last_window_index`
    /// without any date arithmetic of its own.
    pub now_window_index: i64,
    /// TTL hint in seconds, used by the backend to bound storage growth.
    pub ttl_secs: u64,
}

/// Result of a `consume` call for one request.
#[derive(Debug, Clone)]
pub struct ConsumeReceipt {
    pub key: String,
    /// `true` if the request was satisfied. For an atomic `consume` call,
    /// either every receipt has `success = true` (and deductions happened)
    /// or every receipt has `success = false` (and no deductions happened).
    /// `force_consume` may yield mixed results: a per-key receipt always
    /// reports its own state.
    pub success: bool,
    /// Bucket balance after the refill (and after the consume, when
    /// `success = true`).
    pub remaining: u64,
    /// `true` when the backend detected `now_window_index <` the stored
    /// `last_window_index` for this bucket — i.e., this gateway's clock is
    /// behind a peer's. The consume still proceeds, but the bucket's
    /// `last_window_index` is preserved (not advanced) so a subsequent
    /// monotonic-forward call doesn't double-refill the same window.
    /// Diagnostic only; the manager doesn't branch on this.
    pub stale_clock: bool,
    /// Label echoed back from the request.
    pub label: ConsumeLabel,
}

#[derive(Debug, thiserror::Error)]
pub enum BackendError {
    /// The backend is unreachable or returned a connection-level error.
    /// Surfaced to the caller as fail-closed (503).
    #[error("rate-limit backend unavailable: {0}")]
    Unavailable(String),
    /// The backend executed a command but returned an unexpected response
    /// (script error, malformed reply, type mismatch). Treated the same as
    /// Unavailable from the caller's perspective.
    #[error("rate-limit backend error: {0}")]
    Other(String),
}

impl From<AlignError> for BackendError {
    fn from(e: AlignError) -> Self {
        BackendError::Other(format!("align: {e}"))
    }
}

/// A pluggable storage backend for token-bucket state. Two impls planned:
/// Valkey (this stack, also speaks Redis-compatible protocol) and Postgres
/// (follow-up).
pub trait RateLimitBackend: Send + Sync {
    /// Atomic, all-or-nothing consume across every request in the batch.
    ///
    /// On success: every receipt has `success = true` and every bucket has
    /// been debited by `requested` (refill applied first).
    ///
    /// On rejection: every receipt has `success = false` and *no* bucket
    /// is debited. The receipt with `success = false` and the lowest
    /// `remaining` value tells the caller which rule blocked the request.
    fn consume(
        &self,
        requests: Vec<ConsumeRequest>,
    ) -> impl std::future::Future<Output = Result<Vec<ConsumeReceipt>, BackendError>> + Send;

    /// Per-key consume that is allowed to overdraw the bucket (balance can
    /// go negative). Used post-request once actual token usage is known.
    /// Returns one receipt per request; the operation never fails on
    /// "insufficient balance" — only on backend errors.
    fn force_consume(
        &self,
        requests: Vec<ConsumeRequest>,
    ) -> impl std::future::Future<Output = Result<Vec<ConsumeReceipt>, BackendError>> + Send;
}
