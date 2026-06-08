//! End-to-end coverage for the R1 three-cloud fallback chain (#292):
//! OpenAI direct → Azure OpenAI → Bedrock-OpenAI.
//!
//! The chain is a single `[routing]` entry whose `fallback` strategy lists
//! the three clouds in order. All three legs speak the OpenAI Chat
//! Completions wire format (`openai_v1_chat_completions`) — a routing
//! entry's `Request` leaves must resolve to one `special_route` kind, and
//! Bedrock's OpenAI-compatible surface lets the Bedrock leg join an
//! otherwise-OpenAI chain. See
//! `tests/e2e/configs/routing-three-cloud-fallback.toml` for the
//! real-cloud version of this config.
//!
//! These tests drive the chain in **synthetic-injected-failure** mode:
//! local mock upstreams stand in for each cloud, and failure is injected by
//! pointing a leg at a mock that returns `503`. The walker's failover
//! behavior is asserted through which leg's echo wins:
//!
//! - all three healthy → the primary (`openai`) serves;
//! - primary `503` → the secondary (`azure`) serves;
//! - primary + secondary `503` → the tertiary (`bedrock_openai`) serves.

use std::io::Write;
use std::path::{Path, PathBuf};

use super::helpers::{http_client, start_gateway, start_mock_upstream, start_status_mock_upstream};

/// Distinct per-leg model tokens. The gateway rewrites the request body's
/// `model` to the winning leg's configured model before forwarding, and the
/// echo mock returns the body verbatim — so the `model` in the response
/// identifies which leg actually served the request.
const OPENAI_MODEL: &str = "openai-primary";
const AZURE_MODEL: &str = "azure-secondary";
const BEDROCK_MODEL: &str = "bedrock-tertiary";

/// Build the synthetic three-cloud fallback config. Each leg points at a
/// local mock on `*_port`; the caller decides per leg whether that mock is a
/// healthy echo (`start_mock_upstream`) or an injected `503`
/// (`start_status_mock_upstream`). The chain shape, leg order, and
/// `openai_v1_chat_completions` wire format mirror
/// `configs/routing-three-cloud-fallback.toml`.
fn three_cloud_config(
    openai_port: u16,
    azure_port: u16,
    bedrock_port: u16,
) -> tempfile::NamedTempFile {
    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.openai]
            hostname = "127.0.0.1:{openai_port}"
            use_tls = false
            # Override the builtin openai bearer credential: redefining a
            # builtin provider makes it user-specified, so an unresolvable
            # `OPENAI_API_KEY` would abort startup. The mock needs no auth.
            credentials = []
            special_routes = [
                {{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }},
            ]

            [providers.azure]
            hostname = "127.0.0.1:{azure_port}"
            use_tls = false
            special_routes = [
                {{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }},
            ]

            [providers.bedrock_openai]
            hostname = "127.0.0.1:{bedrock_port}"
            use_tls = false
            special_routes = [
                {{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }},
            ]

            [routing.openai_three_cloud_fallback]
            strategy = {{ type = "fallback", targets = [
                {{ type = "request", provider = "openai",
                   special_route = "openai_v1_chat_completions", model = "{OPENAI_MODEL}" }},
                {{ type = "request", provider = "azure",
                   special_route = "openai_v1_chat_completions", model = "{AZURE_MODEL}" }},
                {{ type = "request", provider = "bedrock_openai",
                   special_route = "openai_v1_chat_completions", model = "{BEDROCK_MODEL}" }},
            ] }}
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");
    tmp
}

/// Resolve the checked-in three-cloud fixture. Compile-time
/// `CARGO_MANIFEST_DIR` keeps the lookup independent of the test runner's
/// cwd.
fn fixture_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("e2e")
        .join("configs")
        .join("routing-three-cloud-fallback.toml")
}

