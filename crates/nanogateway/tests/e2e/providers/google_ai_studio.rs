#![expect(
    clippy::disallowed_methods,
    reason = "e2e test reads `GEMINI_API_KEY` to drive the real Google AI Studio API"
)]

use crate::helpers::{GatewayProcess, start_gateway};

const GOOGLE_AI_STUDIO_MODEL: &str = "gemini-2.5-flash";

fn start_google_ai_studio_gateway() -> GatewayProcess {
    let api_key = std::env::var("GEMINI_API_KEY").expect("`GEMINI_API_KEY` must be set");
    start_gateway(None, vec![("GEMINI_API_KEY", api_key.as_str())])
}

#[tokio::test]
async fn test_google_ai_studio_generate_content_returns_tokyo() {
    let gw = start_google_ai_studio_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url(&format!(
            "/v1/proxy/google_ai_studio/v1beta/models/{GOOGLE_AI_STUDIO_MODEL}:generateContent"
        )))
        .json(&serde_json::json!({
            "contents": [
                {
                    "parts": [
                        {
                            "text": "What is the capital of Japan? Answer in one word."
                        }
                    ]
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
async fn test_google_ai_studio_stream_generate_content_returns_tokyo() {
    let gw = start_google_ai_studio_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url(&format!(
            "/v1/proxy/google_ai_studio/v1beta/models/{GOOGLE_AI_STUDIO_MODEL}:streamGenerateContent?alt=sse"
        )))
        .header("Accept", "text/event-stream")
        .json(&serde_json::json!({
            "contents": [
                {
                    "parts": [
                        {
                            "text": "What is the capital of Japan? Answer in one word."
                        }
                    ]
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
async fn test_google_ai_studio_openai_chat_completions_returns_tokyo() {
    let gw = start_google_ai_studio_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/proxy/google_ai_studio/v1beta/openai/chat/completions"))
        .json(&serde_json::json!({
            "model": GOOGLE_AI_STUDIO_MODEL,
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
