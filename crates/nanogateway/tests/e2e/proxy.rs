#![expect(
    clippy::disallowed_methods,
    reason = "e2e test reads `OPENAI_API_KEY` to forward to the real provider"
)]

use std::io::Write;

use super::helpers::{
    start_gateway, start_mock_upstream, unreachable_port, write_mock_provider_config,
};
use futures_util::StreamExt;

#[tokio::test]
async fn test_unknown_provider_returns_404() {
    let gw = start_gateway(None, vec![]);

    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/unknown_provider/v1/chat/completions"))
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 404);
    let body = resp.text().await.expect("read body");
    assert!(body.contains("unknown provider"), "body: {body}");
}

#[tokio::test]
async fn test_empty_path_returns_400() {
    let gw = start_gateway(None, vec![]);

    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/"))
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 400);
}

#[tokio::test]
async fn test_valid_provider_forwards_request() {
    let api_key = std::env::var("OPENAI_API_KEY").expect("`OPENAI_API_KEY` must be set");
    let gw = start_gateway(None, vec![("OPENAI_API_KEY", &api_key)]);

    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/openai/v1/models"))
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
}

#[tokio::test]
async fn test_custom_provider_from_config() {
    let mock_port = start_mock_upstream();
    let tmp = write_mock_provider_config(mock_port);

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/health"))
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(body["status"], "ok");
}

#[tokio::test]
async fn test_query_string_preserved() {
    let mock_port = start_mock_upstream();
    let tmp = write_mock_provider_config(mock_port);

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/echo?foo=bar&baz=123"))
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(body["args"]["foo"], "bar");
    assert_eq!(body["args"]["baz"], "123");
}

#[tokio::test]
async fn test_query_string_on_bare_provider_path() {
    let mock_port = start_mock_upstream();
    let tmp = write_mock_provider_config(mock_port);

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock?foo=bar"))
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(body["args"]["foo"], "bar");
}

/// Verify the proxy streams responses instead of buffering them.
/// The mock sends 3 chunks with 500ms delays (~1s total).
/// If the proxy buffers, the first chunk arrives after ~1s.
/// If the proxy streams, the first chunk arrives almost immediately.
#[tokio::test]
async fn test_response_is_streamed_not_buffered() {
    let mock_port = start_mock_upstream();
    let tmp = write_mock_provider_config(mock_port);
    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/slow-stream"))
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);

    let start = std::time::Instant::now();
    let mut stream = resp.bytes_stream();
    let first_chunk = stream
        .next()
        .await
        .expect("expected a chunk")
        .expect("chunk error");
    let first_chunk_time = start.elapsed();

    // Drain the rest.
    while let Some(chunk) = stream.next().await {
        let _ = chunk.expect("chunk error");
    }
    let total_time = start.elapsed();

    assert!(!first_chunk.is_empty(), "first chunk should not be empty");
    // If streaming: first chunk arrives in <200ms. If buffered: ~1s.
    assert!(
        first_chunk_time.as_millis() < 500,
        "first chunk took {}ms — proxy may be buffering instead of streaming",
        first_chunk_time.as_millis()
    );
    // Total time should be ~1s (3 chunks * 500ms delay).
    assert!(
        total_time.as_millis() >= 800,
        "total time was {}ms — mock should take ~1s",
        total_time.as_millis()
    );
}

/// Proxy with the upstream pointed at a port that has nothing listening.
/// The proxy uses the same `UpstreamEnvelope` shape as the gateway-surface
/// direct dispatch: 503 + `{error: {message, requests: [{provider,
/// status_code: null, response_headers: [], response_body: <reqwest msg>}]}}`.
/// Upstream HTTP responses (any status) still pass through verbatim; only
/// the no-response case synthesizes the envelope.
#[tokio::test]
async fn test_proxy_network_error_returns_envelope_503() {
    let dead_port = unreachable_port();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{dead_port}"
            use_tls = false
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/v1/health"))
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 503);
    assert_eq!(
        resp.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/json"),
    );
    let body: serde_json::Value = resp.json().await.expect("envelope body must be JSON");
    let message = body["error"]["message"]
        .as_str()
        .expect("error.message string");
    assert!(
        message.contains("mock") && message.contains("request failed"),
        "error.message should call out the provider and failure mode; got `{message}`",
    );
    let requests = body["error"]["requests"]
        .as_array()
        .expect("error.requests array");
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["provider"], "mock");
    assert!(
        requests[0]["status_code"].is_null(),
        "network-error entries must serialize `status_code` as JSON null",
    );
    assert!(
        !requests[0]["response_body"]
            .as_str()
            .unwrap_or_default()
            .is_empty(),
        "response_body must carry the reqwest error message for diagnostics",
    );
}
