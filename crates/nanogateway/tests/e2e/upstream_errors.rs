//! End-to-end coverage for the gateway's upstream-error handling. Pins the
//! contract that retriable upstream statuses (5xx, 429) and network failures
//! produce the right wire response depending on whether the strategy walker
//! has a sibling target available to try next:
//!
//! - **No alternative** (direct dispatch, single-target routing entry, or
//!   the last target of a fallback chain) — the real upstream status/body/
//!   headers forward to the client. The gateway does *not* synthesize a 502
//!   when the upstream itself gave us a concrete signal.
//! - **Alternative exists** (non-last target of a fallback chain) — the
//!   gateway drops the upstream response and walks to the next target.
//! - **Network error with no upstream signal anywhere** — direct dispatch
//!   surfaces the typed `UpstreamRequestFailed` 502 (plain-text body);
//!   routing entries surface the strategy walker's aggregate-error 502
//!   (JSON envelope listing each failed attempt).
//!
//! Together these tests defend the fix landed for the two P1 review
//! comments on PR #240 (Codex bugbot, 2026-05-20): "Preserve upstream
//! error responses for direct dispatch" and "Keep single-request routing
//! entries from collapsing to 502".

use std::io::Write;

use super::helpers::{
    http_client, start_gateway, start_mock_upstream, start_status_mock_upstream, unreachable_port,
};

