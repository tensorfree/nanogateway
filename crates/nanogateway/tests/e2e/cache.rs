//! Inference-cache end-to-end tests.
//!
//! Each test spawns the gateway as a subprocess against a real Valkey
//! container (brought up by `docker-compose.yml`'s `valkey` service) and a
//! local `start_status_mock_upstream` whose attempt counter lets us assert
//! whether a given request actually hit upstream.
//!
//! Covered scenarios:
//!
//! - Cold miss populates the cache; an identical follow-up request is
//!   served from cache and does not re-hit upstream.
//! - `nanogateway-disable-caching: 1` skips both the READ (re-hits
//!   upstream even when a cached entry exists) and the WRITE (a bypassed
//!   miss leaves no entry behind).
//!
//! Each test runs against its own Valkey logical DB so `FLUSHDB` and
//! seeded keys can't leak across parallel runs. `NANOGATEWAY_VALKEY_URL`
//! must be set; see [`helpers::valkey_url`] for the assertion message.

use crate::helpers::{
    flush_valkey, http_client, start_gateway, start_status_mock_upstream, valkey_url_with_db,
    write_config,
};
use serde_json::Value as Json;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

const DB_CACHE_HIT: u8 = 10;
const DB_CACHE_BYPASS: u8 = 11;
const DB_CACHE_DYNAMIC_TENANT: u8 = 12;

fn config_toml(mock_port: u16) -> String {
    format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        otel_provider_name = "openai"
        special_routes = [{{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }}]

        [cache]
        enabled = true
        "#,
    )
}

fn chat_body(content: &str) -> Json {
    serde_json::json!({
        "model": "gpt-4o-mini",
        "messages": [{"role": "user", "content": content}],
    })
}

fn canned_response() -> Json {
    serde_json::json!({
        "id": "chatcmpl-cache-mock",
        "object": "chat.completion",
        "model": "gpt-4o-mini",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "hi"},
            "finish_reason": "stop",
        }],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
    })
}

/// Poll Valkey's `DBSIZE` until it reaches `expected_keys` or `timeout`
/// elapses. The cache write is spawned post-response (so the client's
/// `.send()` returns before the entry lands in Valkey); polling instead
/// of sleeping keeps the test fast on a hot machine and robust on a slow
/// CI runner.
async fn wait_for_cache_size(valkey_url: &str, expected_keys: u64, timeout: Duration) {
    let client = redis::Client::open(valkey_url).expect("open redis client");
    let mut conn = client
        .get_multiplexed_async_connection()
        .await
        .expect("connect to valkey");
    let deadline = Instant::now() + timeout;
    loop {
        let size: u64 = redis::cmd("DBSIZE")
            .query_async(&mut conn)
            .await
            .expect("DBSIZE");
        if size >= expected_keys {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "cache did not reach {expected_keys} keys within {timeout:?} (last DBSIZE={size})",
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn cache_hit_avoids_upstream() {
    let valkey = valkey_url_with_db(DB_CACHE_HIT);
    flush_valkey(&valkey).await;

    let (mock_port, attempts) = start_status_mock_upstream(200, vec![], canned_response());
    let cfg_file = write_config(&config_toml(mock_port));
    let gw = start_gateway(
        Some(cfg_file.path()),
        vec![("NANOGATEWAY_VALKEY_URL", valkey.as_str())],
    );
    let url = gw.url("/v1/proxy/mock/v1/chat/completions");
    let body = chat_body("first");

    // Cold miss → upstream answers and the gateway writes to cache.
    let resp = http_client()
        .post(&url)
        .json(&body)
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 200);
    let _ = resp.text().await.expect("drain body");
    assert_eq!(
        attempts.load(Ordering::Relaxed),
        1,
        "cold miss must hit upstream exactly once",
    );
    wait_for_cache_size(&valkey, 1, Duration::from_secs(2)).await;

    // Identical follow-up: cache hit → upstream is not touched.
    let resp = http_client()
        .post(&url)
        .json(&body)
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 200);
    let _ = resp.text().await.expect("drain body");
    assert_eq!(
        attempts.load(Ordering::Relaxed),
        1,
        "cache hit must short-circuit upstream",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn disable_caching_header_bypasses_read_and_write() {
    let valkey = valkey_url_with_db(DB_CACHE_BYPASS);
    flush_valkey(&valkey).await;

    let (mock_port, attempts) = start_status_mock_upstream(200, vec![], canned_response());
    let cfg_file = write_config(&config_toml(mock_port));
    let gw = start_gateway(
        Some(cfg_file.path()),
        vec![("NANOGATEWAY_VALKEY_URL", valkey.as_str())],
    );
    let url = gw.url("/v1/proxy/mock/v1/chat/completions");
    let body = chat_body("bypass-target");

    // Bypass on a cold cache: upstream answers, but no write happens.
    let resp = http_client()
        .post(&url)
        .header("nanogateway-disable-caching", "1")
        .json(&body)
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 200);
    let _ = resp.text().await.expect("drain body");
    assert_eq!(attempts.load(Ordering::Relaxed), 1);

    // Identical body, no bypass: must also miss — proves the prior
    // bypassed request did not populate the cache.
    let resp = http_client()
        .post(&url)
        .json(&body)
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 200);
    let _ = resp.text().await.expect("drain body");
    assert_eq!(
        attempts.load(Ordering::Relaxed),
        2,
        "bypassed miss must not have written to cache",
    );
    wait_for_cache_size(&valkey, 1, Duration::from_secs(2)).await;

    // Bypass with the entry now populated: must still hit upstream —
    // proves the bypass header skips the cache READ.
    let resp = http_client()
        .post(&url)
        .header("nanogateway-disable-caching", "1")
        .json(&body)
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 200);
    let _ = resp.text().await.expect("drain body");
    assert_eq!(
        attempts.load(Ordering::Relaxed),
        3,
        "bypass must skip the cache READ even when an entry exists",
    );
}

