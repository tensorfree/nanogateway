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
            credentials = [{{ type = "bearer", source = "env::NANOGATEWAY_TEST_SECRET" }}]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(
        Some(tmp.path()),
        vec![("NANOGATEWAY_TEST_SECRET", "test-token-12345")],
    );

    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/headers"))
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
            credentials = [{{ type = "header", source = "env::NANOGATEWAY_TEST_SECRET", header = "X-API-Key" }}]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(
        Some(tmp.path()),
        vec![("NANOGATEWAY_TEST_SECRET", "test-header-token-99")],
    );

    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/headers"))
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(body["x-api-key"], "test-header-token-99");
}

/// Bearer credential whose value is loaded from a file via `file::/path`.
/// Mirrors `test_credential_bearer_injected` but proves the `file::` source
/// reaches the upstream end-to-end. The trailing newline in the secret file
/// must be stripped by the resolver.
#[tokio::test]
async fn test_credential_bearer_from_file() {
    let mock_port = start_mock_upstream();

    let mut secret = tempfile::NamedTempFile::new().expect("create secret file");
    secret
        .write_all(b"file-sourced-token-xyz\n")
        .expect("write secret");
    let secret_path = secret.path().to_str().expect("utf8 secret path");

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            credentials = [{{ type = "bearer", source = "file::{secret_path}" }}]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/headers"))
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(body["authorization"], "Bearer file-sourced-token-xyz");
}

#[tokio::test]
async fn test_credential_none_no_auth_header() {
    let mock_port = start_mock_upstream();
    let tmp = write_mock_provider_config(mock_port);

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/headers"))
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert!(
        body.get("authorization").is_none(),
        "expected no authorization header"
    );
}

/// With auth disabled and no provider credential, the client's auth headers
/// must be forwarded upstream — supports local LLMs and BYO-key setups
/// (e.g. coding agent subscriptions where the client supplies its own token).
#[tokio::test]
async fn test_client_authorization_passes_through_when_auth_disabled() {
    let mock_port = start_mock_upstream();
    let tmp = write_mock_provider_config(mock_port);

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/headers"))
        .header("Authorization", "Bearer client-supplied-token")
        .header("X-API-Key", "client-anthropic-key")
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(
        body["authorization"], "Bearer client-supplied-token",
        "client Authorization should pass through when auth is disabled, got: {body}"
    );
    assert_eq!(
        body["x-api-key"], "client-anthropic-key",
        "client x-api-key should pass through in BYO-key mode, got: {body}"
    );
}

