#![expect(
    clippy::disallowed_methods,
    reason = "e2e test reads `AZURE_EAST2_API_KEY` to drive the real Microsoft Foundry Anthropic surface"
)]

use crate::helpers::{GatewayProcess, http_client, start_gateway, write_config};

const ANTHROPIC_VERSION: &str = "2023-06-01";
const AZURE_ANTHROPIC_MODEL: &str = "claude-haiku-4-5";
// Claude on Foundry speaks native Anthropic Messages at
// `/anthropic/v1/messages` — same request/response/streaming shape
// as direct Anthropic. Auth is `x-api-key`. Targets a different
// Foundry resource than the Azure OpenAI tests
// (`t0-dev-eastus2-resource` vs. `t0-azure-openai-east`) because
// Claude on Foundry is only deployed to the East US 2 resource — each
// resource has its own api-key, so this file reads `AZURE_EAST2_API_KEY`
// rather than the OpenAI tests' `AZURE_AI_FOUNDRY_API_KEY`.
const AZURE_FOUNDRY_HOSTNAME: &str = "t0-dev-eastus2-resource.services.ai.azure.com";
const MESSAGES_PATH: &str = "/v1/proxy/azure_anthropic/anthropic/v1/messages";

// Treats `Ok("")` the same as `Err` — CI's `${{ vars.X }}` and compose's
// `${X:-}` both materialize unset vars as empty strings, which would
// otherwise sneak past the unwrap and start the gateway with an empty
// api-key.
fn required_env(name: &str) -> String {
    let val = std::env::var(name)
        .unwrap_or_else(|_| panic!("`{name}` must be set for the Azure Anthropic e2e"));
    assert!(
        !val.is_empty(),
        "`{name}` must be non-empty for the Azure Anthropic e2e"
    );
    val
}

fn azure_anthropic_config() -> tempfile::NamedTempFile {
    let toml = format!(
        r#"
        [providers.azure_anthropic]
        hostname = "{AZURE_FOUNDRY_HOSTNAME}"
        credentials = [{{ type = "header", source = "env::AZURE_EAST2_API_KEY", header = "x-api-key" }}]
        special_routes = [
            {{ type = "anthropic_v1_messages", route = "/anthropic/v1/messages" }},
        ]
        "#
    );
    write_config(&toml)
}

fn start_azure_anthropic_gateway() -> GatewayProcess {
    let api_key = required_env("AZURE_EAST2_API_KEY");
    let cfg = azure_anthropic_config();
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
/// in `start_azure_anthropic_gateway`).
fn start_azure_anthropic_gateway_with_bad_key() -> GatewayProcess {
    let _real_key = required_env("AZURE_EAST2_API_KEY");
    let cfg = azure_anthropic_config();
    let gw = start_gateway(
        Some(cfg.path()),
        vec![("AZURE_EAST2_API_KEY", "not-a-real-azure-east2-api-key")],
    );
    drop(cfg);
    gw
}

#[tokio::test]
async fn test_azure_anthropic_messages_returns_tokyo() {
    let gw = start_azure_anthropic_gateway();

    let resp = http_client()
        .post(gw.url(MESSAGES_PATH))
        .header("anthropic-version", ANTHROPIC_VERSION)
        .json(&serde_json::json!({
            "model": AZURE_ANTHROPIC_MODEL,
            "max_tokens": 64,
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
async fn test_azure_anthropic_stream_messages_returns_tokyo() {
    let gw = start_azure_anthropic_gateway();

    let resp = http_client()
        .post(gw.url(MESSAGES_PATH))
        .header("anthropic-version", ANTHROPIC_VERSION)
        .header("Accept", "text/event-stream")
        .json(&serde_json::json!({
            "model": AZURE_ANTHROPIC_MODEL,
            "stream": true,
            "max_tokens": 64,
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

    // Anthropic SSE uses named events (`event: message_start`,
    // `event: content_block_delta`, ..., `event: message_stop`)
    // rather than the OpenAI `[DONE]` terminator. Require at least
    // one `content_block_delta` (proves text actually streamed) and
    // a `message_stop` terminator.
    let delta_events = body
        .lines()
        .filter(|l| l.starts_with("event: content_block_delta"))
        .count();
    assert!(
        delta_events > 0,
        "expected at least one `event: content_block_delta` line, got 0: {body}"
    );
    assert!(
        body.contains("event: message_stop"),
        "expected `event: message_stop` terminator, got: {body}"
    );
    assert!(
        body.to_ascii_lowercase().contains("tokyo"),
        "streamed body did not mention Tokyo: {body}"
    );
}

#[tokio::test]
async fn test_azure_anthropic_messages_rejects_invalid_api_key() {
    // Gateway injects `x-api-key: $AZURE_EAST2_API_KEY` from the env.
    // With a bogus key Foundry must return 4xx and the gateway must
    // pass that status + error envelope through unchanged.
    let gw = start_azure_anthropic_gateway_with_bad_key();

    let resp = http_client()
        .post(gw.url(MESSAGES_PATH))
        .header("anthropic-version", ANTHROPIC_VERSION)
        .json(&serde_json::json!({
            "model": AZURE_ANTHROPIC_MODEL,
            "max_tokens": 16,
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
    // Anthropic's error envelope is `{"type": "error", "error": {...}}`.
    // Parse rather than substring-match so a body like `"errored: ..."`
    // at the wrong nesting can't falsely pass.
    let parsed: serde_json::Value = serde_json::from_str(&body)
        .unwrap_or_else(|e| panic!("error response was not valid JSON ({e}): {body}"));
    assert!(
        parsed
            .get("error")
            .is_some_and(serde_json::Value::is_object),
        "expected an `error` object in the JSON envelope, got: {body}"
    );
}

#[tokio::test]
async fn test_azure_anthropic_messages_rejects_unknown_model() {
    // Anthropic-shape error envelope is `{"type": "error", "error":
    // {"type": ..., "message": ...}}`. Foundry forwards Anthropic's
    // error shape verbatim, so the same parse + `body["error"]
    // .is_object()` check we use for direct Anthropic applies here.
    let gw = start_azure_anthropic_gateway();

    let resp = http_client()
        .post(gw.url(MESSAGES_PATH))
        .header("anthropic-version", ANTHROPIC_VERSION)
        .json(&serde_json::json!({
            "model": "definitely-not-a-real-azure-anthropic-model",
            "max_tokens": 64,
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
    let parsed: serde_json::Value = serde_json::from_str(&body)
        .unwrap_or_else(|e| panic!("error response was not valid JSON ({e}): {body}"));
    assert!(
        parsed
            .get("error")
            .is_some_and(serde_json::Value::is_object),
        "expected an `error` object in the JSON envelope, got: {body}"
    );
}
