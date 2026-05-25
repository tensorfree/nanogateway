#![expect(
    clippy::disallowed_methods,
    reason = "e2e test reads `OPENROUTER_API_KEY` to drive the real OpenRouter API"
)]

use super::assertions::{assert_openai_error_envelope, assert_openai_sse_stream};
use crate::helpers::{GatewayProcess, start_gateway};

const OPENROUTER_MODEL: &str = "openai/gpt-4o-mini";
// OpenRouter speaks the OpenAI Chat Completions wire format, rooted at
// `/api/v1/chat/completions` rather than the bare `/v1/...` that OpenAI
// itself uses. The builtin `openrouter` provider in `defaults.toml`
// routes `/v1/proxy/openrouter/api/v1/chat/completions` accordingly.
const CHAT_COMPLETIONS_PATH: &str = "/v1/proxy/openrouter/api/v1/chat/completions";

fn start_openrouter_gateway() -> GatewayProcess {
    let api_key = std::env::var("OPENROUTER_API_KEY").expect("`OPENROUTER_API_KEY` must be set");
    start_gateway(None, vec![("OPENROUTER_API_KEY", api_key.as_str())])
}

#[tokio::test]
async fn test_openrouter_chat_completions_returns_tokyo() {
    let gw = start_openrouter_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url(CHAT_COMPLETIONS_PATH))
        .json(&serde_json::json!({
            "model": OPENROUTER_MODEL,
            "messages": [
                {
                    "role": "user",
                    "content": "What is the capital of Japan?"
                }
            ],
            // Pin the underlying backend to OpenAI so the response is
            // deterministic across reruns. Without this OpenRouter is
            // free to swing between OpenAI / Azure / other compatible
            // hosts, and the body shape (token counts, finish reasons)
            // drifts. See `openrouter_chat_simple.py` for the matching
            // SDK-side pin.
            "provider": {
                "order": ["OpenAI"],
                "allow_fallbacks": false,
            },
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
async fn test_openrouter_stream_chat_completions_returns_tokyo() {
    let gw = start_openrouter_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url(CHAT_COMPLETIONS_PATH))
        .header("Accept", "text/event-stream")
        .json(&serde_json::json!({
            "model": OPENROUTER_MODEL,
            "stream": true,
            "messages": [
                {
                    "role": "user",
                    "content": "What is the capital of Japan?"
                }
            ],
            "provider": {
                "order": ["OpenAI"],
                "allow_fallbacks": false,
            },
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
async fn test_openrouter_chat_completions_rejects_unknown_model() {
    // OpenRouter responds with 4xx + a JSON `{"error": {...}}` envelope
    // when the model id doesn't match any of its known routes. Asserting
    // the gateway surfaces both the upstream status and the body shape
    // verifies the OpenAI-compatible error pass-through works end-to-end
    // for this provider — not just the happy path.
    let gw = start_openrouter_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url(CHAT_COMPLETIONS_PATH))
        .json(&serde_json::json!({
            "model": "definitely/not-a-real-openrouter-model",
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
        "expected a 4xx from OpenRouter for an unknown model id, got {status}: {body}"
    );
    assert_openai_error_envelope(&body);
}
