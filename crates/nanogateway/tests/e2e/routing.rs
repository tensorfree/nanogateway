//! End-to-end coverage for `[routing]` entries dispatched via the
//! `/v1/gateway/...` surface. The strategy executor lives in
//! `nanogateway::strategy`; these tests pin its observable behavior:
//!
//! - `Strategy::Request` resolves a routing entry to a single upstream
//!   attempt against the configured provider + model, with the body's
//!   `model` field rewritten to the entry's target.
//! - `Strategy::Fallback` with a single target dispatches to that
//!   target's provider + model, identically to `Strategy::Request`.
//! - A routing entry whose `special_route` kind doesn't match the
//!   inbound gateway schema is rejected with 400.

use std::io::Write;

use super::helpers::{start_flaky_mock_upstream, start_gateway, start_mock_upstream};

/// `Strategy::Request` end-to-end: a routing entry named `cheap_route`
/// targets `mock::gpt-5-mini`. Hitting `/v1/gateway/openai/v1/chat/completions`
/// with `{"model": "cheap_route"}` must dispatch to the mock at
/// `/v1/chat/completions` with the body's `model` rewritten to
/// `gpt-5-mini`. The mock echoes the request body verbatim, so the
/// rewritten model is observable in the response.
#[tokio::test]
async fn test_routing_request_strategy_dispatches_to_provider() {
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            special_routes = [
                {{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }},
            ]

            [routing.cheap_route]
            special_route = "openai_v1_chat_completions"
            strategy = {{ type = "request", provider = "mock", model = "gpt-5-mini" }}
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/gateway/openai/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "cheap_route", "messages": []}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(
        body,
        serde_json::json!({"model": "gpt-5-mini", "messages": []}),
        "request strategy must rewrite the body's `model` to the entry's \
         target model and dispatch to the mock's `/v1/chat/completions`; \
         a missed dispatch would hit the catch-all fallback (`{{\"ok\":true}}`) \
         and an un-rewritten body would echo `model = \"cheap_route\"`",
    );
}

/// `Strategy::Fallback` with a single target dispatches to that target's
/// provider + model and rewrites the body's `model` field, the same way
/// `Strategy::Request` does. The single-target case is the degenerate
/// fallback chain (no fallback ever fires); multi-target retry semantics
/// are covered by unit tests in `strategy.rs`.
#[tokio::test]
async fn test_routing_fallback_strategy_dispatches_to_single_target() {
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            special_routes = [
                {{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }},
            ]

            [routing.fb_route]
            special_route = "openai_v1_chat_completions"
            strategy = {{ type = "fallback", targets = [
                {{ type = "request", provider = "mock", model = "gpt-5-mini" }},
            ] }}
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/gateway/openai/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "fb_route", "messages": []}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(
        body,
        serde_json::json!({"model": "gpt-5-mini", "messages": []}),
    );
}

/// A routing entry whose `special_route` kind doesn't match the inbound
/// gateway schema is rejected with 400 (`RoutingEntrySchemaMismatch`).
/// Here the entry is declared for `openai_v1_chat_completions` but the
/// request hits the `anthropic_v1_messages` schema URL — the executor
/// must refuse to dispatch instead of silently sending an OpenAI body to
/// the Anthropic schema's matched provider route.
#[tokio::test]
async fn test_routing_entry_schema_mismatch_returns_400() {
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            special_routes = [
                {{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }},
                {{ type = "anthropic_v1_messages", route = "/v1/messages" }},
            ]

            [routing.chat_only]
            special_route = "openai_v1_chat_completions"
            strategy = {{ type = "request", provider = "mock", model = "gpt-5-mini" }}
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/gateway/anthropic/v1/messages"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "chat_only", "messages": []}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 400);
}

