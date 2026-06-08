#![expect(
    clippy::disallowed_methods,
    reason = "e2e test reads `TOGETHER_API_KEY` to drive the real Together API"
)]

use super::assertions::{
    assert_openai_error_envelope, assert_openai_sse_stream, extract_openai_sse_content,
};
use crate::helpers::{GatewayProcess, start_gateway};

// Mirrors the model id pinned in `together_chat_simple.py` — Qwen3
// Instruct (non-reasoning), chosen because its output is deterministic
// for greedy decoding (`temperature=0`).
const TOGETHER_MODEL: &str = "Qwen/Qwen3-235B-A22B-Instruct-2507-tput";
// Serverless embeddings model from `together_embeddings_simple.py` —
// `BAAI/bge-*` and m2-bert variants on Together require dedicated
// endpoints and return `model_not_available` against the serverless
// API, so this one is the safe default.
const TOGETHER_EMBEDDINGS_MODEL: &str = "intfloat/multilingual-e5-large-instruct";
// Together's Chat Completions / Embeddings APIs are OpenAI-compatible
// and rooted at `/v1/chat/completions` / `/v1/embeddings` on
// `api.together.xyz`. The builtin `together` provider in `defaults.toml`
// routes the corresponding `/v1/proxy/together/...` paths accordingly.
const CHAT_COMPLETIONS_PATH: &str = "/v1/proxy/together/v1/chat/completions";
const EMBEDDINGS_PATH: &str = "/v1/proxy/together/v1/embeddings";

fn start_together_gateway() -> GatewayProcess {
    let api_key = std::env::var("TOGETHER_API_KEY").expect("`TOGETHER_API_KEY` must be set");
    start_gateway(None, vec![("TOGETHER_API_KEY", api_key.as_str())])
}

#[tokio::test]
async fn test_together_chat_completions_returns_tokyo() {
    let gw = start_together_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url(CHAT_COMPLETIONS_PATH))
        .json(&serde_json::json!({
            "model": TOGETHER_MODEL,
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
async fn test_together_stream_chat_completions_returns_tokyo() {
    let gw = start_together_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url(CHAT_COMPLETIONS_PATH))
        .header("Accept", "text/event-stream")
        .json(&serde_json::json!({
            "model": TOGETHER_MODEL,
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
    // Reassemble `delta.content` across frames rather than substring-
    // searching the raw body — token-boundary placement is up to the
    // upstream tokenizer and can split a target word across frames (cf.
    // Kimi-K2.6 splitting `**Tokyo**` on Baseten). Qwen3-Instruct happens
    // not to split today, but using the helper makes this resilient if
    // the model or tokenizer changes.
    let content = extract_openai_sse_content(&body);
    assert!(
        content.to_ascii_lowercase().contains("tokyo"),
        "streamed content did not mention Tokyo (content: {content:?}, full body: {body})"
    );
}

#[tokio::test]
async fn test_together_chat_completions_rejects_unknown_model() {
    let gw = start_together_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url(CHAT_COMPLETIONS_PATH))
        .json(&serde_json::json!({
            "model": "definitely/not-a-real-together-model",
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
        "expected a 4xx from Together for an unknown model id, got {status}: {body}"
    );
    assert_openai_error_envelope(&body);
}

#[tokio::test]
async fn test_together_embeddings_returns_vector() {
    let gw = start_together_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url(EMBEDDINGS_PATH))
        .json(&serde_json::json!({
            "model": TOGETHER_EMBEDDINGS_MODEL,
            "input": "Hello from the embeddings e2e test.",
        }))
        .send()
        .await
        .expect("request failed");

    let status = resp.status();
    let body = resp.text().await.expect("read body");
    assert_eq!(status, 200, "body: {body}");
    let parsed: serde_json::Value = serde_json::from_str(&body)
        .unwrap_or_else(|e| panic!("embeddings response was not valid JSON ({e}): {body}"));
    // OpenAI-compat envelope: `data[0].embedding` is a non-empty array
    // of numbers. A buffered passthrough that swallowed the response
    // body would otherwise satisfy a status-only check. `serde_json`
    // indexing returns `Null` for missing keys / out-of-bounds, so the
    // single `is_some_and` collapses "shape wrong" and "value bad" into
    // one assertion with the full body for diagnosis.
    let embedding = parsed["data"][0]["embedding"].as_array();
    assert!(
        embedding.is_some_and(|v| !v.is_empty() && v.iter().all(serde_json::Value::is_number)),
        "expected `data[0].embedding` to be a non-empty array of numbers, got: {body}",
    );
}
