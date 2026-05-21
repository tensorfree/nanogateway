#![expect(
    clippy::disallowed_methods,
    reason = "e2e test reads GCP env (`GOOGLE_APPLICATION_CREDENTIALS`, `GOOGLE_CLOUD_PROJECT`, etc.) to forward to the gateway subprocess"
)]

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::helpers::{GatewayProcess, start_gateway};

// Global endpoint model that accepts `locations/global` for generateContent.
const VERTEX_MODEL: &str = "gemini-3-flash-preview";

const GCP_ENV_VARS: &[&str] = &[
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_QUOTA_PROJECT",
    // HOME is needed so the SDK can find the well-known ADC file
    // ($HOME/.config/gcloud/application_default_credentials.json) when
    // GOOGLE_APPLICATION_CREDENTIALS is unset.
    "HOME",
];

fn start_vertex_gateway() -> GatewayProcess {
    let env_vars: Vec<(String, String)> = GCP_ENV_VARS
        .iter()
        .filter_map(|key| std::env::var(key).ok().map(|val| (key.to_string(), val)))
        .collect();
    let env_refs: Vec<(&str, &str)> = env_vars
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    start_gateway(None, env_refs)
}

#[tokio::test]
async fn test_gcp_vertex_generate_content_returns_tokyo() {
    let gw = start_vertex_gateway();
    let project =
        std::env::var("GOOGLE_CLOUD_PROJECT").expect("GOOGLE_CLOUD_PROJECT must be set for e2e");

    let path = format!(
        "/v1/proxy/gcp_vertex/v1/projects/{project}/locations/global/publishers/google/models/{VERTEX_MODEL}:generateContent"
    );
    let resp = crate::helpers::http_client()
        .post(gw.url(&path))
        .header("Content-Type", "application/json")
        .json(&serde_json::json!({
            "contents": [
                {
                    "role": "user",
                    "parts": [{"text": "What is the capital of Japan? Reply in one word."}]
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

/// Issues a Vertex request against a real regional location through the
/// `/v1/gateway/` surface (gateway-direct dispatch with the model
/// token in the URL path). Pins the regression #330 closed: previously,
/// the gateway path fell back to the bare `aiplatform.googleapis.com`
/// hostname for non-AWS credentials and 404'd regional resources.
/// Mirrors `test_gcp_vertex_regional_endpoint_returns_tokyo` below but
/// on the `/v1/gateway/` surface instead of `/v1/proxy/`.
#[tokio::test]
async fn test_gcp_vertex_gateway_regional_endpoint_returns_tokyo() {
    let gw = start_vertex_gateway();
    let project =
        std::env::var("GOOGLE_CLOUD_PROJECT").expect("GOOGLE_CLOUD_PROJECT must be set for e2e");

    // `/v1/gateway/` URL-based dispatch carries the model token *in the
    // URL* with the `<provider>::<model>` direct-dispatch prefix —
    // body-based routing would use the body's `model` field, but the
    // GCP Vertex `:generateContent` route is URL-based (matched against
    // `SpecialRouteKind::GcpVertexV1ModelsGenerateContent`). The gateway
    // rewrites the URL slice to the resolved model before forwarding.
    // The matched route's `region_capture_group` extracts `us-central1`
    // from the path so the hostname rewrite kicks in.
    let path = format!(
        "/v1/gateway/gcp_vertex/v1/projects/{project}/locations/us-central1/publishers/google/models/gcp_vertex::gemini-2.5-flash:generateContent"
    );
    let resp = crate::helpers::http_client()
        .post(gw.url(&path))
        .header("Content-Type", "application/json")
        .json(&serde_json::json!({
            "contents": [
                {
                    "role": "user",
                    "parts": [{"text": "What is the capital of Japan? Reply in one word."}]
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

/// Issues a Vertex request against a real regional location to verify the
/// gateway rewrites the upstream hostname to `{region}-aiplatform.googleapis.com`
/// based on the `region_capture_group` extracted from the URL.
#[tokio::test]
async fn test_gcp_vertex_regional_endpoint_returns_tokyo() {
    let gw = start_vertex_gateway();
    let project =
        std::env::var("GOOGLE_CLOUD_PROJECT").expect("GOOGLE_CLOUD_PROJECT must be set for e2e");

    // `gemini-2.5-flash` is broadly available across regional endpoints (the
    // `gemini-3-*-preview` family the other tests use is currently only served
    // from the `global` location).
    let path = format!(
        "/v1/proxy/gcp_vertex/v1/projects/{project}/locations/us-central1/publishers/google/models/gemini-2.5-flash:generateContent"
    );
    let resp = crate::helpers::http_client()
        .post(gw.url(&path))
        .header("Content-Type", "application/json")
        .json(&serde_json::json!({
            "contents": [
                {
                    "role": "user",
                    "parts": [{"text": "What is the capital of Japan? Reply in one word."}]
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

/// Drive the `clients.gcp_vertex` Python SDK smoke through the F1
/// harness (`python -m _harness.runner`) against `/v1/proxy/gcp_vertex`
/// in builtin-credential mode. Confirms the `google-genai` Vertex SDK
/// can complete a `generateContent` round-trip end-to-end through the
/// gateway and surface the model's response text.
///
/// This is the first of the four cells called for in #272 (P7); the
/// other three — builtin+stream, dynamic, gateway-auth — block on the
/// remaining F1 work (`send_streaming`, `auth_mode`, proxy config TOMLs)
/// in #248 and will be added once that lands.
#[tokio::test]
async fn test_gcp_vertex_python_sdk_smoke_builtin() {
    let gw = start_vertex_gateway();
    let base_url = gw.url("/v1/proxy/gcp_vertex");

    // Forward whatever ADC env the gateway is already using to the
    // Python child too — `google-genai` resolves its own client-side
    // bearer token from the same ADC chain (the gateway then strips
    // that and re-signs with its own ADC token).
    let mut cmd = Command::new("python3");
    cmd.arg("-m")
        .arg("_harness.runner")
        .arg("clients.gcp_vertex")
        .current_dir(python_dir())
        .env("NANOGATEWAY_BASE_URL", &base_url);
    for key in GCP_ENV_VARS {
        if let Ok(val) = std::env::var(key) {
            cmd.env(key, val);
        }
    }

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
async fn test_gcp_vertex_stream_generate_content_returns_tokyo() {
    let gw = start_vertex_gateway();
    let project =
        std::env::var("GOOGLE_CLOUD_PROJECT").expect("GOOGLE_CLOUD_PROJECT must be set for e2e");

    let path = format!(
        "/v1/proxy/gcp_vertex/v1/projects/{project}/locations/global/publishers/google/models/{VERTEX_MODEL}:streamGenerateContent"
    );
    let resp = crate::helpers::http_client()
        .post(gw.url(&path))
        .header("Content-Type", "application/json")
        .json(&serde_json::json!({
            "contents": [
                {
                    "role": "user",
                    "parts": [{"text": "What is the capital of Japan? Reply in one word."}]
                }
            ]
        }))
        .send()
        .await
        .expect("request failed");

    let status = resp.status();
    let body = resp.bytes().await.expect("read body");
    assert_eq!(status, 200, "body: {body:?}");
    // Streamed response is a JSON array of chunks; verify it's non-empty.
    assert!(!body.is_empty(), "expected non-empty streaming response");
}
