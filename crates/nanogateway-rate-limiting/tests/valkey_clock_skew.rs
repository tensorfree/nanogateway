#![expect(clippy::expect_used, clippy::print_stderr)]
#![expect(
    clippy::disallowed_methods,
    reason = "integration test reads live `NANOGATEWAY_VALKEY_URL` to find the test Valkey instance"
)]

//! Integration tests for `ValkeyBackend`'s clock-skew handling. They run the
//! real Lua script against a real Valkey (or Redis) and assert that:
//!
//! 1. Monotonic-forward calls refill normally and persist `last_window_index`.
//! 2. A caller whose `now_window_index` is below the stored
//!    `last_window_index` ("stale clock") can still consume from the existing
//!    balance — but doesn't refill, and doesn't overwrite the stored index.
//! 3. After a stale window, the bucket recovers cleanly once the caller's
//!    clock crosses the stored index again.
//! 4. Mixed batches handle each key independently — one stale and one fresh
//!    in the same `consume` call don't cross-contaminate.
//! 5. `force_consume` honours the stale-clock branch identically (allowed to
//!    overdraw, last_window_index preserved).
//!
//! Skipped when `NANOGATEWAY_VALKEY_URL` is unset so `cargo test` stays
//! green in environments without a Valkey instance — same convention the
//! gateway crate's e2e tests use (see
//! `crates/nanogateway/tests/e2e/helpers.rs::valkey_url`). Each test runs on
//! its own logical database to keep parallel `cargo test` runs isolated.

use nanogateway_config::{Interval, Resource};
use nanogateway_rate_limiting::backend::valkey::{ValkeyBackend, ValkeyConnectOptions};
use nanogateway_rate_limiting::{BucketParams, ConsumeLabel, ConsumeRequest, RateLimitBackend};
use redis::AsyncCommands;

/// DB number assignments. Picked above the gateway crate's e2e tests (which
/// use 1–7) so a developer running both suites against the same instance
/// doesn't see cross-test clobbering.
const DB_MONOTONIC_BASELINE: u8 = 11;
const DB_STALE_SKIPS_REFILL: u8 = 12;
const DB_RECOVERY_AFTER_STALE: u8 = 13;
const DB_MIXED_BATCH: u8 = 14;
const DB_FORCE_CONSUME_STALE: u8 = 15;

fn valkey_base_url() -> Option<String> {
    let url = std::env::var("NANOGATEWAY_VALKEY_URL").ok()?;
    if url.is_empty() { None } else { Some(url) }
}

fn url_with_db(base: &str, db: u8) -> String {
    let trimmed = base.trim_end_matches(|c: char| c.is_ascii_digit());
    let trimmed = trimmed.trim_end_matches('/');
    format!("{trimmed}/{db}")
}

async fn connect(url: &str) -> ValkeyBackend {
    ValkeyBackend::connect(&ValkeyConnectOptions {
        url: url.to_owned(),
        pool_size: 1,
        command_timeout_ms: 2_000,
    })
    .await
    .expect("connect to valkey")
}

async fn open_raw(url: &str) -> redis::aio::MultiplexedConnection {
    let client = redis::Client::open(url).expect("open client");
    client
        .get_multiplexed_async_connection()
        .await
        .expect("raw connection")
}

async fn flushdb(conn: &mut redis::aio::MultiplexedConnection) {
    let _: () = redis::cmd("FLUSHDB")
        .query_async(conn)
        .await
        .expect("FLUSHDB");
}

async fn seed_bucket(
    conn: &mut redis::aio::MultiplexedConnection,
    key: &str,
    balance: i64,
    last_window_index: i64,
) {
    let _: () = redis::cmd("HSET")
        .arg(key)
        .arg("balance")
        .arg(balance.to_string())
        .arg("last_window_index")
        .arg(last_window_index.to_string())
        .query_async(conn)
        .await
        .expect("HSET seed");
}