/// Direct dispatch (`mock::gpt-5-mini`) against an upstream that returns
/// `503 {"error": "backend exploded"}`. The gateway must forward the real
/// status code and JSON body so the client sees the upstream signal — not
/// the synthetic aggregate-error 502 that pre-fix code would emit.
#[tokio::test]
async fn test_direct_dispatch_forwards_upstream_503_body_and_status() {
    let mock_body = serde_json::json!({"error": "backend exploded"});
    let (mock_port, _) = start_status_mock_upstream(503, vec![], mock_body.clone());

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
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = http_client()
        .post(gw.url("/v1/gateway/openai/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "mock::gpt-5-mini", "messages": []}"#)
        .send()
        .await
        .expect("request failed");

    assert_eq!(
        resp.status(),
        503,
        "direct dispatch must forward the upstream 503, not synthesize a 502",
    );
    let body: serde_json::Value = resp.json().await.expect("upstream body must round-trip");
    assert_eq!(
        body, mock_body,
        "direct dispatch must forward the upstream body verbatim — pre-fix \
         code replaced it with the aggregate-error JSON",
    );
}

/// Direct dispatch against an upstream that returns `429` with a
/// `Retry-After: 30` header. The gateway must forward both the status and
/// the header so clients can implement upstream backoff — the specific
/// regression called out in the Codex review.
#[tokio::test]
async fn test_direct_dispatch_forwards_upstream_429_retry_after_header() {
    let (mock_port, _) = start_status_mock_upstream(
        429,
        vec![("retry-after".to_owned(), "30".to_owned())],
        serde_json::json!({"error": "rate limited"}),
    );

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
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = http_client()
        .post(gw.url("/v1/gateway/openai/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "mock::gpt-5-mini", "messages": []}"#)
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 429, "must forward upstream 429");
    assert_eq!(
        resp.headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok()),
        Some("30"),
        "must forward upstream `Retry-After` so clients can back off",
    );
}

/// Direct dispatch with the provider hostname pointed at a port that has
/// nothing listening. The gateway must return the canonical typed
/// `UpstreamRequestFailed` 502 (plain-text body `upstream request failed\n`)
/// — not the routing-walker's aggregate JSON envelope, which is meaningless
/// for non-routing-entry traffic.
#[tokio::test]
async fn test_direct_dispatch_network_error_returns_typed_502() {
    let dead_port = unreachable_port();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{dead_port}"
            use_tls = false
            special_routes = [
                {{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }},
            ]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = http_client()
        .post(gw.url("/v1/gateway/openai/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "mock::gpt-5-mini", "messages": []}"#)
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 502);
    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let body = resp.text().await.expect("body");
    assert!(
        content_type.starts_with("text/plain"),
        "typed 502 uses text/plain; got `{content_type}` with body `{body}`",
    );
    assert_eq!(
        body, "upstream request failed\n",
        "direct dispatch network error must surface as the typed \
         `UpstreamRequestFailed` body, not the aggregate-error JSON",
    );
}

/// `Strategy::Request` routing entry against an upstream returning 503.
/// With only one target in the chain, the walker must commit the real
/// upstream response — the aggregate-error JSON only applies when there are
/// genuine alternative targets to enumerate.
#[tokio::test]
async fn test_single_request_routing_entry_forwards_upstream_503() {
    let mock_body = serde_json::json!({"error": "single-target backend failure"});
    let (mock_port, _) = start_status_mock_upstream(503, vec![], mock_body.clone());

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

            [routing.solo]
            special_route = "openai_v1_chat_completions"
            strategy = {{ type = "request", provider = "mock", model = "gpt-5-mini" }}
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = http_client()
        .post(gw.url("/v1/gateway/openai/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "solo", "messages": []}"#)
        .send()
        .await
        .expect("request failed");

    assert_eq!(
        resp.status(),
        503,
        "single Request routing entry must forward upstream 503, not collapse to aggregate 502",
    );
    let body: serde_json::Value = resp.json().await.expect("body");
    assert_eq!(body, mock_body);
}

/// Two-target fallback `[bad → good]` where the first target returns 503
/// and the second target is the echo mock that returns 200. The walker
/// must advance past the 503 (it has a sibling) and commit the second
/// target's response. The body's `model` field is rewritten to the
/// fallback's second target so we can prove the second leg actually ran.
#[tokio::test]
async fn test_fallback_advances_past_5xx_to_next_target() {
    let (bad_port, _) = start_status_mock_upstream(
        503,
        vec![],
        serde_json::json!({"error": "first target failed"}),
    );
    let good_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.bad]
            hostname = "127.0.0.1:{bad_port}"
            use_tls = false
            special_routes = [
                {{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }},
            ]

            [providers.good]
            hostname = "127.0.0.1:{good_port}"
            use_tls = false
            special_routes = [
                {{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }},
            ]

            [routing.fb]
            special_route = "openai_v1_chat_completions"
            strategy = {{ type = "fallback", targets = [
                {{ type = "request", provider = "bad", model = "bad-model" }},
                {{ type = "request", provider = "good", model = "good-model" }},
            ] }}
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = http_client()
        .post(gw.url("/v1/gateway/openai/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "fb", "messages": []}"#)
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200, "fallback must advance past 503");
    let body: serde_json::Value = resp.json().await.expect("body");
    assert_eq!(
        body,
        serde_json::json!({"model": "good-model", "messages": []}),
        "second target's echo proves the walker called `good` after `bad` failed",
    );
}

/// Two-target fallback where both targets return 503 with distinguishable
/// bodies. The walker must:
///   1. drop the first target's 503 (it has a sibling — `has_alternative=true`),
///   2. commit the second target's 503 (no sibling left — `has_alternative=false`).
/// Pre-fix code would have collapsed both into the aggregate-error 502.
#[tokio::test]
async fn test_fallback_last_target_commits_upstream_503() {
    let first_body = serde_json::json!({"error": "first failure"});
    let second_body = serde_json::json!({"error": "second failure"});
    let (first_port, _) = start_status_mock_upstream(503, vec![], first_body.clone());
    let (second_port, _) = start_status_mock_upstream(503, vec![], second_body.clone());

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.first]
            hostname = "127.0.0.1:{first_port}"
            use_tls = false
            special_routes = [
                {{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }},
            ]

            [providers.second]
            hostname = "127.0.0.1:{second_port}"
            use_tls = false
            special_routes = [
                {{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }},
            ]

            [routing.fb]
            special_route = "openai_v1_chat_completions"
            strategy = {{ type = "fallback", targets = [
                {{ type = "request", provider = "first", model = "m1" }},
                {{ type = "request", provider = "second", model = "m2" }},
            ] }}
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = http_client()
        .post(gw.url("/v1/gateway/openai/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "fb", "messages": []}"#)
        .send()
        .await
        .expect("request failed");

    assert_eq!(
        resp.status(),
        503,
        "last target's 503 must commit — gateway must NOT synthesize a 502 \
         aggregate when the last attempt produced a real upstream signal",
    );
    let body: serde_json::Value = resp.json().await.expect("body");
    assert_eq!(
        body, second_body,
        "client must see the LAST target's response body, not the first \
         target's (already dropped) and not the aggregate-error JSON",
    );
}

/// Two-target fallback where *neither* target is reachable (both point at
/// `unreachable_port()`s). With no upstream signal to commit anywhere, the
/// walker bubbles every attempt as `Retriable::Network` and
/// `execute_routing_entry` returns the aggregate JSON 502 listing both
/// failed attempts. This pins the aggregate-error path itself so a future
/// "always commit" change can't silently delete it.
#[tokio::test]
async fn test_fallback_all_network_errors_returns_aggregate_502() {
    let dead_a = unreachable_port();
    let dead_b = unreachable_port();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.dead_a]
            hostname = "127.0.0.1:{dead_a}"
            use_tls = false
            special_routes = [
                {{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }},
            ]

            [providers.dead_b]
            hostname = "127.0.0.1:{dead_b}"
            use_tls = false
            special_routes = [
                {{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }},
            ]

            [routing.fb]
            special_route = "openai_v1_chat_completions"
            strategy = {{ type = "fallback", targets = [
                {{ type = "request", provider = "dead_a", model = "m1" }},
                {{ type = "request", provider = "dead_b", model = "m2" }},
            ] }}
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = http_client()
        .post(gw.url("/v1/gateway/openai/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "fb", "messages": []}"#)
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 502);
    let body: serde_json::Value = resp.json().await.expect("aggregate body is JSON");
    let attempts = body
        .pointer("/error/attempts")
        .and_then(|v| v.as_array())
        .expect("aggregate body must carry `error.attempts`");
    assert_eq!(
        attempts.len(),
        2,
        "every leg of the fallback must show up in the aggregate",
    );
    let providers: Vec<&str> = attempts
        .iter()
        .map(|a| a["provider"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(
        providers,
        vec!["dead_a", "dead_b"],
        "aggregate must preserve walker order",
    );
    for attempt in attempts {
        assert_eq!(
            attempt["kind"].as_str(),
            Some("network_error"),
            "every attempt was a network failure",
        );
    }
}

/// Fallback whose first target has `retries = 1` and points at an
/// unreachable port, plus a second unreachable target. Every attempt is a
/// network failure, so the walker bubbles the lot as `Retriable::Network`
/// and `execute_routing_entry` returns the aggregate 502. The body must
/// list *all* attempts — both retries against the first target plus the
/// second target — not just the last error per leaf.
#[tokio::test]
async fn test_fallback_aggregates_retries_in_502_body() {
    let dead_a = unreachable_port();
    let dead_b = unreachable_port();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.dead_a]
            hostname = "127.0.0.1:{dead_a}"
            use_tls = false
            special_routes = [
                {{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }},
            ]

            [providers.dead_b]
            hostname = "127.0.0.1:{dead_b}"
            use_tls = false
            special_routes = [
                {{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }},
            ]

            [routing.fb]
            special_route = "openai_v1_chat_completions"
            strategy = {{ type = "fallback", targets = [
                {{ type = "request", provider = "dead_a", model = "m1", retries = 1 }},
                {{ type = "request", provider = "dead_b", model = "m2" }},
            ] }}
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = http_client()
        .post(gw.url("/v1/gateway/openai/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "fb", "messages": []}"#)
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 502);
    let body: serde_json::Value = resp.json().await.expect("aggregate body is JSON");
    let attempts = body
        .pointer("/error/attempts")
        .and_then(|v| v.as_array())
        .expect("aggregate body must carry `error.attempts`");
    assert_eq!(
        attempts.len(),
        3,
        "aggregate must include every failed attempt: 2 from `dead_a` (1 initial + 1 retry) \
         plus 1 from `dead_b`",
    );
    let providers: Vec<&str> = attempts
        .iter()
        .map(|a| a["provider"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(
        providers,
        vec!["dead_a", "dead_a", "dead_b"],
        "aggregate must preserve walker order — both retries of the first target \
         appear before the second target",
    );
}

/// Single-target routing entry with `retries = 1` against an upstream that
/// always returns 503. Defends the retries × fallback-error-handling
/// interaction: the retry loop must run the configured number of attempts
/// AND the *final* attempt must commit the upstream 503 (because the entry
/// has no fallback sibling — `has_alternative = false` at the leaf). Pre-
/// merge, a buggy interaction could have collapsed the final 503 into the
/// aggregate-error 502; this test pins that semantic.
///
/// `retries = 1` keeps the test short (~1–2s of backoff). Backoff floor is
/// 1s, so a smaller value wouldn't shorten the wait.
#[tokio::test]
async fn test_single_request_retries_exhaust_then_commits_upstream_503() {
    let mock_body = serde_json::json!({"error": "always 503"});
    let (mock_port, attempts) = start_status_mock_upstream(503, vec![], mock_body.clone());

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

            [routing.solo_retry]
            special_route = "openai_v1_chat_completions"
            strategy = {{ type = "request", provider = "mock", model = "gpt-5-mini", retries = 1 }}
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = http_client()
        .post(gw.url("/v1/gateway/openai/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "solo_retry", "messages": []}"#)
        .send()
        .await
        .expect("request failed");

    assert_eq!(
        resp.status(),
        503,
        "after exhausting retries the final attempt's upstream 503 must \
         commit — even with the retry loop in the picture, a single-target \
         entry with no fallback sibling must preserve the upstream signal",
    );
    let body: serde_json::Value = resp.json().await.expect("body");
    assert_eq!(
        body, mock_body,
        "client must see the real upstream body, not aggregate-error JSON",
    );
    assert_eq!(
        attempts.load(std::sync::atomic::Ordering::Relaxed),
        2,
        "retries = 1 must run exactly 2 attempts (1 initial + 1 retry); \
         anything less means the retry loop short-circuited and the test \
         isn't actually exercising the merged path",
    );
}
