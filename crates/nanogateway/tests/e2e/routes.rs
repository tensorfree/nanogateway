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
        .get(gw.url("/mock/health"))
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
        .get(gw.url("/mock/echo"))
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
        .get(gw.url("/mock/echo"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 403);

    // Not denied — allowed
    let resp = crate::helpers::http_client()
        .get(gw.url("/mock/health"))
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
        .get(gw.url("/mock/health"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 403);

    // Matches `/v1/.*`
    let resp = crate::helpers::http_client()
        .get(gw.url("/mock/v1/anything"))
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
        .get(gw.url("/mock/echo?foo=bar"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(body["args"]["foo"], "bar");

    // `/health` is not in the allowlist — blocked even without query string.
    let resp = crate::helpers::http_client()
        .get(gw.url("/mock/health?foo=bar"))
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
        .get(gw.url("/mock/echo"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 403);

    // `/health` is only in allowlist — allowed.
    let resp = crate::helpers::http_client()
        .get(gw.url("/mock/health"))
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
        .get(gw.url("/mock/v1/admin/users"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 403);

    // Doesn't match
    let resp = crate::helpers::http_client()
        .get(gw.url("/mock/health"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
}

#[tokio::test]
async fn test_workspace_denylist_ignored_when_auth_off() {
    // The provider declares a `workspace_denylist`, but with `[auth]` off
    // there's no authenticated workspace to check against, so the list is
    // a no-op. Without enforcement skipping, the proxy would have no key
    // to look up and would 401 instead.
    let mock_port = start_mock_upstream();
    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            workspace_denylist = ["any-workspace"]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .get(gw.url("/mock/health"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
}

#[tokio::test]
async fn test_workspace_allowlist_ignored_when_auth_off() {
    // Same shape, but for the allowlist: with auth off, anonymous requests
    // shouldn't be filtered by a list that names workspaces nobody can
    // claim.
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
        .get(gw.url("/mock/health"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
}