async fn read_field(
    conn: &mut redis::aio::MultiplexedConnection,
    key: &str,
    field: &str,
) -> Option<String> {
    conn.hget(key, field).await.expect("HGET")
}

fn label(path: &str) -> ConsumeLabel {
    ConsumeLabel {
        path: path.to_owned(),
        resource: Resource::Requests,
        interval: Interval::Minute,
    }
}

fn request(key: &str, requested: u64, now_idx: i64) -> ConsumeRequest {
    ConsumeRequest {
        key: key.to_owned(),
        requested,
        bucket: BucketParams {
            capacity: 10,
            refill_rate: 5,
            now_window_index: now_idx,
            ttl_secs: 3600,
        },
        label: label("test_rule"),
    }
}

/// Pulls `NANOGATEWAY_VALKEY_URL` from the env and pins this test to `db`.
/// Returns `None` when the env var is unset so the caller can skip cleanly.
async fn setup(db: u8) -> Option<(ValkeyBackend, redis::aio::MultiplexedConnection, String)> {
    let url = url_with_db(&valkey_base_url()?, db);
    let mut raw = open_raw(&url).await;
    flushdb(&mut raw).await;
    let backend = connect(&url).await;
    Some((backend, raw, url))
}

#[tokio::test(flavor = "multi_thread")]
async fn monotonic_refill_baseline() {
    let Some((backend, mut raw, _url)) = setup(DB_MONOTONIC_BASELINE).await else {
        eprintln!("skipping: NANOGATEWAY_VALKEY_URL unset");
        return;
    };
    let key = "rl_test:monotonic";
    // Seed a depleted bucket at window N. The next call at N+1 must refill
    // by exactly `refill_rate = 5` and then debit 1.
    seed_bucket(&mut raw, key, 0, 100).await;

    let receipts = backend
        .consume(vec![request(key, 1, 101)])
        .await
        .expect("consume");
    assert_eq!(receipts.len(), 1);
    assert!(receipts[0].success);
    assert!(
        !receipts[0].stale_clock,
        "monotonic forward must not be stale"
    );
    assert_eq!(receipts[0].remaining, 4, "5 refilled - 1 debited");

    assert_eq!(
        read_field(&mut raw, key, "balance").await.as_deref(),
        Some("4"),
    );
    assert_eq!(
        read_field(&mut raw, key, "last_window_index")
            .await
            .as_deref(),
        Some("101"),
        "monotonic-forward call must advance last_window_index",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn stale_clock_skips_refill_and_keeps_last_idx() {
    let Some((backend, mut raw, _url)) = setup(DB_STALE_SKIPS_REFILL).await else {
        eprintln!("skipping: NANOGATEWAY_VALKEY_URL unset");
        return;
    };
    let key = "rl_test:stale";
    // Stored last_window_index = 100; we'll call with now_idx = 99 (the
    // slow-gateway scenario). Existing balance is 5 — peer has already
    // refilled, so we can still consume from it.
    seed_bucket(&mut raw, key, 5, 100).await;

    let receipts = backend
        .consume(vec![request(key, 2, 99)])
        .await
        .expect("consume");
    assert_eq!(receipts.len(), 1);
    assert!(receipts[0].success);
    assert!(receipts[0].stale_clock, "now_idx < stored must flag stale");
    assert_eq!(receipts[0].remaining, 3, "5 - 2; no refill applied");

    // Critical: last_window_index must be preserved at 100 so a subsequent
    // fast-gateway call at now_idx=101 only counts 1 window of refill, not 2.
    assert_eq!(
        read_field(&mut raw, key, "last_window_index")
            .await
            .as_deref(),
        Some("100"),
        "stale writer must NOT overwrite last_window_index",
    );
    assert_eq!(
        read_field(&mut raw, key, "balance").await.as_deref(),
        Some("3"),
        "balance reflects the debit but not a refill",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn recovery_after_stale_advances_normally() {
    let Some((backend, mut raw, _url)) = setup(DB_RECOVERY_AFTER_STALE).await else {
        eprintln!("skipping: NANOGATEWAY_VALKEY_URL unset");
        return;
    };
    let key = "rl_test:recovery";
    seed_bucket(&mut raw, key, 3, 100).await;

    // Stale call: now_idx=99, debits 1 from balance=3 → balance=2,
    // last_window_index stays at 100.
    let _ = backend
        .consume(vec![request(key, 1, 99)])
        .await
        .expect("stale consume");
    assert_eq!(
        read_field(&mut raw, key, "last_window_index")
            .await
            .as_deref(),
        Some("100"),
    );

    // Fast call: now_idx=101 crosses the stored index by 1 window → refill
    // by refill_rate=5 (capped at capacity=10), then debit 1.
    let receipts = backend
        .consume(vec![request(key, 1, 101)])
        .await
        .expect("fast consume");
    assert!(receipts[0].success);
    assert!(!receipts[0].stale_clock);
    // 2 + 5 refill (one window) - 1 debit = 6
    assert_eq!(receipts[0].remaining, 6);
    assert_eq!(
        read_field(&mut raw, key, "last_window_index")
            .await
            .as_deref(),
        Some("101"),
        "monotonic-forward call after stale must resume advancing the index",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn mixed_batch_one_stale_one_fresh() {
    let Some((backend, mut raw, _url)) = setup(DB_MIXED_BATCH).await else {
        eprintln!("skipping: NANOGATEWAY_VALKEY_URL unset");
        return;
    };
    let stale_key = "rl_test:mixed:stale";
    let fresh_key = "rl_test:mixed:fresh";
    seed_bucket(&mut raw, stale_key, 7, 100).await;
    seed_bucket(&mut raw, fresh_key, 7, 50).await;

    // One batch: stale_key with now_idx=99, fresh_key with now_idx=51.
    let receipts = backend
        .consume(vec![request(stale_key, 1, 99), request(fresh_key, 1, 51)])
        .await
        .expect("consume");
    assert_eq!(receipts.len(), 2);
    assert!(receipts[0].success && receipts[1].success);
    assert!(receipts[0].stale_clock, "first key must be flagged stale");
    assert!(
        !receipts[1].stale_clock,
        "second key must not be flagged stale"
    );

    // Stale key's index preserved.
    assert_eq!(
        read_field(&mut raw, stale_key, "last_window_index")
            .await
            .as_deref(),
        Some("100"),
    );
    // Fresh key's index advanced.
    assert_eq!(
        read_field(&mut raw, fresh_key, "last_window_index")
            .await
            .as_deref(),
        Some("51"),
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn force_consume_stale_overdraws_balance_preserves_index() {
    let Some((backend, mut raw, _url)) = setup(DB_FORCE_CONSUME_STALE).await else {
        eprintln!("skipping: NANOGATEWAY_VALKEY_URL unset");
        return;
    };
    let key = "rl_test:force_stale";
    // Tiny balance, large debit: force_consume goes negative.
    seed_bucket(&mut raw, key, 2, 100).await;

    let receipts = backend
        .force_consume(vec![request(key, 10, 99)])
        .await
        .expect("force_consume");
    assert_eq!(receipts.len(), 1);
    assert!(receipts[0].success, "force_consume always reports success");
    assert!(receipts[0].stale_clock);
    // remaining clamps at 0 for negative balances; that's a script
    // contract, not a Rust one.
    assert_eq!(receipts[0].remaining, 0);

    assert_eq!(
        read_field(&mut raw, key, "balance").await.as_deref(),
        Some("-8"),
        "force_consume must debit even on stale clock",
    );
    assert_eq!(
        read_field(&mut raw, key, "last_window_index")
            .await
            .as_deref(),
        Some("100"),
        "stale force_consume must preserve last_window_index",
    );
}
