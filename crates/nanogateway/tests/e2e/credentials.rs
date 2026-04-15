use std::io::Write;

use super::helpers::{
    nanogateway_bin, start_gateway, start_mock_upstream, write_mock_provider_config,
};

#[tokio::test]
async fn test_credential_bearer_injected() {
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            credential = {{ type = "bearer", source = "env::NANOGATEWAY_TEST_SECRET" }}
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(
        Some(tmp.path()),
        vec![("NANOGATEWAY_TEST_SECRET", "test-token-12345")],
    );

    let resp = reqwest::Client::new()
        .get(gw.url("/mock/headers"))
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(body["authorization"], "Bearer test-token-12345");
}

#[tokio::test]
async fn test_credential_header_injected() {
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            credential = {{ type = "header", source = "env::NANOGATEWAY_TEST_SECRET", header = "X-API-Key" }}
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(
        Some(tmp.path()),
        vec![("NANOGATEWAY_TEST_SECRET", "test-header-token-99")],
    );

    let resp = reqwest::Client::new()
        .get(gw.url("/mock/headers"))
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(body["x-api-key"], "test-header-token-99");
}

#[tokio::test]
async fn test_credential_none_no_auth_header() {
    let mock_port = start_mock_upstream();
    let tmp = write_mock_provider_config(mock_port);

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = reqwest::Client::new()
        .get(gw.url("/mock/headers"))
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(body["authorization"], "");
}

#[tokio::test]
async fn test_special_route_credential_overrides_top_level() {
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            credential = {{ type = "header", source = "env::NANOGATEWAY_TOP_LEVEL_SECRET", header = "X-API-Key" }}
            special_routes = [
                {{ type = "openai_v1_chat_completions", route = "/headers", credential = {{ type = "bearer", source = "env::NANOGATEWAY_ROUTE_SECRET" }} }}
            ]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(
        Some(tmp.path()),
        vec![
            ("NANOGATEWAY_TOP_LEVEL_SECRET", "top-level-token"),
            ("NANOGATEWAY_ROUTE_SECRET", "route-token"),
        ],
    );

    let resp = reqwest::Client::new()
        .post(gw.url("/mock/headers"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "gpt-4o"}"#)
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(body["authorization"], "Bearer route-token");
    assert_eq!(body["x-api-key"], "");
}

#[tokio::test]
async fn test_special_route_without_credential_uses_top_level() {
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            credential = {{ type = "header", source = "env::NANOGATEWAY_TOP_LEVEL_SECRET", header = "X-API-Key" }}
            special_routes = [
                {{ type = "openai_v1_chat_completions", route = "/headers" }}
            ]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(
        Some(tmp.path()),
        vec![("NANOGATEWAY_TOP_LEVEL_SECRET", "top-level-token")],
    );

    let resp = reqwest::Client::new()
        .post(gw.url("/mock/headers"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "gpt-4o"}"#)
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(body["authorization"], "");
    assert_eq!(body["x-api-key"], "top-level-token");
}

/// Builtin provider with missing credential env var is silently removed.
#[tokio::test]
async fn test_builtin_provider_skipped_when_credential_missing() {
    let mock_port = start_mock_upstream();
    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    // Env is clean by default (`OPENAI_API_KEY` is not set), so builtin `openai` is skipped.
    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = reqwest::Client::new()
        .get(gw.url("/mock/health"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);

    // `openai` should be gone — returns 404
    let resp = reqwest::Client::new()
        .get(gw.url("/openai/v1/models"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 404);
}

/// User-specified provider with missing credential env var is a hard error.
#[tokio::test]
async fn test_user_provider_fails_when_credential_missing() {
    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        br#"
        [providers.my_provider]
        hostname = "api.example.com"
        credential = { type = "bearer", source = "env::NONEXISTENT_SECRET_12345" }
        "#,
    )
    .expect("write temp file");

    let output = nanogateway_bin()
        .args([
            "--config",
            tmp.path().to_str().expect("valid path"),
            "--bind-address",
            "127.0.0.1:0",
        ])
        .output()
        .expect("failed to run binary");
    assert!(
        !output.status.success(),
        "expected gateway to fail with missing credential, but it succeeded"
    );
}

/// Invalid header name in credential config is a hard error at startup.
#[tokio::test]
async fn test_invalid_credential_header_name_fails_startup() {
    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        br#"
        [providers.my_provider]
        hostname = "api.example.com"
        credential = { type = "header", source = "env::NANOGATEWAY_TEST_SECRET", header = "X API Key" }
        "#,
    )
    .expect("write temp file");

    let mut cmd = nanogateway_bin();
    cmd.env("NANOGATEWAY_TEST_SECRET", "some-secret");
    let output = cmd
        .args([
            "--config",
            tmp.path().to_str().expect("valid path"),
            "--bind-address",
            "127.0.0.1:0",
        ])
        .output()
        .expect("failed to run binary");
    assert!(
        !output.status.success(),
        "expected gateway to fail with invalid header name, but it succeeded"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("invalid HTTP header name"),
        "expected error about invalid header name, got: {stdout}"
    );
}

/// User overrides a builtin provider — missing credential becomes a hard error.
#[tokio::test]
async fn test_user_override_of_builtin_fails_when_credential_missing() {
    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        br#"
        [providers.openai]
        model_denylist = ["gpt-6"]
        "#,
    )
    .expect("write temp file");

    let output = nanogateway_bin()
        .args([
            "--config",
            tmp.path().to_str().expect("valid path"),
            "--bind-address",
            "127.0.0.1:0",
        ])
        .output()
        .expect("failed to run binary");
    assert!(
        !output.status.success(),
        "expected gateway to fail when user overrides builtin with missing credential"
    );
}
