#![expect(
    clippy::disallowed_methods,
    reason = "e2e test reads `SGLANG_API_KEY` / `MODAL_KEY` / `MODAL_SECRET` to drive the real SGLang Modal deployment"
)]

use std::path::{Path, PathBuf};

use super::assertions::{assert_openai_sse_stream, extract_openai_sse_content};
use crate::helpers::{GatewayProcess, start_gateway};

/// Qwen3-1.7B is what the upstream tensorzero OSS gateway provisions on
/// its SGLang Modal deployment (matches the `sglang` provider entries
/// in `tensorzero-core/tests/e2e/config/tensorzero.models.toml`).
const SGLANG_MODEL: &str = "Qwen/Qwen3-1.7B";
const CHAT_COMPLETIONS_PATH: &str = "/v1/proxy/sglang/v1/chat/completions";

/// `[providers.sglang]` is intentionally NOT a builtin — `defaults.toml`
/// would deep-merge into any self-hosted user `[providers.sglang]`,
/// inheriting our Modal-specific credentials. Layer it from this
/// test-only config instead, so the Modal-targeted provider exists
/// only for the duration of the test gateway.
fn sglang_config_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("e2e")
        .join("configs")
        .join("proxy-sglang.toml")
}

fn start_sglang_gateway() -> GatewayProcess {
    // The SGLang endpoint is fronted by Modal's proxy auth, so the
    // gateway needs the workspace Modal-Key/Modal-Secret pair on top of
    // the app's own bearer.
    let api_key = std::env::var("SGLANG_API_KEY").expect("`SGLANG_API_KEY` must be set");
    let modal_key = std::env::var("MODAL_KEY").expect("`MODAL_KEY` must be set");
    let modal_secret = std::env::var("MODAL_SECRET").expect("`MODAL_SECRET` must be set");
    let config = sglang_config_path();
    start_gateway(
        Some(&config),
        vec![
            ("SGLANG_API_KEY", api_key.as_str()),
            ("MODAL_KEY", modal_key.as_str()),
            ("MODAL_SECRET", modal_secret.as_str()),
        ],
    )
}

#[tokio::test]
async fn test_sglang_chat_completions_returns_tokyo() {
    let gw = start_sglang_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url(CHAT_COMPLETIONS_PATH))
        .json(&serde_json::json!({
            "model": SGLANG_MODEL,
            "messages": [
                {
                    "role": "user",
                    "content": "What is the capital of Japan?"
                }
            ],
            // Qwen3 ships a hybrid reasoning mode; disable it via the
            // `enable_thinking` chat_template kwarg so the model emits a
            // visible answer instead of spending the budget on hidden
            // reasoning. Mirrors the OSS gateway's SGLang variants.
            "chat_template_kwargs": {"enable_thinking": false},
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
async fn test_sglang_stream_chat_completions_returns_tokyo() {
    let gw = start_sglang_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url(CHAT_COMPLETIONS_PATH))
        .header("Accept", "text/event-stream")
        .json(&serde_json::json!({
            "model": SGLANG_MODEL,
            "stream": true,
            "messages": [
                {
                    "role": "user",
                    "content": "What is the capital of Japan?"
                }
            ],
            "chat_template_kwargs": {"enable_thinking": false},
        }))
        .send()
        .await
        .expect("request failed");

    let status = resp.status();
    let body = resp.text().await.expect("read body");
    assert_eq!(status, 200, "body: {body}");
    assert_openai_sse_stream(&body);
    let content = extract_openai_sse_content(&body);
    assert!(
        content.to_ascii_lowercase().contains("tokyo"),
        "streamed content did not mention Tokyo: {content}"
    );
}

// No `rejects_unknown_model` test: SGLang's single-model deployment
// ignores the request body's `model` field entirely (CI confirmed it
// returns 200 with the deployed Qwen3 response when sent a garbage
// model id), so the assertion shape used for OpenAI / Anthropic /
// Azure doesn't apply here.
