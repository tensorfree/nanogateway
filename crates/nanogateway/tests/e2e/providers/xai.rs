#![expect(
    clippy::disallowed_methods,
    reason = "e2e test reads `XAI_API_KEY` to drive the real xAI API"
)]

use crate::helpers::{GatewayProcess, start_gateway};

// `grok-4.20-0309-non-reasoning` is xAI's current non-reasoning production
// model — same id pinned by `tests/e2e/python/xai_chat_simple.py`. Its
// reasoning sibling threads requests through an internal CoT step whose
// token counts swing between runs even at T=0, which is fatal for any
// kind of exact-match assertion further down the road.
const XAI_MODEL: &str = "grok-4.20-0309-non-reasoning";
// xAI exposes an OpenAI-compatible API at `/v1/...`. The builtin `xai`
// provider in `defaults.toml` maps that to the gateway proxy surface, so
// the full path is `/v1/proxy/xai/v1/chat/completions`.
const CHAT_COMPLETIONS_PATH: &str = "/v1/proxy/xai/v1/chat/completions";

fn start_xai_gateway() -> GatewayProcess {
    let api_key = std::env::var("XAI_API_KEY").expect("`XAI_API_KEY` must be set");
    start_gateway(None, vec![("XAI_API_KEY", api_key.as_str())])
}

#[tokio::test]
async fn test_xai_chat_completions_returns_tokyo() {
    let gw = start_xai_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url(CHAT_COMPLETIONS_PATH))
        .json(&serde_json::json!({
            "model": XAI_MODEL,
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
async fn test_xai_stream_chat_completions_returns_tokyo() {
    let gw = start_xai_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url(CHAT_COMPLETIONS_PATH))
        .header("Accept", "text/event-stream")
        .json(&serde_json::json!({
            "model": XAI_MODEL,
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
    // "this came over the wire as SSE frames"; xAI consistently emits
    // one frame per token-delta plus a terminal `[DONE]` event.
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
async fn test_xai_chat_completions_rejects_unknown_model() {
    // xAI responds with 4xx + a JSON `{"error": ...}` envelope when the
    // model id doesn't match a known model. Asserting the gateway
    // surfaces both the upstream status and the body shape verifies the
    // OpenAI-compatible error pass-through works end-to-end for this
    // provider, not just the happy path.
    let gw = start_xai_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url(CHAT_COMPLETIONS_PATH))
        .json(&serde_json::json!({
            "model": "definitely-not-a-real-xai-model",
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
        "expected a 4xx from xAI for an unknown model id, got {status}: {body}"
    );
    // Parse the body as JSON and assert the OpenAI-style envelope
    // (top-level `error` field) rather than substring-matching the word
    // "error" — a body like `"errored: ..."` or `"error_code": ...` at
    // the wrong nesting would falsely pass the substring check.
    let parsed: serde_json::Value = serde_json::from_str(&body)
        .unwrap_or_else(|e| panic!("error response was not valid JSON ({e}): {body}"));
    assert!(
        parsed.get("error").is_some(),
        "expected an `error` field in the JSON envelope, got: {body}"
    );
}
