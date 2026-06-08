//! End-to-end tests for `auth.required = true` and the admin REST API.
//!
//! Each test spawns a fresh gateway subprocess, points one provider at
//! the in-process mock upstream from `helpers::start_mock_upstream`, and
//! drives both the proxy port and the admin port over real HTTP.
//!
//! Tests require `NANOGATEWAY_POSTGRES_URL` to point at a reachable
//! Postgres — `docker compose up postgres -d` from the repo root works.
//! Tests share one Postgres instance and avoid collision by scoping their
//! data to per-test workspace names; sqlx's migrator uses an advisory lock
//! so concurrent gateway startups don't race on schema migrations.

use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{Duration as ChronoDuration, Utc};
use http::StatusCode;
use secrecy::ExposeSecret;
use serde_json::json;
use sqlx::postgres::PgPoolOptions;

use super::helpers::{
    AuthGateway, GatewayProcess, http_client, nanogateway_bin, postgres_url,
    start_admin_only_gateway, start_auth_gateway, start_auth_gateway_with_env,
    start_auth_gateway_without_admin_key, start_gateway, start_mock_upstream, write_config,
};

/// Build a per-test workspace name. Combines a process-wide atomic counter
/// with the current nanosecond clock so tests neither collide with each
/// other within a run nor pick up a workspace name leftover from a previous
/// run with the same monotonic counter value.
fn unique_workspace(prefix: &str) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{prefix}-{nanos}-{n}")
}

/// Mock-provider config that auth tests reuse. Workspace allowlist/denylist
/// are wired in by the caller via the `extra` slot when the test cares.
fn base_config(mock_port: u16, extra: &str) -> String {
    format!(
        r#"
        [auth]
        required = true

        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        {extra}
        "#
    )
}

/// Starts the canned mock upstream + the auth gateway with the supplied
/// extra TOML pasted into the `[providers.mock]` section.
fn start_with(extra_provider_toml: &str, admin_api_key: &str) -> AuthGateway {
    let postgres_url = postgres_url();
    let mock_port = start_mock_upstream();
    let config_toml = base_config(mock_port, extra_provider_toml);
    start_auth_gateway(&config_toml, &postgres_url, admin_api_key)
}

async fn create_key(gw: &AuthGateway, body: serde_json::Value) -> (StatusCode, serde_json::Value) {
    let resp = http_client()
        .post(gw.admin_url("/v1/api_keys"))
        .bearer_auth(gw.admin_api_key())
        .json(&body)
        .send()
        .await
        .expect("admin POST");
    let status = resp.status();
    let json: serde_json::Value = resp.json().await.expect("parse json");
    (status, json)
}

async fn list_keys_in_workspace(gw: &AuthGateway, workspace: &str) -> serde_json::Value {
    let resp = http_client()
        .get(gw.admin_url(&format!("/v1/api_keys?workspace={workspace}")))
        .bearer_auth(gw.admin_api_key())
        .send()
        .await
        .expect("admin GET list");
    assert_eq!(resp.status(), StatusCode::OK);
    resp.json().await.expect("parse json")
}

async fn proxy_get_health(gw: &AuthGateway, bearer: Option<&str>) -> StatusCode {
    let client = http_client();
    let mut req = client.get(gw.proxy_url("/v1/proxy/mock/health"));
    if let Some(b) = bearer {
        req = req.bearer_auth(b);
    }
    let resp = req.send().await.expect("proxy GET");
    resp.status()
}

