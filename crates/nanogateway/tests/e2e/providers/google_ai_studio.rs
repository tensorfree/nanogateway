#![expect(
    clippy::disallowed_methods,
    reason = "e2e test reads `GEMINI_API_KEY` to drive the real Google AI Studio API"
)]

use crate::helpers::{GatewayProcess, start_gateway};
use crate::sdk_matrix::{AuthMode, Language, SdkCell, run_sdk_cell};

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

// =============================================================================
// F1 SDK matrix cells (#273)
// =============================================================================
//
// Drives the `google_ai_studio_generate_simple` Python smoke through
// the matrix helper in `sdk_matrix.rs`.
//
// The `google-genai` AI Studio client sends its api key via
// `x-goog-api-key`; the gateway strips that header and re-signs with
// its own `GEMINI_API_KEY` on the upstream hop. The smoke also
// injects `Authorization: Bearer <api_key>` so the gateway-auth cell's
// workspace-bearer check passes (the builtin cell sends the same
// header; the gateway ignores it when `auth.required = false`). For
// the `dynamic` cell the smoke additionally injects
// `nanogateway-dynamic-api_key: <api_key>`, which `proxy-dynamic.toml`
// substitutes into the upstream `x-goog-api-key` header.

fn google_ai_studio_sdk_cell(auth_mode: AuthMode, stream: bool) -> SdkCell<'static> {
    SdkCell {
        language: Language::Python,
        client_module: "google_ai_studio_generate_simple",
        gateway_subpath: "/v1/proxy/google_ai_studio",
        auth_mode,
        stream,
        required_env_vars: &["GEMINI_API_KEY"],
        optional_env_vars: &[],
        // Override the smoke's `Hello`-only default prompt so the model
        // emits a response that contains the `Tokyo` substring this cell
        // asserts on. Without this the runner uses `DEFAULT_PROMPT` and
        // the model dutifully replies `Hello`, failing the assert.
        client_extra_env: &[(
            "NANOGATEWAY_PROMPT",
            "What is the capital of Japan? Reply in one word.",
        )],
        assert_substring: "Tokyo",
    }
}

#[tokio::test]
async fn test_google_ai_studio_sdk_matrix_builtin() {
    run_sdk_cell(google_ai_studio_sdk_cell(AuthMode::Builtin, false)).await;
}

#[tokio::test]
async fn test_google_ai_studio_sdk_matrix_builtin_stream() {
    run_sdk_cell(google_ai_studio_sdk_cell(AuthMode::Builtin, true)).await;
}

#[tokio::test]
async fn test_google_ai_studio_sdk_matrix_gateway_auth() {
    run_sdk_cell(google_ai_studio_sdk_cell(AuthMode::GatewayAuth, false)).await;
}

#[tokio::test]
async fn test_google_ai_studio_sdk_matrix_dynamic() {
    run_sdk_cell(google_ai_studio_sdk_cell(AuthMode::Dynamic, false)).await;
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
