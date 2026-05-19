use std::io::Write;

use super::helpers::{start_gateway, start_mock_upstream};

#[tokio::test]
async fn test_route_allowlist_permits_matching_route() {
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            route_allowlist = ["/health", "/echo"]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/health"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
}

#[tokio::test]
async fn test_route_allowlist_blocks_non_matching_route() {
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            route_allowlist = ["/health"]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/echo"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 403);
}

#[tokio::test]
async fn test_route_denylist_blocks_matching_route() {
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            route_denylist = ["/echo"]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    // Denied route
    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/echo"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 403);

    // Not denied — allowed
    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/health"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
}

#[tokio::test]
async fn test_route_regex_allowlist() {
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            route_allowlist = ["regex::/v1/.*"]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    // Doesn't match `/v1/.*`
    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/health"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 403);

    // Matches `/v1/.*`
    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/v1/anything"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
}

#[tokio::test]
async fn test_route_allowlist_ignores_query_string() {
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            route_allowlist = ["/echo"]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    // `/echo` is allowed — query string should not affect the route check.
    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/echo?foo=bar"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(body["args"]["foo"], "bar");

    // `/health` is not in the allowlist — blocked even without query string.
    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/health?foo=bar"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 403);
}

#[tokio::test]
async fn test_route_denylist_overrides_allowlist() {
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            route_allowlist = ["/echo", "/health"]
            route_denylist = ["/echo"]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    // `/echo` is in both allowlist and denylist — denylist wins.
    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/echo"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 403);

    // `/health` is only in allowlist — allowed.
    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/health"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
}

#[tokio::test]
async fn test_route_regex_denylist() {
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            route_denylist = ["regex::/v1/admin"]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    // Matches denylist regex
    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/v1/admin/users"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 403);

    // Doesn't match
    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/health"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
}

#[tokio::test]
async fn test_workspace_denylist_blocks_unauthenticated_when_auth_off() {
    // With `[auth]` off, anonymous requests are attributed to
    // "tensorzero::unauthenticated", so a denylist that names that
    // workspace should block them with a 403.
    let mock_port = start_mock_upstream();
    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            workspace_denylist = ["tensorzero::unauthenticated"]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/health"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 403);
}

#[tokio::test]
async fn test_workspace_denylist_allows_unauthenticated_when_auth_off() {
    // Denylist set, but it doesn't name the unauthenticated workspace —
    // the anonymous request should pass.
    let mock_port = start_mock_upstream();
    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            workspace_denylist = ["some-other"]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/health"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
}

#[tokio::test]
async fn test_workspace_allowlist_rejects_unauthenticated_when_auth_off() {
    // Allowlist names something other than "tensorzero::unauthenticated"
    // — anonymous requests should be rejected with 403.
    let mock_port = start_mock_upstream();
    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            workspace_allowlist = ["never-matched"]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/health"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 403);
}

#[tokio::test]
async fn test_workspace_allowlist_permits_unauthenticated_when_auth_off() {
    // Allowlist names "tensorzero::unauthenticated", which matches the
    // anonymous-request fallback workspace, so the request passes.
    let mock_port = start_mock_upstream();
    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            workspace_allowlist = ["tensorzero::unauthenticated"]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .get(gw.url("/v1/proxy/mock/health"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
}
