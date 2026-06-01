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

use super::helpers::{start_gateway, start_mock_upstream};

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
            strategy = {{ type = "request", provider = "mock",
                          special_route = "openai_v1_chat_completions", model = "gpt-5-mini" }}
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
            strategy = {{ type = "fallback", targets = [
                {{ type = "request", provider = "mock",
                   special_route = "openai_v1_chat_completions", model = "gpt-5-mini" }},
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

/// A routing entry whose leaf resolves to a `kind_out` that has no
/// translator from the inbound URL's `kind_in` is rejected with 400
/// (`NoTranslator`). Here the leaf resolves to
/// `openai_v1_chat_completions` but the request hits the
/// `anthropic_v1_messages` schema URL; the only registered translator
/// today is Identity (`kind_in == kind_out`), so the pair fails to
/// resolve and the executor refuses to dispatch.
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
            strategy = {{ type = "request", provider = "mock",
                          special_route = "openai_v1_chat_completions", model = "gpt-5-mini" }}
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
