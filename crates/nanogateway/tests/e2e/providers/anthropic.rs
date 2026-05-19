#![expect(
    clippy::disallowed_methods,
    reason = "e2e test reads `ANTHROPIC_API_KEY` to drive the real Anthropic API"
)]

use crate::helpers::{GatewayProcess, start_gateway};

const ANTHROPIC_MODEL: &str = "claude-haiku-4-5";
const ANTHROPIC_VERSION: &str = "2023-06-01";

fn start_anthropic_gateway() -> GatewayProcess {
    let api_key = std::env::var("ANTHROPIC_API_KEY").expect("`ANTHROPIC_API_KEY` must be set");
    start_gateway(None, vec![("ANTHROPIC_API_KEY", api_key.as_str())])
}

#[tokio::test]
async fn test_anthropic_messages_returns_tokyo() {
    let gw = start_anthropic_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/proxy/anthropic/v1/messages"))
        .header("anthropic-version", ANTHROPIC_VERSION)
        .json(&serde_json::json!({
            "model": ANTHROPIC_MODEL,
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
async fn test_anthropic_chat_completions_returns_tokyo() {
    let gw = start_anthropic_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/proxy/anthropic/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": ANTHROPIC_MODEL,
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
