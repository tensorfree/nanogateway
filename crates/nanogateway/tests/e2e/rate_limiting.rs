//! Rate-limiting end-to-end tests.
//!
//! These tests spawn the gateway as a subprocess against a real Valkey
//! container (brought up by `docker-compose.yml`'s `valkey` service) and a
//! local canned-genai upstream. They cover the high-level scenarios:
//!
//! - `requests_per_minute` exhausts → 429 + Retry-After + JSON body shape;
//! - `tokens_per_minute` post-debit overdrawing the bucket → subsequent
//!   request returns 429 (this is the spec's "we can overconsume tokens but
//!   the next request is rejected" guarantee);
//! - Multi-bucket atomicity: when one bucket exhausts, no bucket is
//!   consumed (otherwise small-cap rules would silently eat into large-cap
//!   ones).
//!
//! …plus targeted tests that exercise the Lua script's refill arithmetic by
//! pre-seeding Valkey with a stale `last_window_index`. These cover branches
//! the wall-clock tests above can't reach without sleeping a full window:
//!
//! - Refill on the existing-bucket path (`intervals_elapsed > 0` branch);
//! - Refill clamp at `capacity` after many idle intervals;
//! - Rollback-persists-refill: when an atomic batch is rejected, every
//!   bucket's refill is still written back so the next call doesn't
//!   double-refill.
//!
//! Each test calls `FLUSHDB` against Valkey first so bucket state from
//! earlier runs / earlier tests doesn't leak in. `NANOGATEWAY_VALKEY_URL`
//! must be set; see [`helpers::valkey_url`] for the assertion message.

use crate::helpers::{
    flush_valkey, http_client, start_canned_genai_upstream, start_gateway, start_mock_upstream,
    valkey_url_with_db, write_config,
};
use serde_json::Value as Json;
use std::time::Duration;

// Each rate-limit test runs against its own Valkey logical database so
// `FLUSHDB` and seeded keys can't leak across tests when cargo runs them in
// parallel. Numbers are assigned at compile time; both Valkey and Redis
// default to 16 logical DBs (0–15), so we stay well under the cap.
const DB_REQUESTS_BURST: u8 = 1;
const DB_TOKENS_OVERDRAW: u8 = 2;
const DB_MULTI_RULE_ATOMICITY: u8 = 3;
const DB_REFILL_BRINGS_BACK: u8 = 4;
const DB_REFILL_CLAMP: u8 = 5;
const DB_REJECTED_PERSISTS_REFILL: u8 = 6;
const DB_NO_PARSER_TOKENS_RULE: u8 = 7;
const DB_NO_PARSER_REQUESTS_RULE: u8 = 8;
const DB_STALE_CLOCK: u8 = 9;
const DB_DYNAMIC_CRED_FAILURE_NO_DEBIT: u8 = 10;

fn config_toml(mock_port: u16, extra_rules: &str) -> String {
    format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        otel_provider_name = "openai"
        special_routes = [{{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }}]

        [rate_limiting]
        enabled = true

        {extra_rules}
        "#,
    )
}

