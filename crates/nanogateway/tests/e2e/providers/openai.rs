#![expect(
    clippy::disallowed_methods,
    reason = "e2e test reads `OPENAI_API_KEY` to drive the real OpenAI API"
)]

use crate::helpers::{GatewayProcess, start_gateway};

fn start_openai_gateway() -> GatewayProcess {
    let api_key = std::env::var("OPENAI_API_KEY").expect("`OPENAI_API_KEY` must be set");
    start_gateway(None, vec![("OPENAI_API_KEY", api_key.as_str())])
}

#[tokio::test]
async fn test_openai_chat_completions_returns_tokyo() {
    let gw = start_openai_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/proxy/openai/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "gpt-5-nano",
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

    assert_eq!(resp.status(), 200);
    let body = resp.text().await.expect("read body");
    assert!(
        body.to_ascii_lowercase().contains("tokyo"),
        "body did not mention Tokyo: {body}"
    );
}

#[tokio::test]
async fn test_openai_responses_returns_tokyo() {
    let gw = start_openai_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/proxy/openai/v1/responses"))
        .json(&serde_json::json!({
            "model": "gpt-5-nano",
            "input": "What is the capital of Japan?"
        }))
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body = resp.text().await.expect("read body");
    assert!(
        body.to_ascii_lowercase().contains("tokyo"),
        "body did not mention Tokyo: {body}"
    );
}
