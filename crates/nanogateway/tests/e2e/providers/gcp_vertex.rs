#![expect(
    clippy::disallowed_methods,
    reason = "e2e test reads GCP env (`GOOGLE_APPLICATION_CREDENTIALS`, `GOOGLE_CLOUD_PROJECT`, etc.) to forward to the gateway subprocess"
)]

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
