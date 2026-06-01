//! End-to-end coverage for `[aliases]` resolution dispatched via the
//! `/v1/gateway/...` surface. The alias substitution lives in
//! `nanogateway::gateway::gateway_handler`; these tests pin its observable
//! behavior:
//!
//! - An alias mapping (`fast = "openai::gpt-4o-mini"`) rewrites the inbound
//!   `model` token in the body before parsing, so the upstream sees the
//!   underlying provider model — not the alias name.
//! - The alias substitution applies on top of the body-rewrite, so the
//!   request the upstream observes carries the resolved `provider::model`
//!   slice (not `provider::alias`).
//! - A model token that doesn't match any alias is parsed unchanged — the
//!   alias table is a strict additive lookup, not a transform.

use std::io::Write;

use super::helpers::{start_gateway, start_mock_upstream};

/// `[aliases]` end-to-end: an alias `fast` mapped to `mock::gpt-4o-mini`
/// resolves at the gateway entry point. Sending `{"model": "fast"}` to
/// `/v1/gateway/openai/v1/chat/completions` must dispatch to the mock at
/// `/v1/chat/completions` with the body's `model` rewritten to
/// `gpt-4o-mini` — the alias-name `fast` must not appear in the upstream
/// request, and `mock::` is stripped by the body-rewrite phase.
#[tokio::test]
async fn test_alias_resolves_to_underlying_model() {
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

            [aliases]
            fast = "mock::gpt-4o-mini"
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/gateway/openai/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "fast", "messages": []}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(
        body,
        serde_json::json!({"model": "gpt-4o-mini", "messages": []}),
        "alias `fast` must resolve to `mock::gpt-4o-mini` and the body \
         rewrite must land `gpt-4o-mini` (not `fast`, not `mock::gpt-4o-mini`) \
         in the forwarded request the mock echoes back",
    );
}

/// A direct `provider::model` token bypasses the alias table: an alias
/// `fast = "mock::gpt-4o-mini"` must not interfere with a request that
/// already targets `mock::gpt-5-mini` directly. This confirms the alias
/// substitution is keyed on the inbound token rather than a destination
/// match.
#[tokio::test]
async fn test_alias_does_not_shadow_direct_model_token() {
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

            [aliases]
            fast = "mock::gpt-4o-mini"
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/gateway/openai/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "mock::gpt-5-mini", "messages": []}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(
        body,
        serde_json::json!({"model": "gpt-5-mini", "messages": []}),
        "direct `provider::model` requests must skip the alias table — the \
         upstream should see `gpt-5-mini`, not the alias target",
    );
}

/// An alias works across the URL-based gateway schemas too: the alias is
/// substituted into the inbound `model` token *before* the URL is built,
/// and URL-based schemas pick the model from the URL capture rather than
/// the body. Here the alias `vfast` maps to `mock::gemini-2.0-flash`, and
/// the request URL `/v1/gateway/google/v1beta/models/vfast:generateContent`
/// must reach the mock at `/v1beta/models/gemini-2.0-flash:generateContent`.
#[tokio::test]
async fn test_alias_resolves_in_url_based_schema() {
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            special_routes = [
                {{ type = "google_v1beta_models_generate_content",
                   route = "regex::/v1beta/models/(?<model>[^/:]+):generateContent" }},
            ]

            [aliases]
            vfast = "mock::gemini-2.0-flash"
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/gateway/google/v1beta/models/vfast:generateContent"))
        .header("Content-Type", "application/json")
        .body(r#"{"contents": []}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(
        resp.status(),
        200,
        "alias `vfast` must resolve to `mock::gemini-2.0-flash` and the URL \
         model token must be rewritten to `gemini-2.0-flash` before the \
         upstream sees it; a missed substitution would 404 against the mock",
    );
}