/// Builds a routing config pointing `flaky_route` at a flaky mock on
/// `mock_port` with `retries = retries` and `max_delay_s` pinned at the
/// configured 1.0s floor — the smallest value the validator accepts.
/// Tests that exercise the retry loop pay roughly `retries` × ~1.5s of
/// jittered backoff; tests that short-circuit on a non-retryable status
/// pay none of it.
fn flaky_routing_toml(mock_port: u16, retries: usize) -> String {
    format!(
        r#"
        [providers.flaky_mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        special_routes = [
            {{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }},
        ]

        [routing.flaky_route]
        special_route = "openai_v1_chat_completions"
        strategy = {{ type = "request", provider = "flaky_mock", model = "gpt-test", retries = {retries}, max_delay_s = 1.0 }}
        "#
    )
}

/// Helper: write `toml` to a temp file and start the gateway against it.
/// Returns the gateway process and a guard on the temp file (caller drops
/// to clean up).
fn start_flaky_gateway(toml: &str) -> (super::helpers::GatewayProcess, tempfile::NamedTempFile) {
    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(toml.as_bytes()).expect("write temp file");
    let gw = start_gateway(Some(tmp.path()), vec![]);
    (gw, tmp)
}

/// Retry budget exhausted: the upstream returns 5xx on every attempt, so
/// the leaf yields `AllWrapped` after `retries + 1` total attempts and
/// the executor surfaces the 503 `UpstreamEnvelope`. The envelope's
/// `requests` array must contain exactly one entry per attempt — proves
/// every retry was recorded, not just the final failure.
#[tokio::test]
async fn test_routing_retry_budget_exhausted_returns_503_envelope() {
    let mock_port = start_flaky_mock_upstream(500, usize::MAX);
    let (gw, _tmp) = start_flaky_gateway(&flaky_routing_toml(mock_port, 2));

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/gateway/openai/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "flaky_route", "messages": []}"#)
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 503);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    let requests = body["error"]["requests"]
        .as_array()
        .expect("`error.requests` array");
    assert_eq!(
        requests.len(),
        3,
        "retries=2 must produce 1 initial + 2 retries = 3 recorded attempts: {body}"
    );
    for entry in requests {
        assert_eq!(
            entry["status_code"], 500,
            "every attempt should carry the upstream 500 status: {entry}"
        );
    }
}

/// A 429 from the upstream triggers a retry; on the second attempt the
/// mock returns 200, so the client sees the success. Without the retry
/// policy (or with 429 misclassified as non-retryable), the leaf would
/// short-circuit after the first 429 and the client would see a 503
/// envelope.
#[tokio::test]
async fn test_routing_retry_fires_on_429() {
    let mock_port = start_flaky_mock_upstream(429, 1);
    let (gw, _tmp) = start_flaky_gateway(&flaky_routing_toml(mock_port, 2));

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/gateway/openai/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "flaky_route", "messages": []}"#)
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(
        body,
        serde_json::json!({"model": "gpt-test", "messages": []}),
        "second attempt's 200 should echo the rewritten body: {body}",
    );
}

/// A 5xx from the upstream triggers a retry; on the second attempt the
/// mock returns 200. Mirrors `test_routing_retry_fires_on_429` for the
/// server-error class.
#[tokio::test]
async fn test_routing_retry_fires_on_5xx() {
    let mock_port = start_flaky_mock_upstream(503, 1);
    let (gw, _tmp) = start_flaky_gateway(&flaky_routing_toml(mock_port, 2));

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/gateway/openai/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "flaky_route", "messages": []}"#)
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(
        body,
        serde_json::json!({"model": "gpt-test", "messages": []}),
    );
}

/// A 4xx other than 429 must NOT trigger a retry: the same request
/// won't succeed on a second try, and burning the retry budget wastes
/// time. The leaf records the single failed attempt and yields
/// `AllWrapped` immediately, so the envelope has exactly one entry —
/// even though `retries = 2` was configured. The flaky mock is set to
/// fail twice, so a missing short-circuit would produce a 200 (mock's
/// budget exhausted) instead of the 503 envelope this test pins.
#[tokio::test]
async fn test_routing_no_retry_on_non_retryable_4xx() {
    let mock_port = start_flaky_mock_upstream(400, 2);
    let (gw, _tmp) = start_flaky_gateway(&flaky_routing_toml(mock_port, 2));

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/gateway/openai/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "flaky_route", "messages": []}"#)
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 503);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    let requests = body["error"]["requests"]
        .as_array()
        .expect("`error.requests` array");
    assert_eq!(
        requests.len(),
        1,
        "400 must not trigger a retry — exactly one attempt should be recorded: {body}"
    );
    assert_eq!(
        requests[0]["status_code"], 400,
        "single recorded attempt should be the 400: {body}"
    );
    // Asserting the envelope status is 503 (not 400) is intentional: the
    // routing layer surfaces "the chain failed" rather than forwarding
    // the upstream 4xx verbatim. Forward-the-4xx would be a separate
    // policy decision and not what `AllWrapped` currently does.
}

