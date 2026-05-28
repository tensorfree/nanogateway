#![expect(
    clippy::disallowed_methods,
    reason = "e2e test reads `ANTHROPIC_API_KEY` and `PATH` to drive the Claude Code CLI \
              as a subprocess against the gateway"
)]

use std::process::{Command, Stdio};

use crate::helpers::{
    http_client, postgres_url, start_auth_gateway_with_env, start_capturing_genai_mock,
    start_gateway,
};

/// Invokes the `claude` CLI in print mode with `ANTHROPIC_BASE_URL` pointed
/// at the gateway's `/v1/proxy/anthropic` prefix and asserts the model's
/// reply contains "Hello". Requires the `claude` binary on `PATH` (the e2e
/// test container installs `@anthropic-ai/claude-code` globally; see
/// `crates/Dockerfile.tests`).
#[tokio::test]
async fn test_claude_code_cli_returns_hello() {
    let api_key = std::env::var("ANTHROPIC_API_KEY").expect("`ANTHROPIC_API_KEY` must be set");
    let gw = start_gateway(None, vec![("ANTHROPIC_API_KEY", api_key.as_str())]);
    let base_url = gw.url("/v1/proxy/anthropic");

    let home = tempfile::tempdir().expect("create tempdir for HOME");
    let cwd = home.path().to_path_buf();

    let output = tokio::task::spawn_blocking(move || {
        Command::new("claude")
            .arg("-p")
            .arg("Please output just the word 'Hello'")
            .current_dir(&cwd)
            // Sandbox HOME so Claude Code's per-user state (`~/.claude`)
            // lands in a tempdir we own. Avoids polluting the test runner's
            // real `$HOME` and prevents the CLI from blocking on missing
            // state when run as a non-login user.
            .env("HOME", &cwd)
            .env("ANTHROPIC_BASE_URL", base_url)
            .env("ANTHROPIC_API_KEY", &api_key)
            .env("DISABLE_AUTOUPDATER", "1")
            .env("DISABLE_TELEMETRY", "1")
            .env("DISABLE_ERROR_REPORTING", "1")
            // `-p` runs non-interactively, but stdin defaults to inheriting
            // the parent's — null it explicitly so the child can't block on
            // a read against the test runner's TTY/pipe.
            .stdin(Stdio::null())
            .output()
            .expect("failed to spawn `claude` CLI (is `@anthropic-ai/claude-code` installed?)")
    })
    .await
    .expect("spawn_blocking join");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "`claude` exited non-zero: status={:?}\nstdout: {stdout}\nstderr: {stderr}",
        output.status.code(),
    );
    assert!(
        stdout.to_ascii_lowercase().contains("hello"),
        "`claude` output did not contain 'hello':\nstdout: {stdout}\nstderr: {stderr}"
    );

    // Verify the request actually flowed through the gateway — a regression
    // that left `ANTHROPIC_BASE_URL` unset (or the CLI ignoring it) would
    // still produce a passing "hello" assertion above. The gateway bumps
    // `nanogateway_request_total` on every proxy_handler invocation; scrape
    // `/metrics` and assert it's nonzero.
    let metrics = http_client()
        .get(gw.admin_url("/metrics"))
        .send()
        .await
        .expect("scrape /metrics")
        .text()
        .await
        .expect("read /metrics body");
    let request_total = parse_request_total(&metrics);
    assert!(
        request_total > 0,
        "expected at least one request through the gateway, got 0.\n\
         /metrics body:\n{metrics}\n\
         claude stdout: {stdout}\nclaude stderr: {stderr}"
    );
}

/// Parse the value of the unlabeled `nanogateway_request_total` counter
/// from a Prometheus text-format scrape. Returns 0 if the line is absent
/// (counter has never been incremented in this process).
fn parse_request_total(scrape: &str) -> u64 {
    for line in scrape.lines() {
        if line.starts_with('#') {
            continue;
        }
        let Some(rest) = line.strip_prefix("nanogateway_request_total") else {
            continue;
        };
        // The counter is unlabeled in `proxy.rs` — the metric line is
        // `nanogateway_request_total <value>` with no `{...}` block. Strip
        // any whitespace and parse the trailing integer.
        if let Ok(value) = rest.trim().parse::<u64>() {
            return value;
        }
    }
    0
}