/// All three clouds healthy: the walker commits the primary (`openai`) and
/// never touches the fallbacks. The echoed `model` is the primary's, proving
/// no failover fired.
#[tokio::test]
async fn test_three_cloud_fallback_serves_primary_when_healthy() {
    let openai_port = start_mock_upstream();
    let azure_port = start_mock_upstream();
    let bedrock_port = start_mock_upstream();

    let tmp = three_cloud_config(openai_port, azure_port, bedrock_port);
    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = http_client()
        .post(gw.url("/v1/gateway/openai/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "openai_three_cloud_fallback", "messages": []}"#)
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("body");
    assert_eq!(
        body,
        serde_json::json!({"model": OPENAI_MODEL, "messages": []}),
        "all legs healthy → the primary `openai` leg must serve; the echoed \
         model proves no failover to azure/bedrock fired",
    );
}

/// Primary (`openai`) returns `503`; the walker advances to the secondary
/// (`azure`), which is healthy. The echoed `model` is the secondary's,
/// proving the walker skipped the failed primary and stopped at azure rather
/// than running on to bedrock.
#[tokio::test]
async fn test_three_cloud_fallback_advances_to_secondary_on_primary_failure() {
    let (openai_port, _) = start_status_mock_upstream(
        503,
        vec![],
        serde_json::json!({"error": "openai primary down"}),
    );
    let azure_port = start_mock_upstream();
    let bedrock_port = start_mock_upstream();

    let tmp = three_cloud_config(openai_port, azure_port, bedrock_port);
    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = http_client()
        .post(gw.url("/v1/gateway/openai/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "openai_three_cloud_fallback", "messages": []}"#)
        .send()
        .await
        .expect("request failed");

    assert_eq!(
        resp.status(),
        200,
        "fallback must advance past the primary's 503"
    );
    let body: serde_json::Value = resp.json().await.expect("body");
    assert_eq!(
        body,
        serde_json::json!({"model": AZURE_MODEL, "messages": []}),
        "primary 503 → the secondary `azure` leg must serve and the walker \
         must stop there, not run on to bedrock",
    );
}

/// Primary (`openai`) and secondary (`azure`) both return `503`; the walker
/// advances through both to the tertiary (`bedrock_openai`), which is
/// healthy. The echoed `model` is the tertiary's, proving both upstream
/// failures were skipped in order.
#[tokio::test]
async fn test_three_cloud_fallback_advances_to_tertiary_on_primary_and_secondary_failure() {
    let (openai_port, _) = start_status_mock_upstream(
        503,
        vec![],
        serde_json::json!({"error": "openai primary down"}),
    );
    let (azure_port, _) = start_status_mock_upstream(
        503,
        vec![],
        serde_json::json!({"error": "azure secondary down"}),
    );
    let bedrock_port = start_mock_upstream();

    let tmp = three_cloud_config(openai_port, azure_port, bedrock_port);
    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = http_client()
        .post(gw.url("/v1/gateway/openai/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "openai_three_cloud_fallback", "messages": []}"#)
        .send()
        .await
        .expect("request failed");

    assert_eq!(
        resp.status(),
        200,
        "fallback must advance past both the primary's and secondary's 503s",
    );
    let body: serde_json::Value = resp.json().await.expect("body");
    assert_eq!(
        body,
        serde_json::json!({"model": BEDROCK_MODEL, "messages": []}),
        "primary + secondary 503 → the tertiary `bedrock_openai` leg must serve",
    );
}

/// The checked-in real-cloud fixture parses and passes cross-field
/// validation (provider + `special_route` resolution, single resolved kind
/// per entry). Asserted offline: hitting the entry through a *mismatched*
/// inbound schema (`anthropic` vs the entry's resolved
/// `openai_v1_chat_completions` kind) is rejected with 400 before any
/// upstream call, which only happens once the gateway has loaded the entry
/// and resolved all three legs' kinds. Pins the fixture against config
/// schema drift without making live cloud calls.
#[tokio::test]
async fn test_three_cloud_fallback_fixture_loads_and_validates() {
    // Dummy credentials so every leg's `env::` source resolves and the
    // gateway boots — redefining the env-credentialed legs makes them
    // user-specified, so an unresolvable source would abort startup. The
    // values are never sent upstream: the request below 400s on schema
    // mismatch before any leg is dispatched.
    let gw = start_gateway(
        Some(&fixture_path()),
        vec![
            ("OPENAI_API_KEY", "test-openai-key"),
            ("AZURE_AI_FOUNDRY_API_KEY", "test-azure-key"),
            ("AWS_BEARER_TOKEN_BEDROCK", "test-bedrock-token"),
        ],
    );

    let resp = http_client()
        .post(gw.url("/v1/gateway/anthropic/v1/messages"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "openai_three_cloud_fallback", "messages": []}"#)
        .send()
        .await
        .expect("request failed");

    assert_eq!(
        resp.status(),
        400,
        "the fixture's entry resolves to `openai_v1_chat_completions`; routing \
         it through the anthropic schema must be rejected as a schema mismatch, \
         which proves the gateway loaded and validated the three-cloud entry",
    );
}
