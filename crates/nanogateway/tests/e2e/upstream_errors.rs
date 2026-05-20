//! End-to-end coverage for the gateway's upstream-error handling.
//!
//! Gateway endpoints (`/v1/gateway/...`) wrap every upstream failure into a
//! 503 `{error: {message, requests: [...]}}` envelope:
//!   - non-2xx upstream responses get drained (bounded at 64 KiB / 5 s) and
//!     each attempt contributes one entry with the upstream's status code,
//!     headers, and body;
//!   - network/DNS/TLS failures contribute a `status_code: null` entry
//!     whose `response_body` carries the formatted reqwest error;
//!   - the only passthrough case is a 2xx upstream — that streams back to
//!     the client untouched.
//!
//! This file covers the gateway direct-dispatch path (`provider::model`)
//! plus the routing-entry path. PR 4 lands the direct-dispatch tests; the
//! routing-entry tests at the bottom still pin the legacy passthrough/
//! aggregate-502 behavior until PR 5 flips them.
//!
//! Common helpers (`start_status_mock_upstream`, `start_mock_upstream`,
//! `unreachable_port`) live in `tests/e2e/helpers.rs`.

use std::io::Write;

use super::helpers::{
    http_client, start_gateway, start_mock_upstream, start_status_mock_upstream, unreachable_port,
};

/// Direct dispatch (`mock::gpt-5-mini`) against an upstream that returns
/// `503 {"error": "backend exploded"}`. The gateway wraps the upstream
/// response into the 503 envelope: the outer status is 503, the cause
/// message says `returned HTTP 503`, and the upstream's status/body/
/// headers are preserved inside `requests[0]` so callers can recover
/// every detail.
#[tokio::test]
async fn test_direct_dispatch_wraps_upstream_503_into_envelope() {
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
        "gateway direct dispatch wraps upstream failures into 503 + envelope",
    );
    assert_eq!(
        resp.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/json"),
    );
    let body: serde_json::Value = resp.json().await.expect("envelope body must be JSON");
    let message = body["error"]["message"]
        .as_str()
        .expect("error.message string");
    assert!(
        message.contains("returned HTTP 503"),
        "error.message should call out the upstream status; got `{message}`",
    );
    assert!(
        message.contains("mock"),
        "error.message should reference the upstream provider; got `{message}`",
    );
    let requests = body["error"]["requests"]
        .as_array()
        .expect("error.requests array");
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["provider"], "mock");
    assert_eq!(requests[0]["status_code"], 503);
    let captured_body = requests[0]["response_body"]
        .as_str()
        .expect("response_body string");
    let captured: serde_json::Value =
        serde_json::from_str(captured_body).expect("captured body round-trips as JSON");
    assert_eq!(
        captured, mock_body,
        "upstream body must round-trip verbatim inside requests[0].response_body",
    );
}

/// Direct dispatch against an upstream that returns `429` with a
/// `Retry-After: 30` header. The gateway wraps both into the envelope: the
/// outer status is 503 (not 429), but the upstream's status and headers
/// survive inside `requests[0]` so clients that want to honor the upstream
/// backoff can dig in.
#[tokio::test]
async fn test_direct_dispatch_wraps_upstream_429_with_headers() {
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

    assert_eq!(
        resp.status(),
        503,
        "every non-2xx upstream wraps to outer 503 — the upstream status \
         survives inside requests[0].status_code, not on the outer response",
    );
    let body: serde_json::Value = resp.json().await.expect("envelope body must be JSON");
    let requests = body["error"]["requests"]
        .as_array()
        .expect("error.requests array");
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["status_code"], 429);
    let headers = requests[0]["response_headers"]
        .as_array()
        .expect("response_headers array");
    let retry_after = headers.iter().find_map(|pair| {
        let arr = pair.as_array()?;
        let name = arr.first()?.as_str()?;
        let value = arr.get(1)?.as_str()?;
        name.eq_ignore_ascii_case("retry-after").then_some(value)
    });
    assert_eq!(
        retry_after,
        Some("30"),
        "upstream `Retry-After` must be preserved inside the envelope's \
         `response_headers` array so clients can extract it programmatically",
    );
}

/// Direct dispatch with the provider hostname pointed at a port that has
/// nothing listening. With no upstream response to capture, the envelope's
/// single `requests[]` entry carries `status_code: null` and embeds the
/// reqwest error string in `response_body`.
#[tokio::test]
async fn test_direct_dispatch_network_error_returns_envelope_503() {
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

    assert_eq!(resp.status(), 503);
    assert_eq!(
        resp.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/json"),
    );
    let body: serde_json::Value = resp.json().await.expect("envelope body must be JSON");
    let message = body["error"]["message"]
        .as_str()
        .expect("error.message string");
    assert!(
        message.contains("request failed"),
        "network-error message should call out the failure mode; got `{message}`",
    );
    let requests = body["error"]["requests"]
        .as_array()
        .expect("error.requests array");
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["provider"], "mock");
    assert!(
        requests[0]["status_code"].is_null(),
        "network-error entries must serialize `status_code` as JSON null; \
         got {:?}",
        requests[0]["status_code"],
    );
    let response_body = requests[0]["response_body"]
        .as_str()
        .expect("response_body string");
    assert!(
        !response_body.is_empty(),
        "response_body must carry the reqwest error message for diagnostics",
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
