#![expect(
    clippy::disallowed_methods,
    reason = "e2e test reads `MISTRAL_API_KEY` to drive the real Mistral API"
)]

use crate::helpers::{GatewayProcess, start_gateway};

const MISTRAL_MODEL: &str = "mistral-small-latest";
// Mistral's Chat Completions API is OpenAI-compatible and rooted at
// `/v1/chat/completions` on `api.mistral.ai`. The builtin `mistral`
// provider in `defaults.toml` routes
// `/v1/proxy/mistral/v1/chat/completions` accordingly.
const CHAT_COMPLETIONS_PATH: &str = "/v1/proxy/mistral/v1/chat/completions";

fn start_mistral_gateway() -> GatewayProcess {
    let api_key = std::env::var("MISTRAL_API_KEY").expect("`MISTRAL_API_KEY` must be set");
    start_gateway(None, vec![("MISTRAL_API_KEY", api_key.as_str())])
}

#[tokio::test]
async fn test_mistral_chat_completions_returns_tokyo() {
    let gw = start_mistral_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url(CHAT_COMPLETIONS_PATH))
        .json(&serde_json::json!({
            "model": MISTRAL_MODEL,
            "messages": [
                {
                    "role": "user",
                    "content": "What is the capital of Japan?"
                }
            ],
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
async fn test_mistral_stream_chat_completions_returns_tokyo() {
    let gw = start_mistral_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url(CHAT_COMPLETIONS_PATH))
        .header("Accept", "text/event-stream")
        .json(&serde_json::json!({
            "model": MISTRAL_MODEL,
            "stream": true,
            "messages": [
                {
                    "role": "user",
                    "content": "What is the capital of Japan?"
                }
            ],
        }))
        .send()
        .await
        .expect("request failed");

    let status = resp.status();
    let body = resp.text().await.expect("read body");
    assert_eq!(status, 200, "body: {body}");

    // Validate the response is *actually* streamed, not a buffered 200
    // pretending to be one — collecting `.text()` would otherwise pass
    // regardless. Counting `data:` event prefixes is a cheap proxy for
    // "this came over the wire as SSE frames"; Mistral's OpenAI-compat
    // endpoint emits one frame per token-delta plus a terminal `[DONE]`
    // event.
    let data_frames = body.lines().filter(|l| l.starts_with("data:")).count();
    assert!(
        data_frames > 1,
        "expected >1 SSE `data:` frame in the streamed response, got {data_frames}: {body}"
    );
    assert!(
        body.contains("[DONE]"),
        "expected `[DONE]` terminator in the SSE stream, got: {body}"
    );
    assert!(
        body.to_ascii_lowercase().contains("tokyo"),
        "streamed body did not mention Tokyo: {body}"
    );
}

#[tokio::test]
async fn test_mistral_chat_completions_rejects_unknown_model() {
    let gw = start_mistral_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url(CHAT_COMPLETIONS_PATH))
        .json(&serde_json::json!({
            "model": "definitely-not-a-real-mistral-model",
            "messages": [
                {
                    "role": "user",
                    "content": "Hello"
                }
            ],
        }))
        .send()
        .await
        .expect("request failed");

    let status = resp.status();
    let body = resp.text().await.expect("read body");
    assert!(
        status.is_client_error(),
        "expected a 4xx from Mistral for an unknown model id, got {status}: {body}"
    );
    let parsed: serde_json::Value = serde_json::from_str(&body)
        .unwrap_or_else(|e| panic!("error response was not valid JSON ({e}): {body}"));
    assert_eq!(
        parsed.get("object").and_then(serde_json::Value::as_str),
        Some("error"),
        "expected `object: \"error\"` in the JSON envelope, got: {body}"
    );
    assert!(
        parsed
            .get("message")
            .is_some_and(serde_json::Value::is_string),
        "expected a string `message` in the JSON envelope, got: {body}"
    );
}