/// Companion to `test_routing_no_retry_on_non_retryable_4xx`: the
/// fallback walker *must* still advance to the next leg when the first
/// returns a 400. The retry-loop short-circuit is intentionally local —
/// a 400 from provider A says nothing about whether provider B will
/// also reject the request, so the chain keeps trying.
///
/// Config: a `fallback` strategy with two legs. The first leg points at
/// a flaky mock that always returns 400 (`fail_count = usize::MAX`).
/// The second leg points at a clean echo mock that always 200s. A
/// missing fallback advance (e.g. if the leaf-level short-circuit
/// leaked into the walker) would surface as a 503 envelope; the
/// expected behavior is a 200 with the second leg's echo body.
#[tokio::test]
async fn test_routing_fallback_advances_past_non_retryable_4xx() {
    let bad_port = start_flaky_mock_upstream(400, usize::MAX);
    let good_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.bad_mock]
            hostname = "127.0.0.1:{bad_port}"
            use_tls = false
            special_routes = [
                {{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }},
            ]

            [providers.good_mock]
            hostname = "127.0.0.1:{good_port}"
            use_tls = false
            special_routes = [
                {{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }},
            ]

            [routing.chain]
            special_route = "openai_v1_chat_completions"
            strategy = {{ type = "fallback", targets = [
                {{ type = "request", provider = "bad_mock",  model = "bad-model"  }},
                {{ type = "request", provider = "good_mock", model = "good-model" }},
            ] }}
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/gateway/openai/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "chain", "messages": []}"#)
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(
        body,
        serde_json::json!({"model": "good-model", "messages": []}),
        "fallback walker must advance past the bad_mock's 400 to good_mock; \
         a 503 envelope here would mean the leaf-level no-retry short-circuit \
         incorrectly aborted the whole chain. body = {body}",
    );
}

// =============================================================================
// Timeout behavior (#296)
// =============================================================================
//
// Only the *entry-level* timeout (`[routing.foo].timeout_ms`) is wired into
// the strategy walker today (`strategy.rs` wraps the whole walk in
// `tokio::time::timeout`). Per-attempt timeout fields exist in the config
// (`RequestStrategy.timeouts.nonstreaming.total_ms`,
// `RequestStrategy.timeouts.streaming.{ttft_ms, total_ms}`) but no consumer
// reads them — see `grep timeouts crates/nanogateway/src`. The test below
// pins the entry-level retry-bounding behavior; "timeout fires + 504
// envelope shape" is already covered by
// `upstream_errors::test_routing_entry_timeout_returns_504_envelope_with_partial_requests`,
// and per-attempt timeout coverage is blocked on the feature being
// implemented (called out in the issue thread).

/// Retries respect the entry-level timeout boundary: configuring a big
/// `retries` value does NOT let the walk run past `timeout_ms`. With
/// `retries = 10`, `max_delay_s = 1.0` (the validator's floor — so each
/// retry sleeps in `[1s, 2s]`), and a 1.5s entry timeout, the walker
/// can complete at most ~2 attempts before the timeout interrupts a
/// backoff sleep. Without the entry-level timeout the walker would
/// burn the full retry budget — at minimum 1s × 10 ≈ 10s — so capping
/// the envelope's `requests` length at 3 cleanly proves the boundary
/// is enforced.
#[tokio::test]
async fn test_routing_entry_timeout_bounds_retry_walk() {
    // Always-failing mock (no delay): each attempt completes fast, so
    // wall-clock time across retries is dominated by the 1s+ backoff
    // sleep, which is what the entry timeout interrupts.
    let mock_port = start_flaky_mock_upstream(500, usize::MAX);

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.flaky_mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            special_routes = [
                {{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }},
            ]

            [routing.bounded_route]
            special_route = "openai_v1_chat_completions"
            timeout_ms = 1500
            strategy = {{ type = "request", provider = "flaky_mock", model = "gpt-test", retries = 10, max_delay_s = 1.0 }}
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let started = std::time::Instant::now();
    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/gateway/openai/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "bounded_route", "messages": []}"#)
        .send()
        .await
        .expect("request failed");
    let elapsed = started.elapsed();

    assert_eq!(resp.status(), 504);
    // Walker must yield well before the configured retry budget would
    // have completed (10 retries × 1s minimum backoff ≈ 10s+). 3s is a
    // generous ceiling that still fails noisily if the entry timeout
    // doesn't fire.
    assert!(
        elapsed < std::time::Duration::from_secs(3),
        "timeout must interrupt the retry walk; elapsed={elapsed:?}",
    );
    let body: serde_json::Value = resp.json().await.expect("parse json");
    let requests = body["error"]["requests"]
        .as_array()
        .expect("`error.requests` array");
    // With `retries = 10` configured and a 1.5s entry timeout, the
    // walker can land at most ~2 completed attempts before the timeout
    // interrupts the next backoff sleep. Asserting < retries+1 = 11
    // would be loose; <= 3 keeps the test sharp while leaving room for
    // CI scheduling jitter.
    assert!(
        requests.len() <= 3,
        "entry timeout should cap the retry walk well below the configured `retries = 10`; \
         observed {} entries, body = {body}",
        requests.len(),
    );
    assert!(
        !requests.is_empty(),
        "at least one attempt should have completed before the timeout interrupted: {body}",
    );
}
