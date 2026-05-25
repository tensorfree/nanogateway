#![expect(
    clippy::disallowed_methods,
    reason = "e2e test reads `OPENAI_API_KEY` to drive the real OpenAI API"
)]

use super::assertions::{assert_openai_error_envelope, assert_openai_sse_stream};
use crate::helpers::{GatewayProcess, start_gateway};

const CHAT_MODEL: &str = "gpt-5-nano";
const EMBEDDING_MODEL: &str = "text-embedding-3-small";

fn start_openai_gateway() -> GatewayProcess {
    let api_key = std::env::var("OPENAI_API_KEY").expect("`OPENAI_API_KEY` must be set");
    start_gateway(None, vec![("OPENAI_API_KEY", api_key.as_str())])
}

/// Starts a gateway with a deliberately invalid `OPENAI_API_KEY` so the
/// upstream returns a 401. We still gate on the real key being present so
/// that environments without OpenAI access skip this test the same way
/// they skip the happy-path tests (via the `expect` panic in
/// `start_openai_gateway`).
fn start_openai_gateway_with_bad_key() -> GatewayProcess {
    let _real_key = std::env::var("OPENAI_API_KEY").expect("`OPENAI_API_KEY` must be set");
    start_gateway(None, vec![("OPENAI_API_KEY", "sk-not-a-real-key")])
}

#[tokio::test]
async fn test_openai_chat_completions_returns_tokyo() {
    let gw = start_openai_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/proxy/openai/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": CHAT_MODEL,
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
async fn test_openai_stream_chat_completions_returns_tokyo() {
    let gw = start_openai_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/proxy/openai/v1/chat/completions"))
        .header("Accept", "text/event-stream")
        .json(&serde_json::json!({
            "model": CHAT_MODEL,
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
async fn test_openai_chat_completions_rejects_invalid_api_key() {
    // Gateway injects `Authorization: Bearer $OPENAI_API_KEY` from the
    // env. With a bogus key OpenAI must return 401 and the gateway must
    // pass that status + error envelope through unchanged.
    let gw = start_openai_gateway_with_bad_key();

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/proxy/openai/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": CHAT_MODEL,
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
    assert_eq!(
        status, 401,
        "expected 401 from OpenAI for an invalid api key, got {status}: {body}"
    );
    assert_openai_error_envelope(&body);
}

#[tokio::test]
async fn test_openai_chat_completions_rejects_unknown_model() {
    let gw = start_openai_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/proxy/openai/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "definitely-not-a-real-openai-model",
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
        "expected a 4xx from OpenAI for an unknown model id, got {status}: {body}"
    );
    assert_openai_error_envelope(&body);
}

#[tokio::test]
async fn test_openai_embeddings_returns_vector() {
    let gw = start_openai_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/proxy/openai/v1/embeddings"))
        .json(&serde_json::json!({
            "model": EMBEDDING_MODEL,
            "input": "What is the capital of Japan?"
        }))
        .send()
        .await
        .expect("request failed");

    let status = resp.status();
    let body = resp.text().await.expect("read body");
    assert_eq!(status, 200, "body: {body}");

    let parsed: serde_json::Value = serde_json::from_str(&body)
        .unwrap_or_else(|e| panic!("embeddings response was not valid JSON ({e}): {body}"));
    let embedding = parsed
        .pointer("/data/0/embedding")
        .and_then(serde_json::Value::as_array)
        .unwrap_or_else(|| panic!("expected `data[0].embedding` array in response: {body}"));
    assert!(
        !embedding.is_empty(),
        "expected a non-empty embedding vector, got: {body}"
    );
}

#[tokio::test]
async fn test_openai_responses_returns_tokyo() {
    let gw = start_openai_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/proxy/openai/v1/responses"))
        .json(&serde_json::json!({
            "model": CHAT_MODEL,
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