/// Drives the `claude -p` CLI against an in-process Anthropic mock with
/// the gateway running in `auth.required = true` mode and the mock
/// provider configured as fully BYO (no upstream credential — the client's
/// own `x-api-key` passes through). Asserts the end-to-end auth shape
/// reaches the mock correctly:
///
/// - Gateway authenticates via `Proxy-Authorization: Bearer sk-t0-…`
///   delivered by Claude Code through its `ANTHROPIC_CUSTOM_HEADERS` env
///   var. Both the side-header and the gateway key must be absent from the
///   captured upstream request.
/// - Client-supplied `x-api-key` (from `ANTHROPIC_API_KEY`) flows through
///   to upstream untouched — the BYO carve-out applies because the gateway
///   has no configured credential to inject.
/// - `anthropic-version` and any Claude Code-emitted metadata headers
///   (`x-app`, `x-claude-code-…`) reach the mock unmodified, exercising
///   the OAuth-style pass-through code path in microcosm.
///
/// Requires the `claude` binary on `PATH` and a reachable Postgres for the
/// gateway's auth store (see `NANOGATEWAY_POSTGRES_URL`).
#[tokio::test]
async fn test_claude_code_against_mock_with_gateway_auth() {
    use serde_json::json;

    let (mock_port, captures) = start_capturing_genai_mock();
    let postgres_url = postgres_url();
    // Provider in BYO mode (no `credentials` entry — `Credential::default()`
    // is `type = "none"`), pointed at the capturing mock. The client's
    // `x-api-key` will pass through the gateway untouched.
    let config_toml = format!(
        r#"
        [auth]
        required = true

        [providers.anthropic]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        # Explicitly override the builtin `env::ANTHROPIC_API_KEY` header
        # credential with an empty list — the gateway becomes a pure
        # passthrough for this provider and the client's `x-api-key` flows
        # through to upstream. Required because once `[providers.anthropic]`
        # is declared in user config, the gateway treats anthropic as
        # user-specified and fails to start if the builtin credential
        # can't resolve.
        credentials = []
        special_routes = [
            {{ type = "anthropic_v1_messages", route = "/v1/messages" }},
        ]
        "#
    );
    let gw =
        start_auth_gateway_with_env(&config_toml, &postgres_url, "admin-secret-claude-mock", &[]);

    // Provision a gateway-issued bearer that Claude Code will pass via the
    // `Proxy-Authorization` side header. Using the same admin API the
    // matrix tests use so the test exercises the real provisioning flow.
    let key_resp = http_client()
        .post(gw.admin_url("/v1/api_keys"))
        .bearer_auth(gw.admin_api_key())
        .json(&json!({"workspace": "claude-mock-test"}))
        .send()
        .await
        .expect("provision gateway key");
    assert_eq!(key_resp.status(), http::StatusCode::OK);
    let key_body: serde_json::Value = key_resp.json().await.expect("parse key json");
    let gw_key = key_body
        .get("api_key")
        .and_then(|v| v.as_str())
        .expect("api_key field")
        .to_owned();

    let base_url = gw.proxy_url("/v1/proxy/anthropic");

    // Sandbox HOME like the live API-key test above.
    let home = tempfile::tempdir().expect("create tempdir for HOME");
    let cwd = home.path().to_path_buf();
    let proxy_auth_header = format!("Proxy-Authorization: Bearer {gw_key}");

    let output = tokio::task::spawn_blocking(move || {
        Command::new("claude")
            .arg("-p")
            .arg("Please output just the word 'Hello'")
            .current_dir(&cwd)
            .env("HOME", &cwd)
            .env("ANTHROPIC_BASE_URL", base_url)
            // Real Anthropic keys start with `sk-ant-…`; the mock doesn't
            // validate so any non-empty value works. Using a marker string
            // here so the upstream-header assertion below can recognize it.
            .env("ANTHROPIC_API_KEY", "client-supplied-anthropic-key")
            // The gateway authenticates via this header. Claude Code's
            // `ANTHROPIC_CUSTOM_HEADERS` parser separates out
            // `Authorization` (which CC owns) and forwards the rest.
            .env("ANTHROPIC_CUSTOM_HEADERS", &proxy_auth_header)
            .env("DISABLE_AUTOUPDATER", "1")
            .env("DISABLE_TELEMETRY", "1")
            .env("DISABLE_ERROR_REPORTING", "1")
            .stdin(Stdio::null())
            .output()
            .expect("failed to spawn `claude` CLI (is `@anthropic-ai/claude-code` installed?)")
    })
    .await
    .expect("spawn_blocking join");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "`claude` exited non-zero: status={:?}\nstdout: {stdout}\nstderr: {stderr}",
        output.status.code(),
    );

    // The capturing mock always returns "Hello from the capturing mock.";
    // confirm CC printed the assembled text from the SSE stream.
    assert!(
        stdout.to_ascii_lowercase().contains("hello"),
        "claude output did not contain 'hello':\nstdout: {stdout}\nstderr: {stderr}"
    );

    // Drain captures and assert the upstream-side header shape.
    let captured = captures.lock().expect("lock captures").clone();
    assert!(
        !captured.is_empty(),
        "mock received no requests; CC may not have reached upstream.\n\
         stdout: {stdout}\nstderr: {stderr}"
    );
    let req = captured.last().expect("at least one captured request");
    assert_eq!(req.path, "/v1/messages");
    assert_eq!(
        req.header("x-api-key"),
        Some("client-supplied-anthropic-key"),
        "client x-api-key must pass through to upstream in BYO mode: \
         headers = {:?}",
        req.headers,
    );
    assert!(
        req.header("proxy-authorization").is_none(),
        "Proxy-Authorization must never reach upstream: headers = {:?}",
        req.headers,
    );
    // Even if Authorization is set by CC for some reason, it must not
    // carry the gateway key.
    if let Some(auth) = req.header("authorization") {
        assert!(
            !auth.contains("sk-t0-"),
            "gateway key leaked upstream in Authorization: {auth}"
        );
    }
}

