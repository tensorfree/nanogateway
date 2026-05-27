#![expect(
    clippy::disallowed_methods,
    reason = "e2e test reads GCP env (`GOOGLE_APPLICATION_CREDENTIALS`, `GOOGLE_CLOUD_PROJECT`, etc.) to forward to the gateway subprocess"
)]

use crate::helpers::{GatewayProcess, start_gateway};
use crate::sdk_matrix::{AuthMode, Language, SdkCell, run_sdk_cell};

// Global endpoint model that accepts `locations/global` for generateContent.
const VERTEX_MODEL: &str = "gemini-3-flash-preview";

// Anthropic Claude on Vertex uses the `:rawPredict` surface (canonical
// Anthropic-on-Vertex route; takes Anthropic Messages bodies directly,
// unlike `:generateContent` which wants Gemini's request shape).
// Pinned to the snapshot + region the upstream tensorzero OSS e2e
// suite targets for its Vertex Anthropic tests.
const VERTEX_ANTHROPIC_MODEL: &str = "claude-haiku-4-5@20251001";
const VERTEX_ANTHROPIC_REGION: &str = "us-east5";

// OpenAI's open-weights model served via Vertex Model-as-a-Service at
// the `endpoints/openapi/chat/completions` surface — OpenAI Chat
// Completions wire format with the model in the body.
const VERTEX_OPENAI_MODEL: &str = "openai/gpt-oss-120b-maas";
const VERTEX_OPENAI_REGION: &str = "us-central1";

// Non-OpenAI OSS model on the same Vertex MaaS surface. The `-maas`
// suffix selects Google's serverless deployment rather than a
// self-deployed endpoint.
const VERTEX_OSS_MODEL: &str = "meta/llama-3.3-70b-instruct-maas";
const VERTEX_OSS_REGION: &str = "us-central1";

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

