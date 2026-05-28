#![expect(
    clippy::disallowed_methods,
    reason = "e2e test reads `AZURE_EAST2_API_KEY` to drive the real Microsoft Foundry models inference surface"
)]

use super::assertions::{assert_openai_error_envelope, assert_openai_sse_stream};
use crate::helpers::{GatewayProcess, http_client, start_gateway, write_config};

const AZURE_OSS_MODEL: &str = "Kimi-K2.5";
// Foundry's `/models/chat/completions` endpoint serves OSS / serverless
// deployments (Llama, Mistral, Phi, Kimi, etc.) in the OpenAI Chat
// Completions wire format with `model` selection in the body — so the
// special_route is a single literal, unlike Azure OpenAI Service's
// deployment-in-URL pattern. Auth is `api-key`. Targets the
// `t0-dev-eastus2-resource` Foundry resource (same one the Azure
// Anthropic tests use) because that's where Kimi-K2.5 is deployed; each
// resource has its own per-resource api-key, so this file reads
// `AZURE_EAST2_API_KEY` rather than the Azure OpenAI tests'
// `AZURE_AI_FOUNDRY_API_KEY` (which belongs to `t0-azure-openai-east`).
const AZURE_FOUNDRY_HOSTNAME: &str = "t0-dev-eastus2-resource.services.ai.azure.com";
// Foundry's `/models` inference surface uses dated api-version strings
// (no rolling `v1` equivalent like Azure OpenAI Service has).
const API_VERSION: &str = "2024-05-01-preview";

// Treats `Ok("")` the same as `Err` — CI's `${{ vars.X }}` and compose's
// `${X:-}` both materialize unset vars as empty strings, which would
// otherwise sneak past the unwrap and start the gateway with an empty
// api-key.
fn required_env(name: &str) -> String {
    let val = std::env::var(name)
        .unwrap_or_else(|_| panic!("`{name}` must be set for the Azure OSS e2e"));
    assert!(
        !val.is_empty(),
        "`{name}` must be non-empty for the Azure OSS e2e"
    );
    val
}

fn azure_oss_config() -> tempfile::NamedTempFile {
    let toml = format!(
        r#"
        [providers.azure_oss]
        hostname = "{AZURE_FOUNDRY_HOSTNAME}"
        credentials = [{{ type = "header", source = "env::AZURE_EAST2_API_KEY", header = "api-key" }}]
        special_routes = [
            {{ type = "openai_v1_chat_completions", route = "/models/chat/completions" }},
        ]
        "#
    );
    write_config(&toml)
}

fn start_azure_oss_gateway() -> GatewayProcess {
    let api_key = required_env("AZURE_EAST2_API_KEY");
    let cfg = azure_oss_config();
    let gw = start_gateway(
        Some(cfg.path()),
        vec![("AZURE_EAST2_API_KEY", api_key.as_str())],
    );
    drop(cfg);
    gw
}

/// Starts a gateway with a deliberately invalid `AZURE_EAST2_API_KEY` so
/// the upstream returns a 401. We still gate on the real key being
/// present so that environments without Foundry access skip this test
/// the same way they skip the happy-path tests (via the `expect` panic
/// in `start_azure_oss_gateway`).
fn start_azure_oss_gateway_with_bad_key() -> GatewayProcess {
    let _real_key = required_env("AZURE_EAST2_API_KEY");
    let cfg = azure_oss_config();
    let gw = start_gateway(
        Some(cfg.path()),
        vec![("AZURE_EAST2_API_KEY", "not-a-real-azure-east2-api-key")],
    );
    drop(cfg);
    gw
}

fn chat_completions_path() -> String {
    format!("/v1/proxy/azure_oss/models/chat/completions?api-version={API_VERSION}")
}

#[tokio::test]
async fn test_azure_oss_chat_completions_returns_tokyo() {
    let gw = start_azure_oss_gateway();

    let resp = http_client()
        .post(gw.url(&chat_completions_path()))
        .json(&serde_json::json!({
            "model": AZURE_OSS_MODEL,
            "messages": [
                {
                    "role": "user",
                    "content": "What is the capital of Japan?"
                }
            ]
        }))
        .send()
        .await
        .expect("request failed");

    let status = resp.status();
    let body = resp.text().await.expect("read body");
    assert_eq!(status, 200, "body: {body}");
    assert!(
        body.to_ascii_lowercase().contains("tokyo"),
        "body did not mention Tokyo: {body}"
    );
}

#[tokio::test]
async fn test_azure_oss_stream_chat_completions_returns_tokyo() {
    let gw = start_azure_oss_gateway();

    let resp = http_client()
        .post(gw.url(&chat_completions_path()))
        .header("Accept", "text/event-stream")
        .json(&serde_json::json!({
            "model": AZURE_OSS_MODEL,
            "stream": true,
            "messages": [
                {
                    "role": "user",
                    "content": "What is the capital of Japan?"
                }
            ]
        }))
        .send()
        .await
        .expect("request failed");

    let status = resp.status();
    let body = resp.text().await.expect("read body");
    assert_eq!(status, 200, "body: {body}");
    assert_openai_sse_stream(&body);
    assert!(
        body.to_ascii_lowercase().contains("tokyo"),
        "streamed body did not mention Tokyo: {body}"
    );
}

#[tokio::test]
async fn test_azure_oss_chat_completions_rejects_invalid_api_key() {
    // Gateway injects `api-key: $AZURE_EAST2_API_KEY` from the env.
    // With a bogus key Foundry must return 4xx and the gateway must
    // pass that status + error envelope through unchanged.
    let gw = start_azure_oss_gateway_with_bad_key();

    let resp = http_client()
        .post(gw.url(&chat_completions_path()))
        .json(&serde_json::json!({
            "model": AZURE_OSS_MODEL,
            "messages": [
                {
                    "role": "user",
                    "content": "Hello"
                }
            ]
        }))
        .send()
        .await
        .expect("request failed");

    let status = resp.status();
    let body = resp.text().await.expect("read body");
    assert!(
        status.is_client_error(),
        "expected a 4xx from Foundry for an invalid api key, got {status}: {body}"
    );
    assert_openai_error_envelope(&body);
}

#[tokio::test]
async fn test_azure_oss_chat_completions_rejects_unknown_model() {
    let gw = start_azure_oss_gateway();

    let resp = http_client()
        .post(gw.url(&chat_completions_path()))
        .json(&serde_json::json!({
            "model": "definitely-not-a-real-foundry-oss-model",
            "messages": [
                {
                    "role": "user",
                    "content": "Hello"
                }
            ]
        }))
        .send()
        .await
        .expect("request failed");

    let status = resp.status();
    let body = resp.text().await.expect("read body");
    assert!(
        status.is_client_error(),
        "expected a 4xx from Foundry for an unknown model, got {status}: {body}"
    );
    assert_openai_error_envelope(&body);
}