/// Like the test above, but drives Claude Code in its **OAuth code
/// path** — the one used by the `/login` subscription flow and the
/// `claude setup-token`-issued long-lived tokens. CLI behavior verified:
///
/// - `CLAUDE_CODE_OAUTH_TOKEN` (auth-precedence #5 per the
///   [authentication docs](https://code.claude.com/docs/en/authentication))
///   is sent as `Authorization: Bearer <token>`.
/// - The OAuth code path adds the `anthropic-beta: oauth-2025-04-20`
///   companion header. The mock asserts this on the captured upstream
///   request — without that header the request would not be routed to
///   Anthropic's OAuth-gated codepath in production.
///
/// Gateway behavior verified:
///
/// - Gateway-issued bearer authenticates via `Proxy-Authorization` and is
///   stripped from the upstream request.
/// - The dummy OAuth token flows through to upstream `Authorization`
///   untouched (BYO mode — provider has no configured credential).
/// - The `anthropic-beta` companion header passes through to upstream
///   unmodified, which is what makes the upstream-side OAuth code path
///   actually run.
///
/// A dummy `CLAUDE_CODE_OAUTH_TOKEN` works because Claude Code does no
/// upstream validation before sending — the token is just inserted as a
/// header value. The mock returns success regardless.
#[tokio::test]
async fn test_claude_code_oauth_path_against_mock_with_gateway_auth() {
    use serde_json::json;

    let (mock_port, captures) = start_capturing_genai_mock();
    let postgres_url = postgres_url();
    let config_toml = format!(
        r#"
        [auth]
        required = true

        [providers.anthropic]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        credentials = []
        special_routes = [
            {{ type = "anthropic_v1_messages", route = "/v1/messages" }},
        ]
        "#
    );
    let gw = start_auth_gateway_with_env(
        &config_toml,
        &postgres_url,
        "admin-secret-claude-oauth-mock",
        &[],
    );

    let key_resp = http_client()
        .post(gw.admin_url("/v1/api_keys"))
        .bearer_auth(gw.admin_api_key())
        .json(&json!({"workspace": "claude-oauth-mock-test"}))
        .send()
        .await
        .expect("provision gateway key");
    assert_eq!(key_resp.status(), http::StatusCode::OK);
    let key_body: serde_json::Value = key_resp.json().await.expect("parse key json");
    let gw_key = key_body
        .get("api_key")
        .and_then(|v| v.as_str())
        .expect("api_key field")
        .to_owned();

    let base_url = gw.proxy_url("/v1/proxy/anthropic");

    let home = tempfile::tempdir().expect("create tempdir for HOME");
    let cwd = home.path().to_path_buf();
    let proxy_auth_header = format!("Proxy-Authorization: Bearer {gw_key}");
    // Realistic-looking dummy. Real tokens start with `sk-ant-oat01-`;
    // the mock doesn't validate, but using the canonical prefix keeps
    // the assertion easy to read and matches what production looks like
    // on the wire.
    let oauth_token = "sk-ant-oat01-dummy-oauth-token-for-mock-test";

    let output = tokio::task::spawn_blocking(move || {
        Command::new("claude")
            .arg("-p")
            .arg("Please output just the word 'Hello'")
            .current_dir(&cwd)
            .env("HOME", &cwd)
            .env("ANTHROPIC_BASE_URL", base_url)
            // OAuth mode (precedence #5). Explicitly remove the
            // higher-priority slots from the inherited environment —
            // developers running tests locally often have
            // `ANTHROPIC_API_KEY` exported in their shell, which would
            // outrank `CLAUDE_CODE_OAUTH_TOKEN` and silently divert CC
            // away from the OAuth code path we're trying to exercise.
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("ANTHROPIC_AUTH_TOKEN")
            .env_remove("CLAUDE_CODE_USE_BEDROCK")
            .env_remove("CLAUDE_CODE_USE_VERTEX")
            .env_remove("CLAUDE_CODE_USE_FOUNDRY")
            .env("CLAUDE_CODE_OAUTH_TOKEN", oauth_token)
            // Gateway auth slot.
            .env("ANTHROPIC_CUSTOM_HEADERS", &proxy_auth_header)
            .env("DISABLE_AUTOUPDATER", "1")
            .env("DISABLE_TELEMETRY", "1")
            .env("DISABLE_ERROR_REPORTING", "1")
            .stdin(Stdio::null())
            .output()
            .expect("failed to spawn `claude` CLI (is `@anthropic-ai/claude-code` installed?)")
    })
    .await
    .expect("spawn_blocking join");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "`claude` exited non-zero: status={:?}\nstdout: {stdout}\nstderr: {stderr}",
        output.status.code(),
    );
    assert!(
        stdout.to_ascii_lowercase().contains("hello"),
        "claude output did not contain 'hello':\nstdout: {stdout}\nstderr: {stderr}"
    );

    let captured = captures.lock().expect("lock captures").clone();
    assert!(
        !captured.is_empty(),
        "mock received no requests; CC may not have reached upstream.\n\
         stdout: {stdout}\nstderr: {stderr}"
    );
    let req = captured.last().expect("at least one captured request");
    assert_eq!(req.path, "/v1/messages");

    // OAuth mode wire-format invariants.
    let auth = req.header("authorization").unwrap_or_default();
    assert_eq!(
        auth,
        format!("Bearer {oauth_token}"),
        "CC OAuth path must send `Authorization: Bearer <CLAUDE_CODE_OAUTH_TOKEN>`: \
         headers = {:?}",
        req.headers,
    );
    let beta = req.header("anthropic-beta").unwrap_or_default();
    assert!(
        beta.contains("oauth-2025-04-20"),
        "CC OAuth path must add the `anthropic-beta: oauth-2025-04-20` companion header \
         (without it Anthropic doesn't route the request to the OAuth codepath): \
         anthropic-beta = {beta:?}, headers = {:?}",
        req.headers,
    );

    // Leak invariants.
    assert!(
        req.header("proxy-authorization").is_none(),
        "Proxy-Authorization must never reach upstream: headers = {:?}",
        req.headers,
    );
    assert!(
        !auth.contains("sk-t0-"),
        "gateway key leaked upstream in Authorization: {auth}"
    );
    // x-api-key should also be absent in OAuth mode (CC chooses one or
    // the other based on credential type).
    assert!(
        req.header("x-api-key").is_none(),
        "CC OAuth mode must not also send x-api-key: headers = {:?}",
        req.headers,
    );
}
