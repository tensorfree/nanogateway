#![expect(
    clippy::disallowed_methods,
    reason = "e2e test reads `FIREWORKS_API_KEY` to drive the real Fireworks API"
)]

use crate::helpers::{GatewayProcess, start_gateway};

const FIREWORKS_MODEL: &str = "accounts/fireworks/models/deepseek-v4-pro";
// Fireworks' Chat Completions API is OpenAI-compatible but rooted at
// `/inference/v1/chat/completions` on `api.fireworks.ai`. The builtin
// `fireworks` provider in `defaults.toml` routes
// `/v1/proxy/fireworks/inference/v1/chat/completions` accordingly.
const CHAT_COMPLETIONS_PATH: &str = "/v1/proxy/fireworks/inference/v1/chat/completions";

fn start_fireworks_gateway() -> GatewayProcess {
    let api_key = std::env::var("FIREWORKS_API_KEY").expect("`FIREWORKS_API_KEY` must be set");
    start_gateway(None, vec![("FIREWORKS_API_KEY", api_key.as_str())])
}

#[tokio::test]
async fn test_fireworks_chat_completions_returns_tokyo() {
    let gw = start_fireworks_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url(CHAT_COMPLETIONS_PATH))
        .json(&serde_json::json!({
            "model": FIREWORKS_MODEL,
            "messages": [
                {
                    "role": "user",
                    "content": "What is the capital of Japan?"
                }
            ],
            // deepseek-v4-pro is a hybrid reasoning model; with thinking
            // enabled the model spends extra tokens (and wall-clock time)
            // on reasoning before producing the answer. Disabling keeps
            // the test fast and the response shape simple. Mirrors the
            // Python client in `fireworks_chat_simple.py`.
            "thinking": {"type": "disabled"},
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
async fn test_fireworks_stream_chat_completions_returns_tokyo() {
    let gw = start_fireworks_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url(CHAT_COMPLETIONS_PATH))
        .header("Accept", "text/event-stream")
        .json(&serde_json::json!({
            "model": FIREWORKS_MODEL,
            "stream": true,
            "messages": [
                {
                    "role": "user",
                    "content": "What is the capital of Japan?"
                }
            ],
            "thinking": {"type": "disabled"},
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
    // "this came over the wire as SSE frames"; Fireworks' OpenAI-compat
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
async fn test_fireworks_chat_completions_rejects_unknown_model() {
    let gw = start_fireworks_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url(CHAT_COMPLETIONS_PATH))
        .json(&serde_json::json!({
            "model": "accounts/fireworks/models/definitely-not-a-real-fireworks-model",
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
        "expected a 4xx from Fireworks for an unknown model id, got {status}: {body}"
    );
    let parsed: serde_json::Value = serde_json::from_str(&body)
        .unwrap_or_else(|e| panic!("error response was not valid JSON ({e}): {body}"));
    assert!(
        parsed
            .get("error")
            .is_some_and(serde_json::Value::is_object),
        "expected an `error` object in the JSON envelope, got: {body}"
    );
    assert!(
        parsed
            .get("error")
            .and_then(|e| e.get("message"))
            .is_some_and(serde_json::Value::is_string),
        "expected a string `error.message` in the JSON envelope, got: {body}"
    );
}
