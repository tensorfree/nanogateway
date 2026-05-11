//! End-to-end coverage for the rate-limit plugin landing through the new
//! plugin chain. The gateway is configured with the mock upstream from
//! [`crate::helpers::start_mock_upstream`] and a single rate-limit rule
//! gates `/mock/echo` to 3 requests / minute globally; the 4th request
//! gets HTTP 429 with the rate-limit headers we render in
//! `nanogateway_plugin_ratelimit::plugin`.

use super::helpers::{http_client, start_gateway, start_mock_upstream, write_config};

#[tokio::test]
async fn rate_limit_blocks_after_threshold() {
    let mock_port = start_mock_upstream();

    // One global rule: 3 requests / 60 s on `/mock/echo`. `applies_when`
    // matches the path so health checks and unrelated routes don't burn
    // the budget. `scope_key = "global"` collapses every caller into the
    // same counter — fine for a unit-style e2e, identity-aware scoping is
    // covered by the unit tests in `nanogateway-plugin-ratelimit`.
    let toml_src = format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false

        [plugins.ratelimit_standard]
        fail_mode = "fail_open"

        [[plugins.ratelimit_standard.rules]]
        name = "echo_global"
        scope_key = '"global"'
        applies_when = 'request.path == "/mock/echo"'
        window = "1m"
        limit = "3"
        on_exceeded = "block"
        "#
    );
    let cfg = write_config(&toml_src);
    let gw = start_gateway(Some(cfg.path()), vec![]);
    let client = http_client();
    let url = gw.url("/mock/echo");

    for attempt in 1..=3 {
        let resp = client
            .get(&url)
            .send()
            .await
            .expect("request {attempt} failed");
        assert_eq!(
            resp.status(),
            200,
            "attempt {attempt} expected 200, got {}",
            resp.status()
        );
    }

    let blocked = client.get(&url).send().await.expect("4th request failed");
    assert_eq!(
        blocked.status(),
        429,
        "4th request should be rejected by the rate-limit plugin"
    );
    let limit_header = blocked
        .headers()
        .get("x-ratelimit-limit")
        .expect("limit header present")
        .to_str()
        .expect("limit header is ascii");
    assert_eq!(limit_header, "3");
    assert_eq!(
        blocked
            .headers()
            .get("retry-after")
            .expect("retry-after present")
            .to_str()
            .expect("retry-after is ascii"),
        "60"
    );
    let body = blocked.text().await.expect("read body");
    assert!(
        body.contains("echo_global"),
        "body should mention rule name, got: {body}"
    );
}

#[tokio::test]
async fn rate_limit_applies_when_filter_excludes_unmatched_paths() {
    let mock_port = start_mock_upstream();

    // Same rule as above (limit 3) — but only for `/mock/echo`. The
    // `/mock/health` endpoint isn't `applies_when`-matched, so 10 calls
    // to it should all pass even though the same rule is configured.
    let toml_src = format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false

        [plugins.ratelimit_standard]

        [[plugins.ratelimit_standard.rules]]
        name = "echo_only"
        scope_key = '"global"'
        applies_when = 'request.path == "/mock/echo"'
        window = "1m"
        limit = "3"
        on_exceeded = "block"
        "#
    );
    let cfg = write_config(&toml_src);
    let gw = start_gateway(Some(cfg.path()), vec![]);
    let client = http_client();

    for _ in 0..10 {
        let resp = client
            .get(gw.url("/mock/health"))
            .send()
            .await
            .expect("health request failed");
        assert_eq!(resp.status(), 200);
    }

    // The /mock/echo limit is still 3 — the rule wasn't touched by health hits.
    for attempt in 1..=3 {
        let resp = client
            .get(gw.url("/mock/echo"))
            .send()
            .await
            .expect("echo request failed");
        assert_eq!(
            resp.status(),
            200,
            "attempt {attempt} expected 200, got {}",
            resp.status()
        );
    }
    let blocked = client
        .get(gw.url("/mock/echo"))
        .send()
        .await
        .expect("4th echo failed");
    assert_eq!(blocked.status(), 429);
}

#[tokio::test]
async fn no_plugin_config_means_no_rate_limiting() {
    // Sanity: without `[plugins.*]` the chain is skipped entirely. 20 hits
    // to the same path all pass. This verifies the fast-path branch in
    // `nanogateway::plugins::build_chain` actually short-circuits.
    let mock_port = start_mock_upstream();
    let toml_src = format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        "#
    );
    let cfg = write_config(&toml_src);
    let gw = start_gateway(Some(cfg.path()), vec![]);
    let client = http_client();

    for _ in 0..20 {
        let resp = client
            .get(gw.url("/mock/echo"))
            .send()
            .await
            .expect("request failed");
        assert_eq!(resp.status(), 200);
    }
}

