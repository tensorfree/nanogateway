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
//! Covers both the gateway direct-dispatch path (`provider::model`) and the
//! routing-entry path (`Strategy::Request` retries + `Strategy::Fallback`
//! siblings). Common helpers (`start_status_mock_upstream`,
//! `start_mock_upstream`, `unreachable_port`) live in `tests/e2e/helpers.rs`.

use std::io::Write;

use super::helpers::{
    http_client, start_gateway, start_mock_upstream, start_slow_mock_upstream,
    start_status_mock_upstream, unreachable_port,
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
            strategy = {{ type = "request", provider = "mock",
                          special_route = "openai_v1_chat_completions", model = "gpt-5-mini" }}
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

    assert_eq!(resp.status(), 503);
    let body: serde_json::Value = resp.json().await.expect("envelope body must be JSON");
    let requests = body["error"]["requests"]
        .as_array()
        .expect("error.requests array");
    assert_eq!(requests.len(), 1, "single-target routing entry → 1 entry");
    assert_eq!(requests[0]["provider"], "mock");
    assert_eq!(requests[0]["status_code"], 503);
    let captured: serde_json::Value = serde_json::from_str(
        requests[0]["response_body"]
            .as_str()
            .expect("response_body string"),
    )
    .expect("captured body round-trips");
    assert_eq!(captured, mock_body);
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
            strategy = {{ type = "fallback", targets = [
                {{ type = "request", provider = "bad",
                   special_route = "openai_v1_chat_completions", model = "bad-model" }},
                {{ type = "request", provider = "good",
                   special_route = "openai_v1_chat_completions", model = "good-model" }},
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
/// bodies. The walker drains both upstream responses into `RequestEntry`s
/// and lifts them into the 503 envelope — caller sees both upstream bodies
/// inside `error.requests[]`, walker order preserved.
#[tokio::test]
async fn test_fallback_last_target_wraps_both_upstream_503s_into_envelope() {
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
            strategy = {{ type = "fallback", targets = [
                {{ type = "request", provider = "first",
                   special_route = "openai_v1_chat_completions", model = "m1" }},
                {{ type = "request", provider = "second",
                   special_route = "openai_v1_chat_completions", model = "m2" }},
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

    assert_eq!(resp.status(), 503);
    let body: serde_json::Value = resp.json().await.expect("envelope body must be JSON");
    let requests = body["error"]["requests"]
        .as_array()
        .expect("error.requests array");
    assert_eq!(
        requests.len(),
        2,
        "both fallback targets produced upstream responses; both must appear in `requests[]`",
    );
    let providers: Vec<&str> = requests
        .iter()
        .map(|e| e["provider"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(
        providers,
        vec!["first", "second"],
        "envelope must preserve walker order",
    );
    let first_captured: serde_json::Value = serde_json::from_str(
        requests[0]["response_body"]
            .as_str()
            .expect("response_body string"),
    )
    .expect("first body round-trips");
    assert_eq!(first_captured, first_body);
    let second_captured: serde_json::Value = serde_json::from_str(
        requests[1]["response_body"]
            .as_str()
            .expect("response_body string"),
    )
    .expect("second body round-trips");
    assert_eq!(second_captured, second_body);
}

/// Two-target fallback where *neither* target is reachable (both point at
/// `unreachable_port()`s). Both legs produce `status_code: null` entries
/// and `execute_routing_entry` lifts them into the 503 envelope.
#[tokio::test]
async fn test_fallback_all_network_errors_returns_envelope_503() {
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
            strategy = {{ type = "fallback", targets = [
                {{ type = "request", provider = "dead_a",
                   special_route = "openai_v1_chat_completions", model = "m1" }},
                {{ type = "request", provider = "dead_b",
                   special_route = "openai_v1_chat_completions", model = "m2" }},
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

    assert_eq!(resp.status(), 503);
    let body: serde_json::Value = resp.json().await.expect("envelope body must be JSON");
    let requests = body["error"]["requests"]
        .as_array()
        .expect("error.requests array");
    assert_eq!(
        requests.len(),
        2,
        "every leg of the fallback must show up in `requests[]`",
    );
    let providers: Vec<&str> = requests
        .iter()
        .map(|e| e["provider"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(
        providers,
        vec!["dead_a", "dead_b"],
        "envelope must preserve walker order",
    );
    for entry in requests {
        assert!(
            entry["status_code"].is_null(),
            "network-error entries must serialize `status_code` as JSON null; got {:?}",
            entry["status_code"],
        );
        assert!(
            !entry["response_body"]
                .as_str()
                .unwrap_or_default()
                .is_empty(),
            "network-error entries must carry the reqwest error msg in response_body",
        );
    }
}

/// Fallback whose first target has `retries = 1` and points at an
/// unreachable port, plus a second unreachable target. Every attempt is a
/// network failure, so the walker accumulates a `RequestEntry` per attempt
/// (including each retry) and `execute_routing_entry` returns the 503
/// envelope listing all of them in walker order.
#[tokio::test]
async fn test_fallback_aggregates_retries_in_503_envelope() {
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
            strategy = {{ type = "fallback", targets = [
                {{ type = "request", provider = "dead_a",
                   special_route = "openai_v1_chat_completions",
                   model = "m1", retries = 1 }},
                {{ type = "request", provider = "dead_b",
                   special_route = "openai_v1_chat_completions", model = "m2" }},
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

    assert_eq!(resp.status(), 503);
    let body: serde_json::Value = resp.json().await.expect("envelope body must be JSON");
    let requests = body["error"]["requests"]
        .as_array()
        .expect("error.requests array");
    assert_eq!(
        requests.len(),
        3,
        "envelope must include every failed attempt: 2 from `dead_a` (1 initial + 1 retry) \
         plus 1 from `dead_b`",
    );
    let providers: Vec<&str> = requests
        .iter()
        .map(|e| e["provider"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(
        providers,
        vec!["dead_a", "dead_a", "dead_b"],
        "envelope must preserve walker order — both retries of the first target \
         appear before the second target",
    );
}

/// Single-target routing entry with `retries = 1` against an upstream that
/// always returns 503. After exhausting retries, the walker produces two
/// `RequestEntry`s (initial + retry) and `execute_routing_entry` lifts
/// them into the 503 envelope.
///
/// `retries = 1` keeps the test short (~1–2s of backoff). Backoff floor is
/// 1s, so a smaller value wouldn't shorten the wait.
#[tokio::test]
async fn test_single_request_retries_exhaust_then_wraps_upstream_503() {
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
            strategy = {{ type = "request", provider = "mock",
                          special_route = "openai_v1_chat_completions",
                          model = "gpt-5-mini", retries = 1 }}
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

    assert_eq!(resp.status(), 503);
    let body: serde_json::Value = resp.json().await.expect("envelope body must be JSON");
    let requests = body["error"]["requests"]
        .as_array()
        .expect("error.requests array");
    assert_eq!(
        requests.len(),
        2,
        "retries = 1 yields 2 entries (1 initial + 1 retry) in the envelope",
    );
    for entry in requests {
        assert_eq!(entry["provider"], "mock");
        assert_eq!(entry["status_code"], 503);
        let captured: serde_json::Value = serde_json::from_str(
            entry["response_body"]
                .as_str()
                .expect("response_body string"),
        )
        .expect("captured body round-trips");
        assert_eq!(captured, mock_body);
    }
    assert_eq!(
        attempts.load(std::sync::atomic::Ordering::Relaxed),
        2,
        "retries = 1 must run exactly 2 upstream calls (1 initial + 1 retry)",
    );
}

/// Single-target routing entry with `retries = 1` against an upstream that
/// always returns `429`. The gateway treats `429` like any other non-2xx
/// (no per-status filtering in the retry loop today), so this should run
/// the initial attempt + one retry, then wrap into the 503 envelope.
///
/// Acceptance for #295: "Test: 429 triggers retry".
#[tokio::test]
async fn test_single_request_retries_on_429_status() {
    let mock_body = serde_json::json!({"error": "rate limited"});
    let (mock_port, attempts) = start_status_mock_upstream(429, vec![], mock_body.clone());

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
            strategy = {{ type = "request", provider = "mock",
                          special_route = "openai_v1_chat_completions",
                          model = "gpt-5-mini", retries = 1 }}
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

    assert_eq!(resp.status(), 503);
    let body: serde_json::Value = resp.json().await.expect("envelope body must be JSON");
    let requests = body["error"]["requests"]
        .as_array()
        .expect("error.requests array");
    assert_eq!(
        requests.len(),
        2,
        "429 must trigger a retry: retries = 1 yields 2 entries (initial + retry)",
    );
    for entry in requests {
        assert_eq!(entry["provider"], "mock");
        assert_eq!(entry["status_code"], 429);
    }
    assert_eq!(
        attempts.load(std::sync::atomic::Ordering::Relaxed),
        2,
        "429 must trigger exactly one retry (initial + 1 retry = 2 upstream calls)",
    );
}

/// Single-target routing entry with `retries = 1` against an upstream that
/// always returns `500`. Mirrors
/// [`test_single_request_retries_exhaust_then_wraps_upstream_503`] but with
/// a different 5xx status so the broader "any 5xx retries" invariant is
/// exercised explicitly rather than implied from the 503-only test.
///
/// Acceptance for #295: "Test: 5xx triggers retry".
#[tokio::test]
async fn test_single_request_retries_on_500_status() {
    let mock_body = serde_json::json!({"error": "internal server error"});
    let (mock_port, attempts) = start_status_mock_upstream(500, vec![], mock_body.clone());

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
            strategy = {{ type = "request", provider = "mock",
                          special_route = "openai_v1_chat_completions",
                          model = "gpt-5-mini", retries = 1 }}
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

    assert_eq!(resp.status(), 503);
    let body: serde_json::Value = resp.json().await.expect("envelope body must be JSON");
    let requests = body["error"]["requests"]
        .as_array()
        .expect("error.requests array");
    assert_eq!(
        requests.len(),
        2,
        "500 must trigger a retry: retries = 1 yields 2 entries (initial + retry)",
    );
    for entry in requests {
        assert_eq!(entry["provider"], "mock");
        assert_eq!(entry["status_code"], 500);
    }
    assert_eq!(
        attempts.load(std::sync::atomic::Ordering::Relaxed),
        2,
        "500 must trigger exactly one retry (initial + 1 retry = 2 upstream calls)",
    );
}

/// Single-target routing entry with `retries = 2`. Generalises the cap
/// proven implicitly by
/// [`test_single_request_retries_exhaust_then_wraps_upstream_503`] (which
/// only exercises `retries = 1` → 2 attempts): asserts the cap formula
/// `total_attempts = retries + 1` holds at a different retries value, so
/// it's clear the cap isn't an off-by-one accident at `retries = 1`.
///
/// `retries = 2` adds ~3 s of cumulative backoff (1 s + 2 s, with jitter),
/// which is the practical ceiling worth paying in a unit test — `retries
/// = 3` would push to ~7 s.
///
/// Acceptance for #295: "Test: retry budget exhausted → error returned".
#[tokio::test]
async fn test_single_request_attempts_cap_at_retries_plus_one() {
    let mock_body = serde_json::json!({"error": "bad gateway"});
    let (mock_port, attempts) = start_status_mock_upstream(502, vec![], mock_body.clone());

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

            [routing.solo_retry_two]
            strategy = {{ type = "request", provider = "mock",
                          special_route = "openai_v1_chat_completions",
                          model = "gpt-5-mini", retries = 2 }}
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = http_client()
        .post(gw.url("/v1/gateway/openai/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "solo_retry_two", "messages": []}"#)
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 503);
    let body: serde_json::Value = resp.json().await.expect("envelope body must be JSON");
    let requests = body["error"]["requests"]
        .as_array()
        .expect("error.requests array");
    assert_eq!(
        requests.len(),
        3,
        "retries = 2 must yield 3 entries (initial + 2 retries)",
    );
    for entry in requests {
        assert_eq!(entry["provider"], "mock");
        assert_eq!(entry["status_code"], 502);
    }
    assert_eq!(
        attempts.load(std::sync::atomic::Ordering::Relaxed),
        3,
        "retries = 2 must run exactly 3 upstream calls (initial + 2 retries) — not more",
    );
}

/// Routing entry with `timeout_ms` shorter than the slowest target's wall
/// clock. The walker pushes each completed leg's `RequestEntry` into the
/// shared partial buffer as it goes; when the outer `tokio::time::timeout`
/// fires, `execute_routing_entry` drains the buffer into a 504 envelope.
///
/// Setup: fallback of `[fast → slow]`. The fast target returns 503
/// immediately (so the walker advances), the slow target sleeps past
/// `timeout_ms`, the deadline fires. Expected envelope has the fast leg's
/// entry; the in-flight slow leg is dropped without a push.
#[tokio::test]
async fn test_routing_entry_timeout_returns_504_envelope_with_partial_requests() {
    let (fast_port, _) =
        start_status_mock_upstream(503, vec![], serde_json::json!({"error": "fast failure"}));
    // 2s sleep, well past the entry's 200 ms ceiling.
    let slow_port = start_slow_mock_upstream(2_000);

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.fast]
            hostname = "127.0.0.1:{fast_port}"
            use_tls = false
            special_routes = [
                {{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }},
            ]

            [providers.slow]
            hostname = "127.0.0.1:{slow_port}"
            use_tls = false
            special_routes = [
                {{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }},
            ]

            [routing.fb]
            timeout_ms = 200
            strategy = {{ type = "fallback", targets = [
                {{ type = "request", provider = "fast",
                   special_route = "openai_v1_chat_completions", model = "m1" }},
                {{ type = "request", provider = "slow",
                   special_route = "openai_v1_chat_completions", model = "m2" }},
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
        504,
        "routing-entry timeout must surface as 504",
    );
    assert_eq!(
        resp.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/json"),
    );
    let body: serde_json::Value = resp.json().await.expect("504 envelope body must be JSON");
    let message = body["error"]["message"]
        .as_str()
        .expect("error.message string");
    assert!(
        message.contains("timed out") && message.contains("200 ms"),
        "504 message should call out the timeout and the configured budget; got `{message}`",
    );
    let requests = body["error"]["requests"]
        .as_array()
        .expect("error.requests array");
    assert_eq!(
        requests.len(),
        1,
        "the fast leg completed before the deadline and must appear in `requests[]`; \
         the in-flight slow leg gets dropped without a push (best-effort partial collection)",
    );
    assert_eq!(requests[0]["provider"], "fast");
    assert_eq!(requests[0]["status_code"], 503);
}
