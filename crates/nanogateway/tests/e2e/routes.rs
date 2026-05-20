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
async fn test_route_allowlist_method_specific_allows_matching_method_only() {
    // Allowlist entry `{ method = "GET", path = "/echo" }` permits GET /echo
    // but blocks POST /echo. Confirms the new object-form `Route` plumbs the
    // method through to the upstream allowlist gate.
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            route_allowlist = [{{ method = "GET", path = "/echo" }}]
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
    assert_eq!(resp.status(), 200);

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/proxy/mock/echo"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 403);
}

#[tokio::test]
async fn test_route_denylist_method_specific_blocks_matching_method_only() {
    // Denylist entry `{ method = "POST", path = "/echo" }` blocks POST /echo
    // but lets GET /echo through (no allowlist set ⇒ default allow-all).
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            route_denylist = [{{ method = "POST", path = "/echo" }}]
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
    assert_eq!(resp.status(), 200);

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/proxy/mock/echo"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 403);
}

#[tokio::test]
async fn test_route_allowlist_method_case_insensitive() {
    // TOML methods are parsed case-insensitively — `"get"` should match
    // canonical `GET` requests.
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            route_allowlist = [{{ method = "get", path = "/health" }}]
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
async fn test_route_allowlist_object_form_without_method_matches_any_method() {
    // Per design choice: object form with no `method` key behaves identically
    // to a bare string entry — match any HTTP method. `/headers` accepts
    // both GET and POST on the mock upstream, so both should pass through.
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            route_allowlist = [{{ path = "/headers" }}]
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

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/proxy/mock/headers"))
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

/// Regression test for the gateway-surface route-policy bypass: a
/// `route_denylist` entry must apply to the upstream path derived from a
/// `/v1/gateway/...` request, not just to `/v1/proxy/...`. The gateway
/// derives `/v1/responses` from `/v1/gateway/openai/v1/responses`, so the
/// denylist below must block the request with a 403 — same as the proxy
/// surface would.
#[tokio::test]
async fn test_gateway_surface_route_denylist_blocks_derived_path() {
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            route_denylist = ["/v1/responses"]
            special_routes = [
                {{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }},
                {{ type = "openai_v1_responses", route = "/v1/responses" }},
            ]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    // Denied — gateway derives `/v1/responses` from the URL prefix and that
    // path is on the denylist.
    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/gateway/openai/v1/responses"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "mock::gpt-5"}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 403);
    assert!(
        resp.text()
            .await
            .expect("read body")
            .contains("route not allowed"),
        "expected `route not allowed` message in 403 body",
    );

    // Sibling route on the same provider stays reachable.
    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/gateway/openai/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "mock::gpt-4o"}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
}

/// Regression test for `dispatch_direct` deriving the upstream path by
/// stripping `/v1/gateway/<schema>/` instead of using the matched provider
/// `special_route`'s configured `route`. The built-in `google_ai_studio`
/// OpenAI-compatible chat route lives at `/v1beta/openai/chat/completions`
/// (not `/v1/chat/completions`), so a `POST /v1/gateway/openai/v1/chat/completions`
/// with `model = "google_ai_studio::..."` must reach the configured literal
/// route upstream, not the canonical schema path.
///
/// The mock upstream explicitly handles `POST /v1/chat/completions` by echoing
/// the request body verbatim; any unmapped POST falls through to a fallback
/// that returns `{"ok": true}`. Picking these two distinct response shapes
/// lets the test pin down which path the gateway actually dispatched to.
#[tokio::test]
async fn test_gateway_direct_dispatch_uses_matched_route_literal_path() {
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.gemstud]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            special_routes = [
                {{ type = "openai_v1_chat_completions", route = "/v1beta/openai/chat/completions" }},
            ]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/gateway/openai/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "gemstud::gemini-2.0-flash"}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(
        body,
        serde_json::json!({"ok": true}),
        "gateway must dispatch to the matched route's literal `/v1beta/openai/chat/completions`, \
         not the gateway-prefix-stripped `/v1/chat/completions`; hitting the latter echoes the \
         rewritten request body instead of the fallback's `{{\"ok\": true}}`",
    );
}

/// Regression test for `dispatch_direct` selecting a same-kind
/// `special_route` by declaration order. Config validation allows a provider
/// to declare multiple `special_routes` of the same `type` (distinct names,
/// at most one unnamed), but the direct gateway path `/v1/gateway/...`
/// carries no `name` disambiguator — so it must select the unnamed default,
/// not the first sibling by index. Otherwise a named variant placed first
/// silently captures `/v1/gateway/...` traffic and applies its upstream path
/// and credential overrides to requests that didn't ask for them.
///
/// The named sibling is declared first with an upstream `route` that the
/// mock doesn't handle (catch-all fallback returns `{"ok": true}`); the
/// unnamed default points at `/v1/chat/completions`, which the mock echoes
/// back. The echoed body proves the unnamed sibling was selected.
#[tokio::test]
async fn test_gateway_direct_dispatch_prefers_unnamed_default_route() {
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            special_routes = [
                {{ type = "openai_v1_chat_completions", name = "alt", route = "/v1/wrong/chat/completions" }},
                {{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }},
            ]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/gateway/openai/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "mock::gpt-4o"}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(
        body,
        serde_json::json!({"model": "gpt-4o"}),
        "direct dispatch must pick the unnamed default `special_route`, not \
         the first-declared named sibling — the named route would route to \
         `/v1/wrong/chat/completions` (mock fallback returns `{{\"ok\":true}}`), \
         while the unnamed default routes to `/v1/chat/completions` (mock \
         echoes the rewritten body).",
    );
}

/// Companion to the previous test: when a provider declares multiple
/// same-kind `special_routes` but none is the unnamed default, direct
/// gateway dispatch has no way to pick — the URL has no `name`
/// disambiguator. Reject with 400 (`AmbiguousDirectDispatch`) instead of
/// silently picking by index.
#[tokio::test]
async fn test_gateway_direct_dispatch_rejects_ambiguous_named_routes() {
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            special_routes = [
                {{ type = "openai_v1_chat_completions", name = "a", route = "/v1/chat/completions" }},
                {{ type = "openai_v1_chat_completions", name = "b", route = "/v1/chat/completions" }},
            ]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/gateway/openai/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "mock::gpt-4o"}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 400);
    let text = resp.text().await.expect("read body");
    assert!(
        text.contains("none is the unnamed default"),
        "expected ambiguity message, got: {text}",
    );
}

/// `route_allowlist` must also apply on the gateway surface — confirms the
/// shared `send_once` gate handles the positive direction, not just denylist.
#[tokio::test]
async fn test_gateway_surface_route_allowlist_blocks_non_matching_derived_path() {
    let mock_port = start_mock_upstream();

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:{mock_port}"
            use_tls = false
            route_allowlist = ["/v1/chat/completions"]
            special_routes = [
                {{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }},
                {{ type = "openai_v1_responses", route = "/v1/responses" }},
            ]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(Some(tmp.path()), vec![]);

    // Allowed path
    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/gateway/openai/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "mock::gpt-4o"}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);

    // Not in the allowlist
    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/gateway/openai/v1/responses"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "mock::gpt-5"}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 403);
}
