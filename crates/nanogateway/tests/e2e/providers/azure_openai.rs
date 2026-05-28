#![expect(
    clippy::disallowed_methods,
    reason = "e2e test reads `AZURE_AI_FOUNDRY_API_KEY` to drive the real Microsoft Foundry Azure OpenAI surface"
)]

use super::assertions::{
    assert_openai_error_envelope, assert_openai_sse_stream, extract_openai_sse_content,
};
use crate::helpers::{GatewayProcess, http_client, start_gateway, write_config};

// Azure OpenAI Service on Foundry speaks the same OpenAI Chat
// Completions wire format as direct OpenAI, just with a per-tenant
// resource hostname + `api-key` auth (not `Authorization: Bearer ...`).
// Targets the v1 API surface (`/openai/v1/chat/completions`), which
// drops the legacy `/openai/deployments/<dep>/...` URL shape and the
// `api-version` query parameter in favor of body-based `model`
// selection. The hostname and deployment id are per-tenant so they're
// read from env at start time rather than hardcoded.
const CHAT_COMPLETIONS_PATH: &str = "/v1/proxy/azure_openai/openai/v1/chat/completions";

// Treats `Ok("")` the same as `Err` — CI's `${{ vars.X }}` and compose's
// `${X:-}` both materialize unset vars as empty strings, which would
// otherwise sneak past the unwrap and start the gateway with `hostname
// = ""` or send `model: ""`.
fn required_env(name: &str) -> String {
    let val = std::env::var(name)
        .unwrap_or_else(|_| panic!("`{name}` must be set for the Azure OpenAI e2e"));
    assert!(
        !val.is_empty(),
        "`{name}` must be non-empty for the Azure OpenAI e2e"
    );
    val
}

fn foundry_hostname() -> String {
    required_env("AZURE_AI_FOUNDRY_HOSTNAME")
}

fn foundry_deployment() -> String {
    required_env("AZURE_AI_FOUNDRY_DEPLOYMENT")
}

fn azure_config(hostname: &str) -> tempfile::NamedTempFile {
    let toml = format!(
        r#"
        [providers.azure_openai]
        hostname = "{hostname}"
        credentials = [{{ type = "header", source = "env::AZURE_AI_FOUNDRY_API_KEY", header = "api-key" }}]
        special_routes = [
            {{ type = "openai_v1_chat_completions", route = "/openai/v1/chat/completions" }},
        ]
        "#
    );
    write_config(&toml)
}

fn start_azure_openai_gateway() -> GatewayProcess {
    let api_key = required_env("AZURE_AI_FOUNDRY_API_KEY");
    let hostname = foundry_hostname();
    let cfg = azure_config(&hostname);
    let gw = start_gateway(
        Some(cfg.path()),
        vec![("AZURE_AI_FOUNDRY_API_KEY", api_key.as_str())],
    );
    drop(cfg);
    gw
}

/// Starts a gateway with a deliberately invalid `AZURE_AI_FOUNDRY_API_KEY`
/// so the upstream returns a 401. We still gate on the real key being
/// present so that environments without Foundry access skip this test
/// the same way they skip the happy-path tests (via the `expect` panic
/// in `start_azure_openai_gateway`).
fn start_azure_openai_gateway_with_bad_key() -> GatewayProcess {
    let _real_key = required_env("AZURE_AI_FOUNDRY_API_KEY");
    let hostname = foundry_hostname();
    let cfg = azure_config(&hostname);
    let gw = start_gateway(
        Some(cfg.path()),
        vec![(
            "AZURE_AI_FOUNDRY_API_KEY",
            "not-a-real-azure-ai-foundry-api-key",
        )],
    );
    drop(cfg);
    gw
}

#[tokio::test]
async fn test_azure_openai_chat_completions_returns_tokyo() {
    let gw = start_azure_openai_gateway();
    let deployment = foundry_deployment();

    let resp = http_client()
        .post(gw.url(CHAT_COMPLETIONS_PATH))
        .json(&serde_json::json!({
            "model": deployment,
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
async fn test_azure_openai_stream_chat_completions_returns_tokyo() {
    let gw = start_azure_openai_gateway();
    let deployment = foundry_deployment();

    let resp = http_client()
        .post(gw.url(CHAT_COMPLETIONS_PATH))
        .header("Accept", "text/event-stream")
        .json(&serde_json::json!({
            "model": deployment,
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
    let content = extract_openai_sse_content(&body);
    assert!(
        content.to_ascii_lowercase().contains("tokyo"),
        "reassembled stream content did not mention Tokyo: {content}"
    );
}

#[tokio::test]
async fn test_azure_openai_chat_completions_rejects_invalid_api_key() {
    // Gateway injects `api-key: $AZURE_AI_FOUNDRY_API_KEY` from the
    // env. With a bogus key Azure must return 4xx and the gateway must
    // pass that status + error envelope through unchanged.
    let gw = start_azure_openai_gateway_with_bad_key();
    let deployment = foundry_deployment();

    let resp = http_client()
        .post(gw.url(CHAT_COMPLETIONS_PATH))
        .json(&serde_json::json!({
            "model": deployment,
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
        "expected a 4xx from Azure for an invalid api key, got {status}: {body}"
    );
    assert_openai_error_envelope(&body);
}

#[tokio::test]
async fn test_azure_openai_chat_completions_rejects_unknown_model() {
    // v1 surface puts the deployment in the body's `model` field, so an
    // unknown deployment surfaces as Azure rejecting the request rather
    // than the gateway falling through to generic proxy.
    let gw = start_azure_openai_gateway();

    let resp = http_client()
        .post(gw.url(CHAT_COMPLETIONS_PATH))
        .json(&serde_json::json!({
            "model": "definitely-not-a-real-azure-deployment",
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
        "expected a 4xx from Azure for an unknown deployment, got {status}: {body}"
    );
    assert_openai_error_envelope(&body);
}