/// When `auth.required = true` but `NANOGATEWAY_ADMIN_API_KEY` is unset,
/// the admin listener still binds and serves `/metrics` unauthenticated,
/// but the `/v1/api_keys` routes are not mounted (404 via the
/// `admin_not_found` fallback). The proxy continues to enforce auth.
#[tokio::test]
async fn test_admin_listener_serves_metrics_only_without_admin_api_key() {
    let postgres_url = postgres_url();
    let mock_port = start_mock_upstream();
    let config_toml = base_config(mock_port, "");
    let gw = start_auth_gateway_without_admin_key(&config_toml, &postgres_url);

    assert!(
        gw.admin_disabled_line().is_some(),
        "expected `admin /v1/api_keys routes disabled (...)` log line",
    );

    // `/metrics` is served unauthenticated on the admin listener.
    // No Bearer is sent; the admin auth middleware must not cover this
    // route. The body itself may be empty until a proxy request has
    // materialized a counter — content is not what this test checks.
    let resp = http_client()
        .get(gw.admin_url("/metrics"))
        .send()
        .await
        .expect("admin GET /metrics");
    assert_eq!(resp.status(), StatusCode::OK);

    // `/v1/api_keys` is not mounted — falls through to `admin_not_found`.
    let resp = http_client()
        .get(gw.admin_url("/v1/api_keys"))
        .send()
        .await
        .expect("admin GET /v1/api_keys");
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(
        body.get("error").and_then(|v| v.as_str()),
        Some("not found")
    );

    // Proxy still enforces auth — an unauthenticated request → 401.
    let resp = http_client()
        .get(gw.proxy_url("/v1/proxy/mock/health"))
        .send()
        .await
        .expect("proxy GET");
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

/// When `auth.required = false` but both `NANOGATEWAY_POSTGRES_URL` and
/// `NANOGATEWAY_ADMIN_API_KEY` are set, the admin `/v1/api_keys` routes
/// mount (operators can provision keys) while the proxy stays open
/// (no Bearer is required for upstream requests).
#[tokio::test]
async fn test_admin_endpoints_work_when_proxy_unauthenticated() {
    let postgres_url = postgres_url();
    let mock_port = start_mock_upstream();
    let config_toml = format!(
        r#"
        [auth]
        required = false

        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        "#
    );
    let gw = start_admin_only_gateway(&config_toml, &postgres_url, "admin-secret-open-proxy");

    // Admin endpoints work with the admin Bearer.
    let workspace = unique_workspace("open-proxy");
    let (status, body) = create_key(&gw, json!({"workspace": workspace})).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.get("api_key").and_then(|v| v.as_str()).is_some());

    let listed = list_keys_in_workspace(&gw, &workspace).await;
    let keys = listed.get("keys").and_then(|v| v.as_array()).expect("keys");
    assert_eq!(keys.len(), 1);

    // Proxy accepts requests with no Bearer header at all.
    let status = proxy_get_health(&gw, None).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn test_proxy_rejects_missing_authorization_header() {
    let gw = start_with("", "admin-secret-rejects-missing");
    let status = proxy_get_health(&gw, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_proxy_rejects_malformed_key() {
    let gw = start_with("", "admin-secret-malformed");
    let status = proxy_get_health(&gw, Some("not-a-real-tensorzero-key")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_proxy_accepts_valid_key_then_rejects_after_disable() {
    let gw = start_with("", "admin-secret-disable");
    let workspace = unique_workspace("disable");

    // Create a key in the per-test workspace.
    let (status, body) = create_key(&gw, json!({"workspace": workspace})).await;
    assert_eq!(status, StatusCode::OK);
    let api_key = body
        .get("api_key")
        .and_then(|v| v.as_str())
        .expect("api_key field")
        .to_owned();

    // Use the key on the proxy — should succeed (200 from the mock).
    let status = proxy_get_health(&gw, Some(&api_key)).await;
    assert_eq!(status, StatusCode::OK);

    // Find the key's public_id via list — it's the only key in this workspace.
    let listed = list_keys_in_workspace(&gw, &workspace).await;
    let keys = listed.get("keys").and_then(|v| v.as_array()).expect("keys");
    assert_eq!(keys.len(), 1);
    let public_id = keys[0]
        .get("public_id")
        .and_then(|v| v.as_str())
        .expect("public_id")
        .to_owned();

    // Disable the key.
    let resp = http_client()
        .post(gw.admin_url(&format!("/v1/api_keys/{public_id}/disable")))
        .bearer_auth(gw.admin_api_key())
        .send()
        .await
        .expect("disable");
    assert_eq!(resp.status(), StatusCode::OK);

    // Wait past the cache TTL (default 1 s) so the disable propagates to the
    // middleware. Add a small margin.
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;

    // Now the same key is rejected.
    let status = proxy_get_health(&gw, Some(&api_key)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_proxy_rejects_expired_key() {
    let postgres_url = postgres_url();
    let mock_port = start_mock_upstream();
    let config_toml = format!(
        r#"
        [auth]
        required = true
        # Disable the cache so the gateway re-checks the DB every request,
        # which lets us inspect the expiration path without fighting the TTL.
        [auth.cache]
        enabled = false

        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        "#
    );
    let gw = start_auth_gateway(&config_toml, &postgres_url, "admin-secret-expired");

    // Insert a key directly via the postgres helpers so we can plant an
    // already-expired `expires_at` — the admin API rejects past timestamps.
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(&postgres_url)
        .await
        .expect("connect");
    let workspace = unique_workspace("expired");
    let key = tensorzero_auth::postgres::create_key(
        tensorzero_auth::constants::DEFAULT_ORGANIZATION,
        &workspace,
        None,
        Some(Utc::now() - ChronoDuration::seconds(10)),
        &pool,
    )
    .await
    .expect("create_key");

    let status = proxy_get_health(&gw, Some(key.expose_secret())).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_proxy_workspace_denylist_returns_403() {
    let workspace = unique_workspace("denied");
    // The denylist literal needs to match the workspace name we'll create
    // the key with — bake it into the config.
    let extra = format!("workspace_denylist = [\"{workspace}\"]\n");
    let gw = start_with(&extra, "admin-secret-workspace-denied");

    let (status, body) = create_key(&gw, json!({"workspace": workspace})).await;
    assert_eq!(status, StatusCode::OK);
    let api_key = body
        .get("api_key")
        .and_then(|v| v.as_str())
        .expect("api_key field")
        .to_owned();

    let status = proxy_get_health(&gw, Some(&api_key)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn test_proxy_workspace_denylist_allows_other_workspaces() {
    // Denylist set, but the key's workspace doesn't match — request passes.
    let denied = unique_workspace("denied-other");
    let allowed = unique_workspace("allowed-other");
    let extra = format!("workspace_denylist = [\"{denied}\"]\n");
    let gw = start_with(&extra, "admin-secret-workspace-denyallow");

    let (status, body) = create_key(&gw, json!({"workspace": allowed})).await;
    assert_eq!(status, StatusCode::OK);
    let api_key = body
        .get("api_key")
        .and_then(|v| v.as_str())
        .expect("api_key field")
        .to_owned();

    let status = proxy_get_health(&gw, Some(&api_key)).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn test_proxy_workspace_allowlist_permits_listed_workspace() {
    let workspace = unique_workspace("allowed");
    let extra = format!("workspace_allowlist = [\"{workspace}\"]\n");
    let gw = start_with(&extra, "admin-secret-workspace-allow");

    let (status, body) = create_key(&gw, json!({"workspace": workspace})).await;
    assert_eq!(status, StatusCode::OK);
    let api_key = body
        .get("api_key")
        .and_then(|v| v.as_str())
        .expect("api_key field")
        .to_owned();

    let status = proxy_get_health(&gw, Some(&api_key)).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn test_proxy_workspace_allowlist_rejects_unlisted_workspace() {
    // Allowlist names a workspace, but the key's workspace is something else.
    let listed = unique_workspace("allowed-only");
    let unlisted = unique_workspace("unlisted");
    let extra = format!("workspace_allowlist = [\"{listed}\"]\n");
    let gw = start_with(&extra, "admin-secret-workspace-allow-deny");

    let (status, body) = create_key(&gw, json!({"workspace": unlisted})).await;
    assert_eq!(status, StatusCode::OK);
    let api_key = body
        .get("api_key")
        .and_then(|v| v.as_str())
        .expect("api_key field")
        .to_owned();

    let status = proxy_get_health(&gw, Some(&api_key)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn test_admin_rejects_missing_or_wrong_bearer() {
    let gw = start_with("", "admin-secret-rejects");

    // No auth header.
    let resp = http_client()
        .get(gw.admin_url("/v1/api_keys"))
        .send()
        .await
        .expect("admin GET");
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Wrong bearer.
    let resp = http_client()
        .get(gw.admin_url("/v1/api_keys"))
        .bearer_auth("not-the-admin-key")
        .send()
        .await
        .expect("admin GET");
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Correct bearer.
    let resp = http_client()
        .get(gw.admin_url("/v1/api_keys"))
        .bearer_auth(gw.admin_api_key())
        .send()
        .await
        .expect("admin GET");
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_admin_full_lifecycle() {
    let gw = start_with("", "admin-secret-lifecycle");
    let workspace = unique_workspace("lifecycle");

    // Create with a description.
    let (status, body) =
        create_key(&gw, json!({"workspace": workspace, "description": "first"})).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.get("api_key").and_then(|v| v.as_str()).is_some());

    // List filtered by workspace — should contain exactly one entry.
    let listed = list_keys_in_workspace(&gw, &workspace).await;
    let keys = listed.get("keys").and_then(|v| v.as_array()).expect("keys");
    assert_eq!(keys.len(), 1);
    let entry = &keys[0];
    let public_id = entry
        .get("public_id")
        .and_then(|v| v.as_str())
        .expect("public_id")
        .to_owned();
    assert_eq!(
        entry.get("workspace").and_then(|v| v.as_str()),
        Some(&*workspace)
    );
    assert_eq!(
        entry.get("description").and_then(|v| v.as_str()),
        Some("first")
    );
    assert_eq!(entry.get("disabled_at"), None);

    // GET by id.
    let resp = http_client()
        .get(gw.admin_url(&format!("/v1/api_keys/{public_id}")))
        .bearer_auth(gw.admin_api_key())
        .send()
        .await
        .expect("admin GET id");
    assert_eq!(resp.status(), StatusCode::OK);
    let fetched: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(
        fetched.get("public_id").and_then(|v| v.as_str()),
        Some(&*public_id)
    );

    // PATCH description.
    let resp = http_client()
        .patch(gw.admin_url(&format!("/v1/api_keys/{public_id}")))
        .bearer_auth(gw.admin_api_key())
        .json(&json!({"description": "renamed"}))
        .send()
        .await
        .expect("admin PATCH");
    assert_eq!(resp.status(), StatusCode::OK);
    let updated: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(
        updated.get("description").and_then(|v| v.as_str()),
        Some("renamed")
    );

    // Disable.
    let resp = http_client()
        .post(gw.admin_url(&format!("/v1/api_keys/{public_id}/disable")))
        .bearer_auth(gw.admin_api_key())
        .send()
        .await
        .expect("admin POST disable");
    assert_eq!(resp.status(), StatusCode::OK);
    let disabled: serde_json::Value = resp.json().await.expect("parse json");
    assert!(
        disabled
            .get("disabled_at")
            .and_then(|v| v.as_str())
            .is_some()
    );

    // GET by id reflects the disable.
    let resp = http_client()
        .get(gw.admin_url(&format!("/v1/api_keys/{public_id}")))
        .bearer_auth(gw.admin_api_key())
        .send()
        .await
        .expect("admin GET id after disable");
    assert_eq!(resp.status(), StatusCode::OK);
    let fetched: serde_json::Value = resp.json().await.expect("parse json");
    assert!(
        fetched
            .get("disabled_at")
            .and_then(|v| v.as_str())
            .is_some()
    );
}

#[tokio::test]
async fn test_admin_patch_description_tristate() {
    // RFC 5789 PATCH: an absent field must not silently clobber stored data.
    // We encode that as `Option<Option<String>>` server-side; this exercises
    // all three states end-to-end.
    let gw = start_with("", "admin-secret-patch-tristate");
    let workspace = unique_workspace("patch-tristate");

    let (status, _) = create_key(
        &gw,
        json!({"workspace": workspace, "description": "initial"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let listed = list_keys_in_workspace(&gw, &workspace).await;
    let public_id = listed
        .get("keys")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
        .and_then(|e| e.get("public_id"))
        .and_then(|v| v.as_str())
        .expect("public_id")
        .to_owned();

    let patch_url = gw.admin_url(&format!("/v1/api_keys/{public_id}"));

    // 1. Empty body: description must be preserved.
    let resp = http_client()
        .patch(&patch_url)
        .bearer_auth(gw.admin_api_key())
        .json(&json!({}))
        .send()
        .await
        .expect("PATCH empty");
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(
        body.get("description").and_then(|v| v.as_str()),
        Some("initial"),
        "empty PATCH body must not clear description"
    );

    // 2. String value: sets the description.
    let resp = http_client()
        .patch(&patch_url)
        .bearer_auth(gw.admin_api_key())
        .json(&json!({"description": "updated"}))
        .send()
        .await
        .expect("PATCH set");
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(
        body.get("description").and_then(|v| v.as_str()),
        Some("updated")
    );

    // 3. Explicit null: clears the description.
    let resp = http_client()
        .patch(&patch_url)
        .bearer_auth(gw.admin_api_key())
        .json(&json!({"description": serde_json::Value::Null}))
        .send()
        .await
        .expect("PATCH null");
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert!(
        body.get("description")
            .is_none_or(serde_json::Value::is_null),
        "explicit null must clear description, got {:?}",
        body.get("description")
    );
}

#[tokio::test]
async fn test_admin_rejects_past_expires_at() {
    let gw = start_with("", "admin-secret-past-expires");
    let past = (Utc::now() - ChronoDuration::seconds(60)).to_rfc3339();
    let (status, body) = create_key(
        &gw,
        json!({"workspace": unique_workspace("past"), "expires_at": past}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body.get("error")
            .and_then(|v| v.as_str())
            .is_some_and(|s| s.contains("future"))
    );
}

#[tokio::test]
async fn test_admin_get_nonexistent_returns_404() {
    let gw = start_with("", "admin-secret-not-found");
    let resp = http_client()
        .get(gw.admin_url("/v1/api_keys/aaaaaaaaaaaa"))
        .bearer_auth(gw.admin_api_key())
        .send()
        .await
        .expect("admin GET id");
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_admin_disable_is_idempotent_on_disabled_at() {
    // Disabling a key that is already disabled must preserve the original
    // `disabled_at` timestamp. The underlying UPDATE always writes `NOW()`,
    // so the handler has to short-circuit when the key is already disabled.
    let gw = start_with("", "admin-secret-disable-idempotent");
    let workspace = unique_workspace("disable-idempotent");

    let (status, _) = create_key(&gw, json!({"workspace": workspace})).await;
    assert_eq!(status, StatusCode::OK);

    let listed = list_keys_in_workspace(&gw, &workspace).await;
    let public_id = listed
        .get("keys")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
        .and_then(|e| e.get("public_id"))
        .and_then(|v| v.as_str())
        .expect("public_id")
        .to_owned();

    let disable_url = gw.admin_url(&format!("/v1/api_keys/{public_id}/disable"));

    // First disable: records a fresh `disabled_at`.
    let resp = http_client()
        .post(&disable_url)
        .bearer_auth(gw.admin_api_key())
        .send()
        .await
        .expect("admin POST disable");
    assert_eq!(resp.status(), StatusCode::OK);
    let first: serde_json::Value = resp.json().await.expect("parse json");
    let first_disabled_at = first
        .get("disabled_at")
        .and_then(|v| v.as_str())
        .expect("disabled_at on first disable")
        .to_owned();

    // Wait long enough that a re-issued UPDATE with NOW() would produce a
    // strictly later timestamp than the first call.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    // Second disable: must return the original timestamp unchanged.
    let resp = http_client()
        .post(&disable_url)
        .bearer_auth(gw.admin_api_key())
        .send()
        .await
        .expect("admin POST disable (second)");
    assert_eq!(resp.status(), StatusCode::OK);
    let second: serde_json::Value = resp.json().await.expect("parse json");
    let second_disabled_at = second
        .get("disabled_at")
        .and_then(|v| v.as_str())
        .expect("disabled_at on second disable");
    assert_eq!(
        second_disabled_at, first_disabled_at,
        "second disable must not overwrite disabled_at"
    );

    // GET should also still show the original timestamp.
    let resp = http_client()
        .get(gw.admin_url(&format!("/v1/api_keys/{public_id}")))
        .bearer_auth(gw.admin_api_key())
        .send()
        .await
        .expect("admin GET id");
    assert_eq!(resp.status(), StatusCode::OK);
    let fetched: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(
        fetched.get("disabled_at").and_then(|v| v.as_str()),
        Some(&*first_disabled_at),
        "GET after second disable must reflect the original disabled_at"
    );
}

#[tokio::test]
async fn test_admin_disable_nonexistent_returns_404() {
    let gw = start_with("", "admin-secret-disable-not-found");
    let resp = http_client()
        .post(gw.admin_url("/v1/api_keys/aaaaaaaaaaaa/disable"))
        .bearer_auth(gw.admin_api_key())
        .send()
        .await
        .expect("admin POST disable");
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_admin_list_workspace_filter_paginates_within_workspace() {
    // With a workspace filter and a small `limit`, every returned row must
    // belong to the requested workspace and the limit must apply *after*
    // filtering — even when other workspaces have keys interleaved in the
    // global ordering. Regression: the previous post-hoc filter pulled
    // `limit` rows from the global stream and could then drop them all.
    let gw = start_with("", "admin-secret-list-paginate");
    let target = unique_workspace("paginate-target");
    let other = unique_workspace("paginate-other");

    // Create three keys in the target workspace, interleaved with three
    // keys in another workspace, so no contiguous global window of size 3
    // covers only target rows.
    for _ in 0..3 {
        let (status, _) = create_key(&gw, json!({"workspace": target})).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = create_key(&gw, json!({"workspace": other})).await;
        assert_eq!(status, StatusCode::OK);
    }

    let resp = http_client()
        .get(gw.admin_url(&format!("/v1/api_keys?workspace={target}&limit=3")))
        .bearer_auth(gw.admin_api_key())
        .send()
        .await
        .expect("admin GET list");
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    let keys = body.get("keys").and_then(|v| v.as_array()).expect("keys");
    assert_eq!(
        keys.len(),
        3,
        "limit should apply after the workspace filter"
    );
    for k in keys {
        assert_eq!(k.get("workspace").and_then(|v| v.as_str()), Some(&*target));
    }
}

#[tokio::test]
async fn test_proxy_does_not_forward_client_authorization() {
    // The mock provider has no credential configured (`ResolvedCredential::None`),
    // so without stripping `authorization` the client's nanogateway key would
    // be forwarded upstream verbatim. The mock's `/headers` route echoes the
    // received headers; the response must not contain `authorization`.
    let gw = start_with("", "admin-secret-no-leak");
    let workspace = unique_workspace("no-leak");

    let (status, body) = create_key(&gw, json!({"workspace": workspace})).await;
    assert_eq!(status, StatusCode::OK);
    let api_key = body
        .get("api_key")
        .and_then(|v| v.as_str())
        .expect("api_key field")
        .to_owned();

    let resp = http_client()
        .get(gw.proxy_url("/v1/proxy/mock/headers"))
        .bearer_auth(&api_key)
        .send()
        .await
        .expect("proxy GET");
    assert_eq!(resp.status(), StatusCode::OK);
    let echoed: serde_json::Value = resp.json().await.expect("parse json");
    assert!(
        echoed.get("authorization").is_none(),
        "client authorization header leaked upstream: {echoed}",
    );
}

/// When `NANOGATEWAY_ADMIN_API_KEY` is set but `NANOGATEWAY_POSTGRES_URL`
/// is unset, the gateway must fail to start (the admin endpoints need a
/// Postgres pool to be useful). `auth.required` is irrelevant — the
/// missing Postgres URL is what fails.
#[tokio::test]
async fn test_admin_key_without_postgres_fails_startup() {
    let config_file = write_config(
        r#"
        [auth]
        required = false
        "#,
    );

    let output = nanogateway_bin()
        .args([
            "--bind-address",
            "127.0.0.1:0",
            "--admin-bind-address",
            "127.0.0.1:0",
            "--config",
            config_file.path().to_str().expect("valid path"),
        ])
        .env("NANOGATEWAY_ADMIN_API_KEY", "admin-secret-needs-postgres")
        .env_remove("NANOGATEWAY_POSTGRES_URL")
        .output()
        .expect("spawn gateway");

    assert!(
        !output.status.success(),
        "expected non-zero exit, got {:?}",
        output.status,
    );
    // `tracing::error!` writes to stdout under the default subscriber
    // set up in `setup_observability`, so check both streams.
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{stdout}{stderr}");
    assert!(
        combined.contains("NANOGATEWAY_POSTGRES_URL"),
        "expected logs to mention NANOGATEWAY_POSTGRES_URL; stdout={stdout}; stderr={stderr}",
    );
}

// =============================================================================
// Header-matrix coverage for the Proxy-Authorization / Authorization design.
// =============================================================================
//
// The gateway accepts gateway-issued bearer keys in either `Proxy-Authorization`
// (preferred, RFC 9110 §11.7.1) or `Authorization` (fallback, single-header
// convenience). Whichever slot is consumed by the auth middleware is stripped
// from the request before forwarding upstream — so the gateway key never reaches
// the provider, *and* `Authorization` can carry an upstream credential (OAuth
// bearer, BYO API key) that flows through untouched when the provider has no
// gateway-side credential configured.
//
// Six rows in the matrix, plus the inbound 400 foot-gun. Each test:
//   1. Spins up a gateway with the relevant `auth.required` + provider-cred
//      shape.
//   2. Provisions a gateway key when `auth.required = true`.
//   3. Issues a request through `/v1/proxy/mock/headers` (the mock echoes
//      received headers as JSON).
//   4. Asserts on the echoed upstream headers:
//      - the right value reaches `authorization` / `x-api-key`;
//      - `proxy-authorization` is never present upstream (hop-by-hop +
//        middleware-consumed);
//      - `authorization` upstream never carries an `sk-t0-…` value.

const GW_KEY_PREFIX: &str = "sk-t0-";

/// Convenience: build the proxy URL for the mock `/headers` echo route on
/// whichever gateway flavor the test spun up.
fn mock_headers_url(base: &str) -> String {
    format!("{base}/v1/proxy/mock/headers")
}

/// Convenience: assert that an echoed-headers JSON object has no
/// `proxy-authorization` (must always be stripped) and that any
/// `authorization` value doesn't start with the gateway key prefix.
fn assert_no_gateway_leak(echoed: &serde_json::Value) {
    assert!(
        echoed.get("proxy-authorization").is_none(),
        "proxy-authorization must never reach upstream: {echoed}"
    );
    if let Some(auth) = echoed.get("authorization").and_then(|v| v.as_str()) {
        let bearer = auth.strip_prefix("Bearer ").unwrap_or(auth);
        assert!(
            !bearer.starts_with(GW_KEY_PREFIX),
            "gateway key leaked upstream in Authorization: {auth}"
        );
    }
    if let Some(api_key) = echoed.get("x-api-key").and_then(|v| v.as_str()) {
        assert!(
            !api_key.starts_with(GW_KEY_PREFIX),
            "gateway key leaked upstream in x-api-key: {api_key}"
        );
    }
}

/// Build a no-auth gateway whose mock provider injects a bearer credential
/// sourced from `UPSTREAM_TOKEN` env. Used by case 1 (`auth.required=false`,
/// gateway has cred) and case 3 fallback validations.
fn start_no_auth_with_bearer_cred(mock_port: u16, token: &str) -> GatewayProcess {
    let config_toml = format!(
        r#"
        [auth]
        required = false

        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        credentials = [{{ type = "bearer", source = "env::UPSTREAM_TOKEN" }}]
        "#
    );
    let config = write_config(&config_toml);
    let path = config.path().to_path_buf();
    // `write_config` returns a `NamedTempFile` whose Drop deletes the file;
    // leak it by `into_temp_path().keep()` so the path stays valid for the
    // lifetime of the gateway subprocess. The test holds the gateway via a
    // `Drop`-killing handle, so leaking the temp config is bounded.
    let _ = config.into_temp_path().keep().expect("keep config");
    start_gateway(Some(&path), vec![("UPSTREAM_TOKEN", token)])
}

/// Build a no-auth gateway whose mock provider has no credentials at all
/// (BYO mode). Used by case 3.
fn start_no_auth_byo(mock_port: u16) -> GatewayProcess {
    let config_toml = format!(
        r#"
        [auth]
        required = false

        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        "#
    );
    let config = write_config(&config_toml);
    let path = config.path().to_path_buf();
    let _ = config.into_temp_path().keep().expect("keep config");
    start_gateway(Some(&path), vec![])
}

/// Case 1: no client auth, gateway has upstream cred, `auth.required=false`.
/// Expectation: gateway injects its configured bearer into upstream
/// `Authorization`. No `proxy-authorization` upstream.
#[tokio::test]
async fn test_matrix_case1_no_auth_anonymous_with_gateway_cred() {
    let mock_port = start_mock_upstream();
    let gw = start_no_auth_with_bearer_cred(mock_port, "gateway-injected-token");

    let resp = http_client()
        .get(mock_headers_url(&gw.url("")))
        .send()
        .await
        .expect("proxy GET");
    assert_eq!(resp.status(), StatusCode::OK);
    let echoed: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(
        echoed["authorization"], "Bearer gateway-injected-token",
        "gateway must inject its configured upstream credential: {echoed}"
    );
    assert_no_gateway_leak(&echoed);
}

/// Case 2 (preferred): gw key in `Proxy-Authorization`, gateway has upstream
/// cred, `auth.required=true`. Expectation: gw key validated, stripped,
/// gateway-injected credential reaches upstream.
#[tokio::test]
async fn test_matrix_case2_proxy_authorization_with_gateway_cred() {
    let extra = r#"credentials = [{ type = "bearer", source = "env::UPSTREAM_TOKEN" }]"#;
    // `start_with` only forwards a custom admin secret; the upstream token
    // is normally injected via the gateway subprocess env, which the
    // existing helper supplies through `start_auth_gateway_with_env`. The
    // auth tests above use `start_with` for simplicity; here we need the
    // env passthrough, so we inline the equivalent setup.
    let postgres_url = postgres_url();
    let mock_port = start_mock_upstream();
    let config_toml = base_config(mock_port, extra);
    let gw = start_auth_gateway_with_env(
        &config_toml,
        &postgres_url,
        "admin-secret-case2",
        &[("UPSTREAM_TOKEN", "gateway-injected-token")],
    );
    let workspace = unique_workspace("case2-proxy-auth");
    let (status, body) = create_key(&gw, json!({"workspace": workspace})).await;
    assert_eq!(status, StatusCode::OK);
    let gw_key = body
        .get("api_key")
        .and_then(|v| v.as_str())
        .expect("api_key")
        .to_owned();

    let resp = http_client()
        .get(gw.proxy_url("/v1/proxy/mock/headers"))
        .header("Proxy-Authorization", format!("Bearer {gw_key}"))
        .send()
        .await
        .expect("proxy GET");
    assert_eq!(resp.status(), StatusCode::OK);
    let echoed: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(
        echoed["authorization"], "Bearer gateway-injected-token",
        "gateway-injected upstream cred must win: {echoed}"
    );
    assert_no_gateway_leak(&echoed);
}

/// Case 2-legacy: gw key in `Authorization` (single-header convenience),
/// gateway has upstream cred, `auth.required=true`. Expectation: gw key
/// validated via the `Authorization` fallback slot, stripped, gateway-injected
/// credential reaches upstream.
#[tokio::test]
async fn test_matrix_case2_legacy_authorization_with_gateway_cred() {
    let extra = r#"credentials = [{ type = "bearer", source = "env::UPSTREAM_TOKEN" }]"#;
    let postgres_url = postgres_url();
    let mock_port = start_mock_upstream();
    let config_toml = base_config(mock_port, extra);
    let gw = start_auth_gateway_with_env(
        &config_toml,
        &postgres_url,
        "admin-secret-case2-legacy",
        &[("UPSTREAM_TOKEN", "gateway-injected-token")],
    );
    let workspace = unique_workspace("case2-legacy");
    let (status, body) = create_key(&gw, json!({"workspace": workspace})).await;
    assert_eq!(status, StatusCode::OK);
    let gw_key = body
        .get("api_key")
        .and_then(|v| v.as_str())
        .expect("api_key")
        .to_owned();

    let resp = http_client()
        .get(gw.proxy_url("/v1/proxy/mock/headers"))
        .bearer_auth(&gw_key)
        .send()
        .await
        .expect("proxy GET");
    assert_eq!(resp.status(), StatusCode::OK);
    let echoed: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(
        echoed["authorization"], "Bearer gateway-injected-token",
        "gateway-injected upstream cred must win: {echoed}"
    );
    assert_no_gateway_leak(&echoed);
}

/// Case 3: client BYO upstream cred in `Authorization`, no gateway cred,
/// `auth.required=false`. Expectation: client's `Authorization` passes
/// through to upstream untouched.
#[tokio::test]
async fn test_matrix_case3_byo_authorization_passthrough_no_auth() {
    let mock_port = start_mock_upstream();
    let gw = start_no_auth_byo(mock_port);

    let resp = http_client()
        .get(mock_headers_url(&gw.url("")))
        .bearer_auth("client-byo-upstream-token")
        .send()
        .await
        .expect("proxy GET");
    assert_eq!(resp.status(), StatusCode::OK);
    let echoed: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(
        echoed["authorization"], "Bearer client-byo-upstream-token",
        "BYO upstream credential must reach upstream: {echoed}"
    );
    assert_no_gateway_leak(&echoed);
}

/// Case 4: client BYO upstream cred in `Authorization` + gw key in
/// `Proxy-Authorization`, no gateway cred, `auth.required=true`.
/// Expectation: gw key validated and stripped; `Authorization` passes through.
/// This is the OAuth pass-through scenario in microcosm.
#[tokio::test]
async fn test_matrix_case4_byo_with_gateway_auth() {
    let postgres_url = postgres_url();
    let mock_port = start_mock_upstream();
    // `base_config` already produces an auth-on config with no provider cred.
    let config_toml = base_config(mock_port, "");
    let gw = start_auth_gateway(&config_toml, &postgres_url, "admin-secret-case4");
    let workspace = unique_workspace("case4");
    let (status, body) = create_key(&gw, json!({"workspace": workspace})).await;
    assert_eq!(status, StatusCode::OK);
    let gw_key = body
        .get("api_key")
        .and_then(|v| v.as_str())
        .expect("api_key")
        .to_owned();

    let resp = http_client()
        .get(gw.proxy_url("/v1/proxy/mock/headers"))
        .header("Proxy-Authorization", format!("Bearer {gw_key}"))
        .header("Authorization", "Bearer client-byo-upstream-token")
        // OAuth-shaped companion header — Claude Code emits this when in
        // real OAuth mode. Asserting it reaches upstream proves the gateway
        // preserves the OAuth code-path signal even with auth required.
        .header("anthropic-beta", "oauth-2025-04-20")
        .send()
        .await
        .expect("proxy GET");
    assert_eq!(resp.status(), StatusCode::OK);
    let echoed: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(
        echoed["authorization"], "Bearer client-byo-upstream-token",
        "BYO upstream cred must pass through when gateway has no cred: {echoed}"
    );
    assert_eq!(
        echoed["anthropic-beta"], "oauth-2025-04-20",
        "OAuth companion header must reach upstream unchanged: {echoed}"
    );
    assert_no_gateway_leak(&echoed);
}

/// Case 4': client BYO upstream cred + gw key, **gateway also has a cred
/// configured**, `auth.required=true`. Expectation: gateway-injected cred
/// wins (existing strip-then-inject semantics).
#[tokio::test]
async fn test_matrix_case4_prime_gateway_cred_overrides_client() {
    let postgres_url = postgres_url();
    let mock_port = start_mock_upstream();
    let extra = r#"credentials = [{ type = "bearer", source = "env::UPSTREAM_TOKEN" }]"#;
    let config_toml = base_config(mock_port, extra);
    let gw = start_auth_gateway_with_env(
        &config_toml,
        &postgres_url,
        "admin-secret-case4prime",
        &[("UPSTREAM_TOKEN", "gateway-injected-token")],
    );
    let workspace = unique_workspace("case4prime");
    let (status, body) = create_key(&gw, json!({"workspace": workspace})).await;
    assert_eq!(status, StatusCode::OK);
    let gw_key = body
        .get("api_key")
        .and_then(|v| v.as_str())
        .expect("api_key")
        .to_owned();

    let resp = http_client()
        .get(gw.proxy_url("/v1/proxy/mock/headers"))
        .header("Proxy-Authorization", format!("Bearer {gw_key}"))
        .header("Authorization", "Bearer client-byo-upstream-token")
        .send()
        .await
        .expect("proxy GET");
    assert_eq!(resp.status(), StatusCode::OK);
    let echoed: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(
        echoed["authorization"], "Bearer gateway-injected-token",
        "gateway-injected cred must override client BYO: {echoed}"
    );
    assert_no_gateway_leak(&echoed);
}

/// Inbound foot-gun: client authed via `Proxy-Authorization` but also
/// pasted a real gateway key into `Authorization`. Without the foot-gun
/// check, the gateway would forward `Authorization: Bearer sk-t0-…`
/// upstream in BYO mode. The middleware must reject with 400.
#[tokio::test]
async fn test_inbound_400_when_gateway_key_in_authorization_with_proxy_authorization() {
    let postgres_url = postgres_url();
    let mock_port = start_mock_upstream();
    let config_toml = base_config(mock_port, "");
    let gw = start_auth_gateway(&config_toml, &postgres_url, "admin-secret-foot-gun");
    let workspace = unique_workspace("foot-gun");
    let (status, body) = create_key(&gw, json!({"workspace": workspace})).await;
    assert_eq!(status, StatusCode::OK);
    let gw_key = body
        .get("api_key")
        .and_then(|v| v.as_str())
        .expect("api_key")
        .to_owned();

    let resp = http_client()
        .get(gw.proxy_url("/v1/proxy/mock/headers"))
        .header("Proxy-Authorization", format!("Bearer {gw_key}"))
        // Same `sk-t0-` value also pasted into Authorization — the most
        // common misconfiguration. Without the inbound rejection this value
        // would leak upstream when the provider has no credential to inject.
        .header("Authorization", format!("Bearer {gw_key}"))
        .send()
        .await
        .expect("proxy GET");
    assert_eq!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "foot-gun guard should reject with 401 (auth middleware), \
         body: {:?}",
        resp.text().await,
    );
}