/// Generalizes the `Authorization`-specific override guarantee in
/// [`test_credential_overrides_client_header`] to a non-`Authorization`
/// credential header: when the provider injects `X-API-Key` and the
/// client also sends `X-API-Key`, upstream receives only the gateway's
/// value — never a comma-appended `client, server`.
#[tokio::test]
async fn test_credential_header_overrides_client_supplied_same_header() {
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            credentials = [{{ type = "header", source = "env::NANOGATEWAY_TEST_SECRET", header = "X-API-Key" }}]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(
        Some(tmp.path()),
        vec![("NANOGATEWAY_TEST_SECRET", "server-side-key")],
    );

    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/headers"))
        .header("X-API-Key", "client-supplied-key")
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(
        body["x-api-key"], "server-side-key",
        "expected gateway credential to replace client X-API-Key, got: {body}"
    );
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
            credentials = [{{ type = "header", source = "env::NANOGATEWAY_TOP_LEVEL_SECRET", header = "X-API-Key" }}]
            special_routes = [
                {{ type = "openai_v1_chat_completions", route = "/headers", credentials = [{{ type = "bearer", source = "env::NANOGATEWAY_ROUTE_SECRET" }}] }}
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

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/proxy/mock/headers"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "gpt-4o"}"#)
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(body["authorization"], "Bearer route-token");
    assert!(
        body.get("x-api-key").is_none(),
        "expected no x-api-key header"
    );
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
            credentials = [{{ type = "header", source = "env::NANOGATEWAY_TOP_LEVEL_SECRET", header = "X-API-Key" }}]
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

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/proxy/mock/headers"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "gpt-4o"}"#)
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert!(
        body.get("authorization").is_none(),
        "expected no authorization header"
    );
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

    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/health"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);

    // `openai` should be gone — returns 404
    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/openai/v1/models"))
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
        credentials = [{ type = "bearer", source = "env::NONEXISTENT_SECRET_12345" }]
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
        credentials = [{ type = "header", source = "env::NANOGATEWAY_TEST_SECRET", header = "X API Key" }]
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

/// Gateway credential overrides a matching header sent by the client (#12).
#[tokio::test]
async fn test_credential_overrides_client_header() {
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            credentials = [{{ type = "bearer", source = "env::NANOGATEWAY_TEST_SECRET" }}]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(
        Some(tmp.path()),
        vec![("NANOGATEWAY_TEST_SECRET", "gateway-token")],
    );

    // Client sends its own Authorization header — gateway should override it.
    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/headers"))
        .header("Authorization", "Bearer client-token")
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(
        body["authorization"], "Bearer gateway-token",
        "gateway should override client's Authorization header, got: {body}"
    );
    // Should NOT contain the client's token anywhere (no comma-separated append)
    let auth_value = body["authorization"].as_str().expect("auth is string");
    assert!(
        !auth_value.contains("client-token"),
        "client token should not appear: {auth_value}"
    );
}

/// Sensitive auth headers from inbound must be stripped before forwarding
/// — otherwise a client-supplied `x-api-key` would leak to OpenAI when the
/// gateway is configured with a bearer credential (or a stray `Authorization`
/// would leak to Anthropic). The credential's own header is re-inserted
/// after the strip.
#[tokio::test]
async fn test_sensitive_auth_headers_are_stripped() {
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            credentials = [{{ type = "bearer", source = "env::NANOGATEWAY_TEST_SECRET" }}]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(
        Some(tmp.path()),
        vec![("NANOGATEWAY_TEST_SECRET", "gateway-token")],
    );

    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/headers"))
        .header("X-API-Key", "client-anthropic-secret")
        .header("x-goog-api-key", "client-google-secret")
        .header("api-key", "client-azure-secret")
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    // Bearer credential injects Authorization — that one is intentional.
    assert_eq!(body["authorization"], "Bearer gateway-token");
    // The other sensitive auth headers must NOT have reached upstream.
    assert!(
        body.get("x-api-key").is_none(),
        "x-api-key must not leak upstream, got: {body}"
    );
    assert!(
        body.get("x-goog-api-key").is_none(),
        "x-goog-api-key must not leak upstream, got: {body}"
    );
    assert!(
        body.get("api-key").is_none(),
        "api-key must not leak upstream, got: {body}"
    );
}

/// Mirror of the above for a `header` credential: client-supplied
/// `Authorization` (and other sensitive headers) must not leak upstream when
/// the configured credential is `x-api-key`.
#[tokio::test]
async fn test_authorization_stripped_when_credential_is_header() {
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            credentials = [{{ type = "header", source = "env::NANOGATEWAY_TEST_SECRET", header = "X-API-Key" }}]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(
        Some(tmp.path()),
        vec![("NANOGATEWAY_TEST_SECRET", "anthropic-token")],
    );

    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/headers"))
        .header("Authorization", "Bearer client-token")
        .header("x-goog-api-key", "client-google-secret")
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(body["x-api-key"], "anthropic-token");
    assert!(
        body.get("authorization").is_none(),
        "Authorization must not leak upstream when credential is `header`, got: {body}"
    );
    assert!(
        body.get("x-goog-api-key").is_none(),
        "x-goog-api-key must not leak upstream, got: {body}"
    );
}

/// Fallback credential is used when the primary's env var is unset.
#[tokio::test]
async fn test_credential_fallback_used_when_primary_unset() {
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            credentials = [{{ type = "bearer", source = "env::NANOGATEWAY_FB_PRIMARY_UNSET", fallback = {{ type = "bearer", source = "env::NANOGATEWAY_FB_FALLBACK_SET" }} }}]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    // Only the fallback env var is set — primary is intentionally absent.
    let gw = start_gateway(
        Some(tmp.path()),
        vec![("NANOGATEWAY_FB_FALLBACK_SET", "fallback-token")],
    );

    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/headers"))
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(
        body["authorization"], "Bearer fallback-token",
        "expected fallback credential to be used, got: {body}"
    );
}

/// Primary credential wins when both primary and fallback can resolve.
#[tokio::test]
async fn test_credential_primary_wins_when_both_resolvable() {
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            credentials = [{{ type = "bearer", source = "env::NANOGATEWAY_FB_PRIMARY_OK", fallback = {{ type = "bearer", source = "env::NANOGATEWAY_FB_FALLBACK_OK" }} }}]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(
        Some(tmp.path()),
        vec![
            ("NANOGATEWAY_FB_PRIMARY_OK", "primary-token"),
            ("NANOGATEWAY_FB_FALLBACK_OK", "fallback-token"),
        ],
    );

    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/headers"))
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(body["authorization"], "Bearer primary-token");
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

// =============================================================================
// Dynamic credentials (#31)
// =============================================================================
//
// `source = "dynamic::<name>"` defers credential resolution to request time:
// the client sends `nanogateway-dynamic-<name>: <secret>` and the gateway
// pulls the value off that header before forwarding upstream.
//
// The tests below pin three properties:
//
// 1. Happy path — the bearer / header credential lands on the upstream
//    request with the inbound secret framed correctly.
// 2. Missing inbound header → 401 with the expected header name in the
//    body, so the client can self-correct without reading server logs.
// 3. The `nanogateway-dynamic-*` headers are stripped from the outbound
//    request unconditionally — even when no credential references them,
//    so a misaddressed client can't smuggle secrets to the upstream.

#[tokio::test]
async fn test_dynamic_credential_bearer_uses_inbound_header() {
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            credentials = [{{ type = "bearer", source = "dynamic::api_key" }}]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    // No env vars passed to the gateway — proves the credential never
    // needed to resolve at startup. A purely-dynamic credential is a
    // "configured" credential, not a missing one.
    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/headers"))
        .header("nanogateway-dynamic-api_key", "sk-tenant-abc")
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    // Bearer framing prepended; inbound secret carries through.
    assert_eq!(body["authorization"], "Bearer sk-tenant-abc");
    // Inbound dynamic header must NOT have leaked to upstream — it's
    // for the gateway only.
    assert!(
        body.get("nanogateway-dynamic-api_key").is_none(),
        "nanogateway-dynamic-* must not leak upstream, got: {body}",
    );
}

#[tokio::test]
async fn test_dynamic_credential_header_kind_uses_inbound_header() {
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            credentials = [{{ type = "header", source = "dynamic::tenant_key", header = "X-API-Key" }}]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/headers"))
        .header("nanogateway-dynamic-tenant_key", "raw-tenant-secret")
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    // HeaderCred passes the value verbatim — no "Bearer " framing.
    assert_eq!(body["x-api-key"], "raw-tenant-secret");
    assert!(
        body.get("nanogateway-dynamic-tenant_key").is_none(),
        "nanogateway-dynamic-* must not leak upstream, got: {body}",
    );
}

#[tokio::test]
async fn test_dynamic_credential_missing_inbound_header_returns_401() {
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            credentials = [{{ type = "bearer", source = "dynamic::api_key" }}]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/headers"))
        // No `nanogateway-dynamic-api_key` — gateway has no way to
        // produce the upstream credential.
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 401);
    let body = resp.text().await.expect("body text");
    assert!(
        body.contains("nanogateway-dynamic-api_key"),
        "401 body should name the missing header, got: {body}",
    );
}

#[tokio::test]
async fn test_dynamic_credential_non_ascii_value_returns_400_not_401() {
    // Header *is* sent, but its value contains bytes outside HTTP-visible
    // ASCII. HTTP allows this on the wire (obsolete-text rule), but the
    // gateway can't propagate it to the upstream credential header. Must
    // surface as 400 — *not* 401 "missing" — so the client gets a useful
    // diagnostic.
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            credentials = [{{ type = "bearer", source = "dynamic::api_key" }}]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    // Build a HeaderValue from raw bytes that to_str() will reject.
    // 0x80 is outside visible ASCII.
    let bad_value =
        http::HeaderValue::from_bytes(b"sk-\x80-bad").expect("HeaderValue accepts the byte");
    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/headers"))
        .header("nanogateway-dynamic-api_key", bad_value)
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 400, "non-ASCII value must be 400");
    let body = resp.text().await.expect("body text");
    assert!(
        body.contains("nanogateway-dynamic-api_key"),
        "400 body should name the offending header, got: {body}",
    );
    assert!(
        body.contains("ASCII") || body.contains("visible"),
        "400 body should hint at the ASCII constraint, got: {body}",
    );
}

// ---------- AWS dynamic credentials (#222 follow-up, Gabriel's request) ----------
//
// AWS `type = "aws"` credentials can have per-field `dynamic::<name>` sources
// for `access_key_id` / `secret_access_key` (and optionally `session_token`).
// At request time the gateway reads `nanogateway-dynamic-<name>` headers and
// materializes a `Static` credential for SigV4 signing. The two tests below
// pin the error paths the new materialization step introduces; the
// happy-path (correct signature with the dynamic AK) is unit-tested via
// `materialize_dynamic_with_present_headers_returns_static` in
// `nanogateway-aws` (the mock-upstream pattern doesn't compose with AWS
// hostname construction, which requires `<subdomain>.<region>.<host>`).

#[tokio::test]
async fn test_dynamic_aws_credential_missing_header_returns_401() {
    // Provider has AWS dynamic credential. Client sends a valid SigV4
    // `Authorization` header (so the gateway can extract a region) but
    // *not* the dynamic AK/SK headers. The gateway should reject with
    // 401 — the AK/SK headers ARE the credential, so this is
    // unauthenticated.
    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        r#"
        [providers.aws_bedrock]
        credentials = [{ type = "aws", access_key_id = "dynamic::aws_ak", secret_access_key = "dynamic::aws_sk", service_name = "bedrock", service_subdomain = "bedrock-runtime" }]
        "#
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/proxy/aws_bedrock/model/foo/converse"))
        .header("Content-Type", "application/json")
        .header(
            "Authorization",
            "AWS4-HMAC-SHA256 \
             Credential=AKIAFAKEKEY/20250101/us-east-1/bedrock/aws4_request, \
             SignedHeaders=host, Signature=ignored",
        )
        .body(r#"{"messages":[]}"#)
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 401);
    let body = resp.text().await.expect("body");
    assert!(
        body.contains("nanogateway-dynamic-aws_ak"),
        "401 body should name the missing AWS AK header, got: {body}",
    );
}

#[tokio::test]
async fn test_dynamic_aws_credential_non_ascii_value_returns_400() {
    // Headers present but the AK value contains non-visible-ASCII bytes.
    // The gateway must surface as 400 — *not* 401 "missing" — so the
    // client gets a useful diagnostic.
    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        r#"
        [providers.aws_bedrock]
        credentials = [{ type = "aws", access_key_id = "dynamic::aws_ak", secret_access_key = "dynamic::aws_sk", service_name = "bedrock", service_subdomain = "bedrock-runtime" }]
        "#
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let bad_ak =
        http::HeaderValue::from_bytes(b"AKIA\x80EXAMPLE").expect("HeaderValue accepts the byte");
    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/proxy/aws_bedrock/model/foo/converse"))
        .header("Content-Type", "application/json")
        .header(
            "Authorization",
            "AWS4-HMAC-SHA256 \
             Credential=AKIAFAKEKEY/20250101/us-east-1/bedrock/aws4_request, \
             SignedHeaders=host, Signature=ignored",
        )
        .header("nanogateway-dynamic-aws_ak", bad_ak)
        .header("nanogateway-dynamic-aws_sk", "valid-sk")
        .body(r#"{"messages":[]}"#)
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 400);
    let body = resp.text().await.expect("body");
    assert!(
        body.contains("nanogateway-dynamic-aws_ak"),
        "400 body should name the offending header, got: {body}",
    );
    assert!(
        body.contains("ASCII") || body.contains("visible"),
        "400 body should hint at the ASCII constraint, got: {body}",
    );
}

#[tokio::test]
async fn test_dynamic_header_stripped_even_when_no_credential_references_it() {
    // Provider uses a *static* (env::) credential. Client mistakenly
    // sends a `nanogateway-dynamic-*` header anyway — perhaps the same
    // tenant code targets multiple gateway configs. The header must
    // still be stripped from the outbound request: it carries a secret
    // intended for the gateway's eyes only.
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            credentials = [{{ type = "bearer", source = "env::NANOGATEWAY_TEST_SECRET" }}]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(
        Some(tmp.path()),
        vec![("NANOGATEWAY_TEST_SECRET", "static-secret")],
    );

    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/headers"))
        .header("nanogateway-dynamic-stray", "leaked-secret")
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    // Static credential still in play; no dynamic resolution happened.
    assert_eq!(body["authorization"], "Bearer static-secret");
    // The stray dynamic header must not have reached upstream.
    assert!(
        body.get("nanogateway-dynamic-stray").is_none(),
        "stray nanogateway-dynamic-* header leaked upstream: {body}",
    );
}

// =============================================================================
// Multiple stacked credentials
// =============================================================================

/// A provider may configure several header-injecting credentials in the
/// `credentials` array; every one is applied to the outbound request.
#[tokio::test]
async fn test_multiple_header_credentials_all_applied() {
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            credentials = [
                {{ type = "header", source = "env::NANOGATEWAY_KEY_A", header = "X-Key-A" }},
                {{ type = "header", source = "env::NANOGATEWAY_KEY_B", header = "X-Key-B" }},
                {{ type = "bearer", source = "env::NANOGATEWAY_BEARER" }},
            ]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(
        Some(tmp.path()),
        vec![
            ("NANOGATEWAY_KEY_A", "value-a"),
            ("NANOGATEWAY_KEY_B", "value-b"),
            ("NANOGATEWAY_BEARER", "bearer-token"),
        ],
    );

    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/headers"))
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    // All three credentials reached the upstream.
    assert_eq!(body["x-key-a"], "value-a", "got: {body}");
    assert_eq!(body["x-key-b"], "value-b", "got: {body}");
    assert_eq!(body["authorization"], "Bearer bearer-token", "got: {body}");
}

/// An `aws`/`gcp` ("SDK") credential must be the only entry in `credentials`.
/// A user-specified provider that combines one with a header credential is a
/// hard startup error.
#[tokio::test]
async fn test_sdk_credential_not_exclusive_fails_startup() {
    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        br#"
        [providers.my_provider]
        hostname = "api.example.com"
        credentials = [
            { type = "aws", service_name = "bedrock", service_subdomain = "bedrock-runtime" },
            { type = "header", source = "env::SOME_KEY", header = "X-API-Key" },
        ]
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
        "expected gateway to reject an aws+header credential set, but it succeeded"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("must be the only entry"),
        "expected SDK-exclusivity error, got: {stdout}"
    );
}
