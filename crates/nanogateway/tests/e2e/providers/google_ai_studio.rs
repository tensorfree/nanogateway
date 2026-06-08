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

/// F1 SDK matrix cell for `google_ai_studio` (#273). Drives the
/// `google_ai_studio_generate_simple` Python / TypeScript smokes
/// through the matrix helper. All four cells (`builtin`,
/// `builtin+stream`, `gateway-auth`, `dynamic`) are wired in both
/// languages: AI Studio's `header`-kind credential composes cleanly
/// with `dynamic::` so the dynamic cell self-supplies the
/// `x-goog-api-key` via `nanogateway-dynamic-gemini_api_key`.
fn google_ai_studio_sdk_cell(
    language: Language,
    auth_mode: AuthMode,
    stream: bool,
) -> SdkCell<'static> {
    SdkCell {
        language,
        client_module: "google_ai_studio_generate_simple",
        gateway_subpath: "/v1/proxy/google_ai_studio",
        auth_mode,
        stream,
        required_env_vars: &["GEMINI_API_KEY"],
        optional_env_vars: &[],
        client_extra_env: &[
            // Overrides the smoke's `Hello` default so the response contains the
            // `assert_substring` below.
            (
                "NANOGATEWAY_PROMPT",
                "What is the capital of Japan? Reply in one word.",
            ),
        ],
        dynamic_credential_env: Some("GEMINI_API_KEY"),
        dynamic_filter_envs: &[],
        assert_substring: "Tokyo",
    }
}

#[tokio::test]
async fn test_google_ai_studio_sdk_matrix_python_builtin() {
    run_sdk_cell(google_ai_studio_sdk_cell(
        Language::Python,
        AuthMode::Builtin,
        false,
    ))
    .await;
}

#[tokio::test]
async fn test_google_ai_studio_sdk_matrix_python_builtin_stream() {
    run_sdk_cell(google_ai_studio_sdk_cell(
        Language::Python,
        AuthMode::Builtin,
        true,
    ))
    .await;
}

#[tokio::test]
async fn test_google_ai_studio_sdk_matrix_python_gateway_auth() {
    run_sdk_cell(google_ai_studio_sdk_cell(
        Language::Python,
        AuthMode::GatewayAuth,
        false,
    ))
    .await;
}

#[tokio::test]
async fn test_google_ai_studio_sdk_matrix_python_dynamic() {
    run_sdk_cell(google_ai_studio_sdk_cell(
        Language::Python,
        AuthMode::Dynamic,
        false,
    ))
    .await;
}

#[tokio::test]
async fn test_google_ai_studio_sdk_matrix_typescript_builtin() {
    run_sdk_cell(google_ai_studio_sdk_cell(
        Language::TypeScript,
        AuthMode::Builtin,
        false,
    ))
    .await;
}

#[tokio::test]
async fn test_google_ai_studio_sdk_matrix_typescript_builtin_stream() {
    run_sdk_cell(google_ai_studio_sdk_cell(
        Language::TypeScript,
        AuthMode::Builtin,
        true,
    ))
    .await;
}

#[tokio::test]
async fn test_google_ai_studio_sdk_matrix_typescript_gateway_auth() {
    run_sdk_cell(google_ai_studio_sdk_cell(
        Language::TypeScript,
        AuthMode::GatewayAuth,
        false,
    ))
    .await;
}

#[tokio::test]
async fn test_google_ai_studio_sdk_matrix_typescript_dynamic() {
    run_sdk_cell(google_ai_studio_sdk_cell(
        Language::TypeScript,
        AuthMode::Dynamic,
        false,
    ))
    .await;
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