/// Body of a minimal OpenAI-shaped chat completion request. The canned
/// upstream reports `usage.prompt_tokens = 11, completion_tokens = 7` so a
/// `tokens_per_minute` cap below 18 will be over-consumed on the first call.
fn chat_completion_body() -> Json {
    serde_json::json!({
        "model": "gpt-4o-mini",
        "messages": [{"role": "user", "content": "hello"}],
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_per_minute_caps_burst_and_429s() {
    let valkey = valkey_url_with_db(DB_REQUESTS_BURST);
    flush_valkey(&valkey).await;

    let mock_port = start_canned_genai_upstream();
    let cfg = config_toml(
        mock_port,
        r#"[rate_limiting.rules.global]
           inference.requests_per_minute = 2
        "#,
    );
    let cfg_file = write_config(&cfg);
    let gw = start_gateway(
        Some(cfg_file.path()),
        vec![("NANOGATEWAY_VALKEY_URL", valkey.as_str())],
    );
    let base = gw.url("");

    // First two requests succeed (capacity = 2).
    for _ in 0..2 {
        let resp = http_client()
            .post(format!("{base}/v1/proxy/mock/v1/chat/completions"))
            .json(&chat_completion_body())
            .send()
            .await
            .expect("send");
        assert_eq!(resp.status(), 200, "first two requests must succeed");
    }

    // Third request: bucket is empty → 429 + body + Retry-After.
    let resp = http_client()
        .post(format!("{base}/v1/proxy/mock/v1/chat/completions"))
        .json(&chat_completion_body())
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 429);
    let retry_after = resp
        .headers()
        .get("retry-after")
        .expect("Retry-After header present")
        .to_str()
        .expect("ascii")
        .parse::<u64>()
        .expect("retry-after is a non-negative integer");
    assert!(
        (1..=60).contains(&retry_after),
        "Retry-After must be in (0, 60] for a minute window; got {retry_after}",
    );
    let body: Json = resp.json().await.expect("json body");
    let err = &body["error"];
    assert_eq!(
        err["message"],
        "rate limit exceeded for `rules.global.inference.requests_per_minute`",
    );
    assert_eq!(err["path"], "rules.global.inference.requests_per_minute");
    assert_eq!(err["resource"], "requests_per_minute");
    assert_eq!(err["limit"], 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn tokens_overdraw_then_next_request_429s() {
    let valkey = valkey_url_with_db(DB_TOKENS_OVERDRAW);
    flush_valkey(&valkey).await;

    let mock_port = start_canned_genai_upstream();
    // Cap = 1 token. The canned upstream returns 11+7 = 18 tokens of usage,
    // so the first request will succeed (balance > 0 at pre-check) and then
    // overdraw the bucket to ~-17 post-consume. Spec promise: the *next*
    // request 429s because pre-check sees balance ≤ 0.
    let cfg = config_toml(
        mock_port,
        r#"[rate_limiting.rules.global]
           inference.tokens_per_minute = 1
        "#,
    );
    let cfg_file = write_config(&cfg);
    let gw = start_gateway(
        Some(cfg_file.path()),
        vec![("NANOGATEWAY_VALKEY_URL", valkey.as_str())],
    );
    let base = gw.url("");

    // First request passes (balance = capacity = 1, post-check overdraws).
    let resp = http_client()
        .post(format!("{base}/v1/proxy/mock/v1/chat/completions"))
        .json(&chat_completion_body())
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 200, "first request must pass pre-check");
    // Drain the body so the post-consume background task gets a chance to
    // run before we send the next request. Without this we race the spawn.
    let _ = resp.text().await.expect("read body");
    // Brief wait for post_consume to finish writing back to Valkey.
    tokio::time::sleep(Duration::from_millis(250)).await;

    // Second request: pre-check sees balance ≤ 0 → 429.
    let resp = http_client()
        .post(format!("{base}/v1/proxy/mock/v1/chat/completions"))
        .json(&chat_completion_body())
        .send()
        .await
        .expect("send");
    assert_eq!(
        resp.status(),
        429,
        "after token over-consumption, next request must be rejected",
    );
    let body: Json = resp.json().await.expect("json body");
    let err = &body["error"];
    assert_eq!(
        err["message"],
        "rate limit exceeded for `rules.global.inference.tokens_per_minute`",
    );
    assert_eq!(err["path"], "rules.global.inference.tokens_per_minute");
    assert_eq!(err["resource"], "tokens_per_minute");
}

#[tokio::test(flavor = "multi_thread")]
async fn multi_rule_atomicity_no_partial_consume_on_exhaustion() {
    let valkey = valkey_url_with_db(DB_MULTI_RULE_ATOMICITY);
    flush_valkey(&valkey).await;

    let mock_port = start_canned_genai_upstream();
    // Two buckets in one bucket set: a tight global (cap 1) and a generous
    // provider-scoped (cap 100). Two requests in a row hit the tight rule's
    // limit on the second call. The generous bucket should NOT have been
    // debited for the rejected call — otherwise rate limiters silently leak
    // across rules.
    let cfg = config_toml(
        mock_port,
        r#"[rate_limiting.rules.global]
           inference.requests_per_minute = 1
           providers."mock".inference.requests_per_minute = 100
        "#,
    );
    let cfg_file = write_config(&cfg);
    let gw = start_gateway(
        Some(cfg_file.path()),
        vec![("NANOGATEWAY_VALKEY_URL", valkey.as_str())],
    );
    let base = gw.url("");

    // First request: both buckets at full, both succeed → tight = 0, generous = 99.
    let resp = http_client()
        .post(format!("{base}/v1/proxy/mock/v1/chat/completions"))
        .json(&chat_completion_body())
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 200);

    // Second request: tight bucket is empty → 429 from the tight rule.
    // Atomic consume means the generous bucket is *not* debited.
    let resp = http_client()
        .post(format!("{base}/v1/proxy/mock/v1/chat/completions"))
        .json(&chat_completion_body())
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 429);
    let body: Json = resp.json().await.expect("json body");
    assert_eq!(
        body["error"]["path"],
        "rules.global.inference.requests_per_minute",
    );

    // Inspect generous bucket directly via Valkey to verify it still has
    // 99 tokens (capacity 100 minus the 1 we successfully consumed on call
    // #1). If atomicity were broken the value would be 98 here.
    let client = redis::Client::open(valkey.as_str()).expect("open client");
    let mut conn = client
        .get_multiplexed_async_connection()
        .await
        .expect("connect");
    let generous_key =
        "nanogateway_rl:rules.global.providers.mock.inference.requests_per_minute:requests:minute";
    let balance: String = redis::cmd("HGET")
        .arg(generous_key)
        .arg("balance")
        .query_async(&mut conn)
        .await
        .expect("HGET balance");
    assert_eq!(
        balance, "99",
        "generous bucket must not be debited when the atomic consume fails",
    );
}

/// Current minute-aligned window index, as the gateway computes it via
/// `align::window_index(now_micros, Interval::Minute)`. Tests seed
/// `last_window_index` relative to this value so the Lua's refill arithmetic
/// is driven from a known starting point without sleeping.
fn current_minute_window_index() -> i64 {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock before epoch")
        .as_secs();
    // window_index for Interval::Minute is floor(now_micros / 60_000_000),
    // which equals floor(now_secs / 60).
    i64::try_from(secs / 60).expect("minute index fits in i64")
}

/// Seed an existing bucket hash. The Lua script's existing-bucket branch
/// triggers when `HMGET balance last_window_index` returns a non-`false`
/// first field — so we must set both fields. Values are stored as strings,
/// matching what the script writes via `tostring(...)`.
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

#[tokio::test(flavor = "multi_thread")]
async fn refill_brings_depleted_bucket_back_when_windows_have_elapsed() {
    let valkey = valkey_url_with_db(DB_REFILL_BRINGS_BACK);
    flush_valkey(&valkey).await;

    let client = redis::Client::open(valkey.as_str()).expect("open client");
    let mut conn = client
        .get_multiplexed_async_connection()
        .await
        .expect("connect");

    // Shorthand `= 1` means capacity = refill_rate = 1, so any positive
    // intervals_elapsed refills the bucket back to a full 1 token regardless
    // of how many minutes have ticked. This makes the assertion robust to
    // clock drift around the minute boundary between seeding and pre-check.
    let mock_port = start_canned_genai_upstream();
    let cfg = config_toml(
        mock_port,
        r#"[rate_limiting.rules.global]
           inference.requests_per_minute = 1
        "#,
    );
    let cfg_file = write_config(&cfg);
    let gw = start_gateway(
        Some(cfg_file.path()),
        vec![("NANOGATEWAY_VALKEY_URL", valkey.as_str())],
    );
    let base = gw.url("");

    // Pre-seed the bucket as empty, with last_window_index one window in the
    // past. The Lua script should see intervals_elapsed >= 1 and refill the
    // bucket before the consume check runs.
    let key = "nanogateway_rl:rules.global.inference.requests_per_minute:requests:minute";
    let seeded_idx = current_minute_window_index() - 1;
    seed_bucket(&mut conn, key, 0, seeded_idx).await;

    // Request must succeed — without refill the bucket would still be at 0
    // and we'd see a 429.
    let resp = http_client()
        .post(format!("{base}/v1/proxy/mock/v1/chat/completions"))
        .json(&chat_completion_body())
        .send()
        .await
        .expect("send");
    assert_eq!(
        resp.status(),
        200,
        "refill across window boundary should restore the bucket",
    );

    // Stored state: balance was refilled to capacity (1) then debited by 1.
    let balance: String = redis::cmd("HGET")
        .arg(key)
        .arg("balance")
        .query_async(&mut conn)
        .await
        .expect("HGET balance");
    assert_eq!(balance, "0", "post-debit balance should be 0");
    // last_window_index must have advanced past the seeded value, otherwise
    // the next call would re-refill the same window.
    let last_idx: String = redis::cmd("HGET")
        .arg(key)
        .arg("last_window_index")
        .query_async(&mut conn)
        .await
        .expect("HGET last_window_index");
    let last_idx: i64 = last_idx.parse().expect("last_window_index parses");
    assert!(
        last_idx > seeded_idx,
        "last_window_index must advance after a refill (was {seeded_idx}, now {last_idx})",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn refill_clamps_at_capacity_after_many_idle_intervals() {
    let valkey = valkey_url_with_db(DB_REFILL_CLAMP);
    flush_valkey(&valkey).await;

    let client = redis::Client::open(valkey.as_str()).expect("open client");
    let mut conn = client
        .get_multiplexed_async_connection()
        .await
        .expect("connect");

    // Expanded form: small capacity, modest refill. We seed with a stale
    // last_window_index 50 windows in the past — refill would add 50, but
    // the script clamps to capacity = 2. After the request debits 1, the
    // stored balance must be 1, not 49.
    let mock_port = start_canned_genai_upstream();
    let cfg = config_toml(
        mock_port,
        r#"[rate_limiting.rules.global]
           inference.requests_per_minute = { capacity = 2, refill_rate = 1 }
        "#,
    );
    let cfg_file = write_config(&cfg);
    let gw = start_gateway(
        Some(cfg_file.path()),
        vec![("NANOGATEWAY_VALKEY_URL", valkey.as_str())],
    );
    let base = gw.url("");

    let key = "nanogateway_rl:rules.global.inference.requests_per_minute:requests:minute";
    seed_bucket(&mut conn, key, 0, current_minute_window_index() - 50).await;

    let resp = http_client()
        .post(format!("{base}/v1/proxy/mock/v1/chat/completions"))
        .json(&chat_completion_body())
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 200);

    let balance: String = redis::cmd("HGET")
        .arg(key)
        .arg("balance")
        .query_async(&mut conn)
        .await
        .expect("HGET balance");
    assert_eq!(
        balance, "1",
        "refill must clamp at capacity (2) before the consume; 50*1 must not survive",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn rejected_atomic_batch_still_persists_refill_on_other_buckets() {
    let valkey = valkey_url_with_db(DB_REJECTED_PERSISTS_REFILL);
    flush_valkey(&valkey).await;

    let client = redis::Client::open(valkey.as_str()).expect("open client");
    let mut conn = client
        .get_multiplexed_async_connection()
        .await
        .expect("connect");

    // Two buckets in one bucket set. `tight` (global) is pinned empty with a
    // future last_window_index so refill never fires (intervals_elapsed < 0).
    // `relaxed` (provider-scoped) is seeded empty but stale, so it *would*
    // refill. The pre-check batch must reject because the tight bucket has
    // nothing — yet the relaxed bucket's refill must still be persisted,
    // otherwise the next call would refill from the same stale index and
    // effectively double-count.
    let mock_port = start_canned_genai_upstream();
    let cfg = config_toml(
        mock_port,
        r#"[rate_limiting.rules.global]
           inference.requests_per_minute = 1
           providers."mock".inference.requests_per_minute = { capacity = 10, refill_rate = 2 }
        "#,
    );
    let cfg_file = write_config(&cfg);
    let gw = start_gateway(
        Some(cfg_file.path()),
        vec![("NANOGATEWAY_VALKEY_URL", valkey.as_str())],
    );
    let base = gw.url("");

    let now_idx = current_minute_window_index();
    let tight_key = "nanogateway_rl:rules.global.inference.requests_per_minute:requests:minute";
    let relaxed_key =
        "nanogateway_rl:rules.global.providers.mock.inference.requests_per_minute:requests:minute";
    // tight: last index far in the future → intervals_elapsed < 0 → no refill.
    seed_bucket(&mut conn, tight_key, 0, now_idx + 10_000).await;
    // relaxed: 3 windows stale → refill would add 3 * 2 = 6 (under capacity 10).
    seed_bucket(&mut conn, relaxed_key, 0, now_idx - 3).await;

    let resp = http_client()
        .post(format!("{base}/v1/proxy/mock/v1/chat/completions"))
        .json(&chat_completion_body())
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 429);
    let body: Json = resp.json().await.expect("json body");
    assert_eq!(
        body["error"]["path"],
        "rules.global.inference.requests_per_minute",
    );

    // Core assertion: relaxed's refill was persisted even though the batch
    // was rejected. Tolerant of one window drift in either direction; the
    // property we actually care about is "refilled state was written, not
    // discarded."
    let relaxed_balance: String = redis::cmd("HGET")
        .arg(relaxed_key)
        .arg("balance")
        .query_async(&mut conn)
        .await
        .expect("HGET relaxed balance");
    let relaxed_balance: i64 = relaxed_balance.parse().expect("balance parses");
    assert!(
        relaxed_balance > 0 && relaxed_balance <= 10,
        "rejected atomic batch must still persist relaxed's refill \
         (expected balance in (0, 10], got {relaxed_balance})",
    );

    // tight was seeded with last_window_index = now_idx + 10_000, which is
    // exactly the stale-clock condition (the script's now_window_index is
    // below the stored value). The Lua script must PRESERVE last_window_index
    // in that case so a later monotonic-forward call doesn't double-refill
    // the same window. The balance still gets updated (no debit since the
    // batch was atomically rejected, but the script branch is the same path
    // a `force_consume` overdraw would take).
    let tight_last_idx: String = redis::cmd("HGET")
        .arg(tight_key)
        .arg("last_window_index")
        .query_async(&mut conn)
        .await
        .expect("HGET tight last_window_index");
    let tight_last_idx: i64 = tight_last_idx.parse().expect("parses");
    assert_eq!(
        tight_last_idx,
        now_idx + 10_000,
        "stale-clock guard must preserve tight's last_window_index when \
         now_idx < stored",
    );
}

/// End-to-end check for the stale-clock guard: when the bucket's stored
/// `last_window_index` is *ahead* of this gateway's clock (simulating a
/// peer with a faster clock having written the bucket), a request must
/// still serve, the balance must debit, but `last_window_index` must be
/// preserved at the higher value. The deeper Lua-script branch coverage
/// lives in `nanogateway-rate-limiting/tests/valkey_clock_skew.rs`; this
/// test just pins the HTTP wiring to that contract.
#[tokio::test(flavor = "multi_thread")]
async fn stale_clock_preserves_last_window_index() {
    let valkey = valkey_url_with_db(DB_STALE_CLOCK);
    flush_valkey(&valkey).await;

    let client = redis::Client::open(valkey.as_str()).expect("open client");
    let mut conn = client
        .get_multiplexed_async_connection()
        .await
        .expect("connect");

    let mock_port = start_canned_genai_upstream();
    let cfg = config_toml(
        mock_port,
        r#"[rate_limiting.rules.global]
           inference.requests_per_minute = 10
        "#,
    );
    let cfg_file = write_config(&cfg);
    let gw = start_gateway(
        Some(cfg_file.path()),
        vec![("NANOGATEWAY_VALKEY_URL", valkey.as_str())],
    );
    let base = gw.url("");

    // Pin the bucket's last_window_index five windows ahead of now. From
    // the gateway's POV this looks like a peer that ran ahead in time.
    // Balance is 3, so one request can still serve without refilling.
    let key = "nanogateway_rl:rules.global.inference.requests_per_minute:requests:minute";
    let stored_idx = current_minute_window_index() + 5;
    seed_bucket(&mut conn, key, 3, stored_idx).await;

    let resp = http_client()
        .post(format!("{base}/v1/proxy/mock/v1/chat/completions"))
        .json(&chat_completion_body())
        .send()
        .await
        .expect("send");
    assert_eq!(
        resp.status(),
        200,
        "stale-clock writer must still serve when the existing balance covers the request",
    );

    let last_idx: String = redis::cmd("HGET")
        .arg(key)
        .arg("last_window_index")
        .query_async(&mut conn)
        .await
        .expect("HGET last_window_index");
    assert_eq!(
        last_idx,
        stored_idx.to_string(),
        "stale-clock writer must NOT overwrite a higher stored last_window_index \
         (was {stored_idx}, found {last_idx})",
    );

    let balance: String = redis::cmd("HGET")
        .arg(key)
        .arg("balance")
        .query_async(&mut conn)
        .await
        .expect("HGET balance");
    assert_eq!(
        balance, "2",
        "stale writer must still debit from the existing balance (3 - 1)",
    );
}

/// Parse a single value from the rendered Prometheus exposition for the
/// `nanogateway_rate_limit_decisions_total` counter, selecting the line whose
/// label set contains `outcome="<outcome>"`. Returns `0` when the counter
/// hasn't been materialized (Prometheus counters are absent until first
/// increment) or when no matching line is found.
fn parse_decisions_counter(scrape: &str, outcome: &str) -> u64 {
    let needle = format!(r#"outcome="{outcome}""#);
    for line in scrape.lines() {
        if line.starts_with('#') {
            continue;
        }
        if !line.starts_with("nanogateway_rate_limit_decisions_total") {
            continue;
        }
        if !line.contains(&needle) {
            continue;
        }
        let Some((_, value)) = line.rsplit_once(' ') else {
            continue;
        };
        return value.trim().parse().unwrap_or(0);
    }
    0
}

/// Arm (c) of `rate_limiting::post_consume`: a `tokens_per_X` bucket matches
/// the request — so the ticket carries a token borrow — but the route has
/// no parser, so no usage is ever produced. Before the bypass fix the
/// ticket was silently dropped at end-of-scope; the post-fix behavior
/// surfaces the situation as a `post_consume_skipped_no_usage` counter +
/// warn so operators can alert on token-bucket leaks.
///
/// We exercise the no-parser path by aiming the request at a route that
/// doesn't match the provider's declared special route — the `mock`
/// upstream's catch-all handler still returns 200 so the response flows
/// through, but `response_parser` is `None` at the proxy and we take the
/// synchronous-post_consume branch.
#[tokio::test(flavor = "multi_thread")]
async fn no_parser_route_with_token_rule_emits_skipped_no_usage_metric() {
    let valkey = valkey_url_with_db(DB_NO_PARSER_TOKENS_RULE);
    flush_valkey(&valkey).await;

    let mock_port = start_mock_upstream();
    // Cap is high so balance > 0 on pre-check; we only care about the
    // post-consume branch behavior, not 429 enforcement.
    let cfg = config_toml(
        mock_port,
        r#"[rate_limiting.rules.global]
           inference.tokens_per_minute = 1000
        "#,
    );
    let cfg_file = write_config(&cfg);
    let gw = start_gateway(
        Some(cfg_file.path()),
        vec![("NANOGATEWAY_VALKEY_URL", valkey.as_str())],
    );
    let base = gw.url("");

    // `/v1/chat/completions` is the only special route declared — so any
    // other path forces `response_parser = None`. The mock's catch-all POST
    // handler returns {"ok": true} with 200.
    let resp = http_client()
        .post(format!("{base}/v1/proxy/mock/v1/embeddings"))
        .json(&serde_json::json!({"model": "anything", "input": "hi"}))
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 200, "no-parser route must still be proxied");
    let _ = resp.text().await.expect("read body");

    let scrape = http_client()
        .get(gw.admin_url("/metrics"))
        .send()
        .await
        .expect("scrape /metrics")
        .text()
        .await
        .expect("metrics body");

    assert_eq!(
        parse_decisions_counter(&scrape, "allowed"),
        1,
        "exactly one allowed pre-check should have fired: {scrape}",
    );
    assert_eq!(
        parse_decisions_counter(&scrape, "post_consume_skipped_no_usage"),
        1,
        "no-parser path with a tokens_per_X borrow must emit the skip \
         counter so operators can alert on bucket leaks: {scrape}",
    );
    // Sanity: no other decision arms should have fired.
    assert_eq!(parse_decisions_counter(&scrape, "exceeded"), 0);
    assert_eq!(parse_decisions_counter(&scrape, "backend_error"), 0);
    assert_eq!(parse_decisions_counter(&scrape, "post_consume_error"), 0);
}

/// Arm (d) of `rate_limiting::post_consume`: ticket has no token borrows
/// (only `requests_per_X` buckets matched), so post_consume must be a silent
/// no-op even on the no-parser path. Otherwise requests-only deployments
/// would emit a misleading "skipped_no_usage" warn on every request to a
/// route without a parser.
#[tokio::test(flavor = "multi_thread")]
async fn no_parser_route_with_requests_rule_does_not_emit_skipped_metric() {
    let valkey = valkey_url_with_db(DB_NO_PARSER_REQUESTS_RULE);
    flush_valkey(&valkey).await;

    let mock_port = start_mock_upstream();
    let cfg = config_toml(
        mock_port,
        r#"[rate_limiting.rules.global]
           inference.requests_per_minute = 1000
        "#,
    );
    let cfg_file = write_config(&cfg);
    let gw = start_gateway(
        Some(cfg_file.path()),
        vec![("NANOGATEWAY_VALKEY_URL", valkey.as_str())],
    );
    let base = gw.url("");

    let resp = http_client()
        .post(format!("{base}/v1/proxy/mock/v1/embeddings"))
        .json(&serde_json::json!({"model": "anything"}))
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 200);
    let _ = resp.text().await.expect("read body");

    let scrape = http_client()
        .get(gw.admin_url("/metrics"))
        .send()
        .await
        .expect("scrape /metrics")
        .text()
        .await
        .expect("metrics body");

    assert_eq!(parse_decisions_counter(&scrape, "allowed"), 1);
    assert_eq!(
        parse_decisions_counter(&scrape, "post_consume_skipped_no_usage"),
        0,
        "requests-only rule must NOT trip the skip counter on a no-parser \
         route — there's no token borrow to honor: {scrape}",
    );
}

/// Regression for PR #222 review: dynamic-credential rejection (401/400) must
/// run *before* `pre_check` so a request that fails dynamic-credential
/// validation doesn't burn the matching `requests_per_X` bucket. Without
/// this ordering a client can repeatedly send malformed
/// `nanogateway-dynamic-*` headers and exhaust the request quota while no
/// upstream call is ever made.
///
/// We send three back-to-back requests with no dynamic header against a
/// provider configured with `requests_per_minute = 1`; all three must return
/// 401, and the Valkey bucket key for the rule must not exist (the gateway
/// never reached `pre_check`).
#[tokio::test(flavor = "multi_thread")]
async fn dynamic_credential_failure_does_not_debit_requests_bucket() {
    let valkey = valkey_url_with_db(DB_DYNAMIC_CRED_FAILURE_NO_DEBIT);
    flush_valkey(&valkey).await;

    let mock_port = start_mock_upstream();
    // Bare-bones config: `mock` upstream + dynamic bearer credential + a
    // 1-rps global cap. The 1-rps cap is the trip-wire — if even one bad
    // request slipped past the auth gate into `pre_check`, the bucket key
    // would materialize in Valkey and the assertion below would fire.
    let cfg = format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        credentials = [{{ type = "bearer", source = "dynamic::api_key" }}]

        [rate_limiting]
        enabled = true

        [rate_limiting.rules.global]
        inference.requests_per_minute = 1
        "#,
    );
    let cfg_file = write_config(&cfg);
    let gw = start_gateway(
        Some(cfg_file.path()),
        vec![("NANOGATEWAY_VALKEY_URL", valkey.as_str())],
    );

    // Three requests, none of them carrying the expected
    // `nanogateway-dynamic-api_key` header. Each must 401 — and crucially,
    // none of them may debit the `requests_per_minute` bucket.
    for _ in 0..3 {
        let resp = http_client()
            .get(gw.url("/v1/proxy/mock/headers"))
            .send()
            .await
            .expect("send");
        assert_eq!(resp.status(), 401);
    }

    // The bucket key only exists after `pre_check` has touched it. If the
    // ordering regressed and `pre_check` ran before the dynamic-credential
    // gate, HEXISTS would return 1 here and the test would fail.
    let client = redis::Client::open(valkey.as_str()).expect("open client");
    let mut conn = client
        .get_multiplexed_async_connection()
        .await
        .expect("connect");
    let key = "nanogateway_rl:rules.global.inference.requests_per_minute:requests:minute";
    let exists: i64 = redis::cmd("EXISTS")
        .arg(key)
        .query_async(&mut conn)
        .await
        .expect("EXISTS");
    assert_eq!(
        exists, 0,
        "rate-limit bucket key must not exist after dynamic-credential \
         rejections — the auth gate must short-circuit before pre_check"
    );
}