/// Two callers using different `dynamic::` secrets but byte-identical
/// request bodies must NOT share a cache entry. The dynamic-credential
/// header is the per-tenant identity for this provider; without it
/// entering the cache key, tenant A's cached response would be served
/// to tenant B on tenant B's first request — a cross-tenant read.
#[tokio::test(flavor = "multi_thread")]
async fn dynamic_credential_isolates_tenants_in_cache() {
    let valkey = valkey_url_with_db(DB_CACHE_DYNAMIC_TENANT);
    flush_valkey(&valkey).await;

    let (mock_port, attempts) = start_status_mock_upstream(200, vec![], canned_response());
    let cfg = format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        otel_provider_name = "openai"
        credentials = [{{ type = "bearer", source = "dynamic::api_key" }}]
        special_routes = [{{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }}]

        [cache]
        enabled = true
        "#,
    );
    let cfg_file = write_config(&cfg);
    let gw = start_gateway(
        Some(cfg_file.path()),
        vec![("NANOGATEWAY_VALKEY_URL", valkey.as_str())],
    );
    let url = gw.url("/v1/proxy/mock/v1/chat/completions");
    let body = chat_body("isolation");

    // Tenant A's first request: cold miss, populates cache under A's key.
    let resp = http_client()
        .post(&url)
        .header("nanogateway-dynamic-api_key", "sk-tenant-a")
        .json(&body)
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 200);
    let _ = resp.text().await.expect("drain body");
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
    wait_for_cache_size(&valkey, 1, Duration::from_secs(2)).await;

    // Tenant B's first request, identical body but different dynamic
    // secret: must MISS (not see A's response) and hit upstream.
    let resp = http_client()
        .post(&url)
        .header("nanogateway-dynamic-api_key", "sk-tenant-b")
        .json(&body)
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 200);
    let _ = resp.text().await.expect("drain body");
    assert_eq!(
        attempts.load(Ordering::Relaxed),
        2,
        "tenant B must not be served from tenant A's cache entry",
    );
    wait_for_cache_size(&valkey, 2, Duration::from_secs(2)).await;

    // Tenant A repeats: must HIT (no new upstream call) — proves A's
    // entry is still keyed correctly and reachable.
    let resp = http_client()
        .post(&url)
        .header("nanogateway-dynamic-api_key", "sk-tenant-a")
        .json(&body)
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 200);
    let _ = resp.text().await.expect("drain body");
    assert_eq!(
        attempts.load(Ordering::Relaxed),
        2,
        "tenant A's repeat must be served from cache",
    );
}
