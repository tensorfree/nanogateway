#![expect(
    clippy::disallowed_methods,
    reason = "e2e test reads `GEMINI_API_KEY` to drive the real Google AI Studio API"
)]

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::helpers::{GatewayProcess, start_gateway};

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

/// Drive the `clients.google_ai_studio` Python SDK smoke through the
/// F1 harness (`python -m _harness.runner`) against
/// `/v1/proxy/google_ai_studio` in builtin-credential mode. Confirms
/// the `google-genai` SDK in AI Studio mode can complete a
/// `generateContent` round-trip end-to-end through the gateway and
/// surface the model's response text.
///
/// This is the first of the four cells called for in #273 (P8); the
/// other three — builtin+stream, dynamic, gateway-auth — block on the
/// remaining F1 work (`send_streaming`, `auth_mode`, proxy config
/// TOMLs) in #248 and will be added once that lands.
#[tokio::test]
async fn test_google_ai_studio_python_sdk_smoke_builtin() {
    let api_key = std::env::var("GEMINI_API_KEY").expect("`GEMINI_API_KEY` must be set");
    let gw = start_google_ai_studio_gateway();
    let base_url = gw.url("/v1/proxy/google_ai_studio");

    // `google-genai` reads `GEMINI_API_KEY` from the env to sign its
    // own client-side request; the gateway re-signs from the same
    // env-sourced key on the upstream hop. Forwarding the same value
    // to the Python child keeps the two halves in sync.
    let mut cmd = Command::new("python3");
    cmd.arg("-m")
        .arg("_harness.runner")
        .arg("clients.google_ai_studio")
        .current_dir(python_dir())
        .env("NANOGATEWAY_BASE_URL", &base_url)
        .env("GEMINI_API_KEY", api_key);

    let output = tokio::task::spawn_blocking(move || cmd.output().expect("spawn python3"))
        .await
        .expect("python task panicked");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "python runner failed (status {:?})\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}",
        output.status,
    );
    assert!(
        stdout.to_ascii_lowercase().contains("tokyo"),
        "response did not mention Tokyo: {stdout}",
    );
}

/// Directory holding the bundled Python harness + client modules.
/// Resolved at compile time so the path is independent of cwd.
fn python_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("e2e")
        .join("python")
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