/// Soft skip helper: Redis-backed tests run only when
/// `NANOGATEWAY_REDIS_URL` is set (e.g., from docker-compose). Local
/// `cargo test --features e2e_tests` without Redis prints a notice and
/// returns `None`, mirroring the postgres pattern used for auth tests but
/// without the hard panic — Redis is operationally optional.
fn redis_url_or_skip(test_name: &str) -> Option<String> {
    let url = std::env::var("NANOGATEWAY_REDIS_URL").unwrap_or_default();
    if url.is_empty() {
        // `eprintln!` is forbidden by workspace lints; route through tracing.
        tracing::info!(test = test_name, "skipping: NANOGATEWAY_REDIS_URL not set");
        None
    } else {
        Some(url)
    }
}

/// Each test gets a unique rule name so the Redis-backed counters don't
/// collide across runs (TTL is 1 minute; without unique names a fast
/// re-run would observe leftover counters).
fn unique_rule_name(prefix: &str) -> String {
    format!("{prefix}_{}", uuid::Uuid::now_v7())
}

#[tokio::test]
async fn redis_backed_rate_limit_blocks_after_threshold() {
    let Some(redis_url) = redis_url_or_skip("redis_backed_rate_limit_blocks_after_threshold")
    else {
        return;
    };
    let mock_port = start_mock_upstream();
    let rule_name = unique_rule_name("echo");

    // Same logical rule as the in-memory test, but `[state_backend]`
    // points at Redis. The config feeds the env-var source-string
    // convention so docker-compose / local both work.
    let toml_src = format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false

        [state_backend]
        type = "redis"
        url = "env::NANOGATEWAY_REDIS_URL"

        [plugins.ratelimit_standard]
        fail_mode = "fail_open"

        [[plugins.ratelimit_standard.rules]]
        name = "{rule_name}"
        scope_key = '"global"'
        applies_when = 'request.path == "/mock/echo"'
        window = "1m"
        limit = "3"
        on_exceeded = "block"
        "#
    );
    let cfg = write_config(&toml_src);
    let gw = start_gateway(
        Some(cfg.path()),
        vec![("NANOGATEWAY_REDIS_URL", redis_url.as_str())],
    );
    let client = http_client();
    let url = gw.url("/mock/echo");

    for attempt in 1..=3 {
        let resp = client
            .get(&url)
            .send()
            .await
            .expect("request {attempt} failed");
        assert_eq!(resp.status(), 200, "attempt {attempt}");
    }

    let blocked = client.get(&url).send().await.expect("4th request failed");
    assert_eq!(blocked.status(), 429);
    let body = blocked.text().await.expect("read body");
    assert!(
        body.contains(&rule_name),
        "body should mention rule, got {body}"
    );
}

#[tokio::test]
async fn redis_backed_counters_survive_gateway_restart() {
    // The interesting Redis property single-pod-in-memory can't deliver:
    // counters survive a restart. Spin gateway #1, burn 2 of 3 hits,
    // shut it down, start gateway #2 against the same Redis + rule name,
    // and assert the *first* request to #2 is the 3rd in the window
    // (passes) and the second is the 4th (rejected).
    let Some(redis_url) = redis_url_or_skip("redis_backed_counters_survive_gateway_restart") else {
        return;
    };
    let mock_port = start_mock_upstream();
    let rule_name = unique_rule_name("durable");

    let toml_src = format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false

        [state_backend]
        type = "redis"
        url = "env::NANOGATEWAY_REDIS_URL"

        [plugins.ratelimit_standard]

        [[plugins.ratelimit_standard.rules]]
        name = "{rule_name}"
        scope_key = '"global"'
        applies_when = 'request.path == "/mock/echo"'
        window = "1m"
        limit = "3"
        on_exceeded = "block"
        "#
    );
    let cfg = write_config(&toml_src);

    let client = http_client();
    let env = vec![("NANOGATEWAY_REDIS_URL", redis_url.as_str())];
    {
        let gw = start_gateway(Some(cfg.path()), env.clone());
        let url = gw.url("/mock/echo");
        for _ in 0..2 {
            let resp = client.get(&url).send().await.expect("request failed");
            assert_eq!(resp.status(), 200);
        }
        // gw drops here → child killed → counters stay in Redis.
    }

    let gw = start_gateway(Some(cfg.path()), env);
    let url = gw.url("/mock/echo");
    let third = client.get(&url).send().await.expect("3rd request failed");
    assert_eq!(
        third.status(),
        200,
        "3rd request (post-restart) should pass"
    );
    let fourth = client.get(&url).send().await.expect("4th request failed");
    assert_eq!(
        fourth.status(),
        429,
        "4th request (post-restart) should be rejected — counter survived restart"
    );
}
