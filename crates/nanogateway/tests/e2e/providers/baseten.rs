#![expect(
    clippy::disallowed_methods,
    reason = "e2e test reads `BASETEN_API_KEY` to drive the real Baseten API"
)]

use super::assertions::{assert_openai_sse_stream, extract_openai_sse_content};
use crate::helpers::{GatewayProcess, start_gateway};

// Mirrors the model id pinned in `baseten_chat_simple.py`. Baseten's
// Model APIs surface third-party open-source models through the OpenAI
// chat-completions wire format.
const BASETEN_MODEL: &str = "moonshotai/Kimi-K2.6";
// Baseten's OpenAI-compatible Chat Completions endpoint is rooted at
// `/v1/chat/completions` on `inference.baseten.co`. The builtin
// `baseten` provider in `defaults.toml` routes
// `/v1/proxy/baseten/v1/chat/completions` accordingly.
const CHAT_COMPLETIONS_PATH: &str = "/v1/proxy/baseten/v1/chat/completions";

fn start_baseten_gateway() -> GatewayProcess {
    let api_key = std::env::var("BASETEN_API_KEY").expect("`BASETEN_API_KEY` must be set");
    start_gateway(None, vec![("BASETEN_API_KEY", api_key.as_str())])
}

#[tokio::test]
async fn test_baseten_chat_completions_returns_tokyo() {
    let gw = start_baseten_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url(CHAT_COMPLETIONS_PATH))
        .json(&serde_json::json!({
            "model": BASETEN_MODEL,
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
async fn test_baseten_stream_chat_completions_returns_tokyo() {
    let gw = start_baseten_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url(CHAT_COMPLETIONS_PATH))
        .header("Accept", "text/event-stream")
        .json(&serde_json::json!({
            "model": BASETEN_MODEL,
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
    assert_openai_sse_stream(&body);
    // Kimi-K2.6 wraps the answer in markdown bold (`**Tokyo**`) and the
    // tokenizer splits it across two `delta.content` frames (`**Tok` +
    // `yo**`), so substring-searching the raw body for `"tokyo"` would
    // miss it. Reassembling the deltas mirrors what an OpenAI SDK
    // client sees.
    let content = extract_openai_sse_content(&body);
    assert!(
        content.to_ascii_lowercase().contains("tokyo"),
        "streamed content did not mention Tokyo (content: {content:?}, full body: {body})"
    );
}

#[tokio::test]
async fn test_baseten_chat_completions_rejects_unknown_model() {
    let gw = start_baseten_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url(CHAT_COMPLETIONS_PATH))
        .json(&serde_json::json!({
            // `org/model` is the Baseten Model APIs format (`moonshotai/Kimi-K2.6` etc.);
            // using the same shape here exercises the "model not served" path,
            // not a "malformed id" path.
            "model": "definitely/not-a-real-baseten-model",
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
        "expected a 4xx from Baseten for an unknown model id, got {status}: {body}"
    );
    // Baseten's error envelope is `{"error": "<message>"}` — a *string*,
    // not the OpenAI-standard `{"error": {"message": "...", ...}}` object.
    // The shared `assert_openai_error_envelope` helper assumes the object
    // shape, so we inline the string-shape check here (matching the
    // pattern xAI uses, which also returns a string `error`).
    let parsed: serde_json::Value = serde_json::from_str(&body)
        .unwrap_or_else(|e| panic!("error response was not valid JSON ({e}): {body}"));
    assert!(
        parsed
            .get("error")
            .is_some_and(serde_json::Value::is_string),
        "expected a string `error` in the JSON envelope, got: {body}"
    );
}