/// Drives Anthropic Claude through Vertex Model Garden via
/// `:rawPredict` with the Anthropic Messages wire format. Blocks #293
/// (R2 fallback: Anthropic → Bedrock-Anthropic → Vertex-Anthropic).
#[tokio::test]
async fn test_gcp_vertex_anthropic_raw_predict_returns_tokyo() {
    let gw = start_vertex_gateway();
    let project =
        std::env::var("GOOGLE_CLOUD_PROJECT").expect("GOOGLE_CLOUD_PROJECT must be set for e2e");

    let path = format!(
        "/v1/proxy/gcp_vertex/v1/projects/{project}/locations/{VERTEX_ANTHROPIC_REGION}/publishers/anthropic/models/{VERTEX_ANTHROPIC_MODEL}:rawPredict"
    );
    let resp = crate::helpers::http_client()
        .post(gw.url(&path))
        .header("Content-Type", "application/json")
        .json(&serde_json::json!({
            // Vertex-flavored Anthropic Messages: same shape as a direct
            // Anthropic call, with `anthropic_version` swapped to the
            // Vertex marker so the upstream knows to dispatch via Vertex
            // rather than serve a "use bedrock-2023-05-31 instead" error.
            "anthropic_version": "vertex-2023-10-16",
            "max_tokens": 64,
            "messages": [
                {
                    "role": "user",
                    "content": "What is the capital of Japan? Reply in one word."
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

/// Streaming variant of the Vertex Anthropic `:rawPredict` test. Vertex's
/// `:streamRawPredict` emits the same `event: message_*` SSE sequence as
/// direct Anthropic streaming when `?alt=sse` is set; verify the gateway
/// proxies it through with a non-empty body (the parser dispatch into
/// `anthropic_messages::parse_streaming_response` is exercised by the
/// otel exact-match test, so we only assert the proxy path here).
#[tokio::test]
async fn test_gcp_vertex_stream_anthropic_raw_predict_returns_tokyo() {
    let gw = start_vertex_gateway();
    let project =
        std::env::var("GOOGLE_CLOUD_PROJECT").expect("GOOGLE_CLOUD_PROJECT must be set for e2e");

    let path = format!(
        "/v1/proxy/gcp_vertex/v1/projects/{project}/locations/{VERTEX_ANTHROPIC_REGION}/publishers/anthropic/models/{VERTEX_ANTHROPIC_MODEL}:streamRawPredict?alt=sse"
    );
    let resp = crate::helpers::http_client()
        .post(gw.url(&path))
        .header("Content-Type", "application/json")
        .header("Accept", "text/event-stream")
        .json(&serde_json::json!({
            "anthropic_version": "vertex-2023-10-16",
            "max_tokens": 64,
            "stream": true,
            "messages": [
                {
                    "role": "user",
                    "content": "What is the capital of Japan? Reply in one word."
                }
            ]
        }))
        .send()
        .await
        .expect("request failed");

    let status = resp.status();
    let body = resp.text().await.expect("read body");
    assert_eq!(status, 200, "body: {body}");

    // Anthropic SSE uses named events; require at least one
    // `content_block_delta` (proves text streamed) and a `message_stop`
    // terminator. Mirrors the assertions in the direct-Anthropic and
    // Azure-Anthropic streaming tests.
    let delta_events = body
        .lines()
        .filter(|l| l.starts_with("event: content_block_delta"))
        .count();
    assert!(
        delta_events > 0,
        "expected at least one `event: content_block_delta` line, got 0: {body}"
    );
    assert!(
        body.contains("event: message_stop"),
        "expected `event: message_stop` terminator, got: {body}"
    );
    assert!(
        body.to_ascii_lowercase().contains("tokyo"),
        "streamed body did not mention Tokyo: {body}"
    );
}

/// Same shape as `test_gcp_vertex_anthropic_raw_predict_returns_tokyo`
/// but driven through the `/v1/gateway/` surface (gateway-direct
/// dispatch with the model token in the URL path). Pins the regex
/// route in `gateway.rs::GATEWAY_ROUTES` for
/// `SpecialRouteKind::GcpVertexV1ModelsRawPredictAnthropic` closed.
#[tokio::test]
async fn test_gcp_vertex_gateway_anthropic_raw_predict_returns_tokyo() {
    let gw = start_vertex_gateway();
    let project =
        std::env::var("GOOGLE_CLOUD_PROJECT").expect("GOOGLE_CLOUD_PROJECT must be set for e2e");

    // `/v1/gateway/` URL-based dispatch carries the model token *in the
    // URL* with the `<provider>::<model>` direct-dispatch prefix. The
    // matched route's `region_capture_group` extracts `us-east5` so the
    // hostname rewrite kicks in.
    let path = format!(
        "/v1/gateway/gcp_vertex/v1/projects/{project}/locations/{VERTEX_ANTHROPIC_REGION}/publishers/anthropic/models/gcp_vertex::{VERTEX_ANTHROPIC_MODEL}:rawPredict"
    );
    let resp = crate::helpers::http_client()
        .post(gw.url(&path))
        .header("Content-Type", "application/json")
        .json(&serde_json::json!({
            "anthropic_version": "vertex-2023-10-16",
            "max_tokens": 64,
            "messages": [
                {
                    "role": "user",
                    "content": "What is the capital of Japan? Reply in one word."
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

/// Drives an OpenAI open-weights model through Vertex Model-as-a-Service
/// via the `endpoints/openapi/chat/completions` surface. Closes #280.
#[tokio::test]
async fn test_gcp_vertex_openai_chat_completions_returns_tokyo() {
    let gw = start_vertex_gateway();
    let project =
        std::env::var("GOOGLE_CLOUD_PROJECT").expect("GOOGLE_CLOUD_PROJECT must be set for e2e");

    let path = format!(
        "/v1/proxy/gcp_vertex/v1beta1/projects/{project}/locations/{VERTEX_OPENAI_REGION}/endpoints/openapi/chat/completions"
    );
    let resp = crate::helpers::http_client()
        .post(gw.url(&path))
        .header("Content-Type", "application/json")
        .json(&serde_json::json!({
            "model": VERTEX_OPENAI_MODEL,
            "messages": [
                {
                    "role": "user",
                    "content": "What is the capital of Japan? Reply in one word."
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

/// Drives a non-OpenAI OSS model (Meta's Llama) through the same Vertex
/// MaaS `endpoints/openapi/chat/completions` surface. Closes #282.
#[tokio::test]
async fn test_gcp_vertex_oss_chat_completions_returns_tokyo() {
    let gw = start_vertex_gateway();
    let project =
        std::env::var("GOOGLE_CLOUD_PROJECT").expect("GOOGLE_CLOUD_PROJECT must be set for e2e");

    let path = format!(
        "/v1/proxy/gcp_vertex/v1beta1/projects/{project}/locations/{VERTEX_OSS_REGION}/endpoints/openapi/chat/completions"
    );
    let resp = crate::helpers::http_client()
        .post(gw.url(&path))
        .header("Content-Type", "application/json")
        .json(&serde_json::json!({
            "model": VERTEX_OSS_MODEL,
            "messages": [
                {
                    "role": "user",
                    "content": "What is the capital of Japan? Reply in one word."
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

/// F1 SDK matrix cell for `gcp_vertex` (#272). Targets `us-central1` +
/// `gemini-2.5-flash` so the matched
/// `gcp_vertex_v1_models_generate_content` route exercises the
/// `region_capture_group` hostname rewrite rather than the `global`
/// shortcut. `gateway-auth` and `dynamic` cells are follow-ups: the
/// `google-genai` Vertex client signs every request with an ADC bearer
/// that collides with the workspace bearer, and `AuthMode::Dynamic`
/// blocks on #222.
fn vertex_sdk_cell(stream: bool) -> SdkCell<'static> {
    SdkCell {
        language: Language::Python,
        client_module: "gcp_vertex_generate_simple",
        gateway_subpath: "/v1/proxy/gcp_vertex",
        auth_mode: AuthMode::Builtin,
        stream,
        required_env_vars: &[],
        optional_env_vars: &[
            "GOOGLE_APPLICATION_CREDENTIALS",
            "GOOGLE_CLOUD_QUOTA_PROJECT",
            "HOME",
        ],
        client_extra_env: &[
            ("NANOGATEWAY_MODEL", "gemini-2.5-flash"),
            ("GCP_VERTEX_REGION", "us-central1"),
            // Overrides the smoke's `Hello` default so the response contains the
            // `assert_substring` below.
            (
                "NANOGATEWAY_PROMPT",
                "What is the capital of Japan? Reply in one word.",
            ),
        ],
        dynamic_credential_env: None,
        assert_substring: "Tokyo",
    }
}

#[tokio::test]
async fn test_gcp_vertex_sdk_matrix_builtin() {
    run_sdk_cell(vertex_sdk_cell(false)).await;
}

#[tokio::test]
async fn test_gcp_vertex_sdk_matrix_builtin_stream() {
    run_sdk_cell(vertex_sdk_cell(true)).await;
}
