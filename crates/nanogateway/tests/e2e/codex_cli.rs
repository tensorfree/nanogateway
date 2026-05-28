#![expect(
    clippy::disallowed_methods,
    reason = "e2e test reads `OPENAI_API_KEY` and `PATH` to drive the Codex CLI \
              as a subprocess against the gateway"
)]

use std::path::PathBuf;
use std::process::{Command, Stdio};

use crate::helpers::{
    http_client, postgres_url, start_auth_gateway_with_env, start_capturing_genai_mock,
    start_gateway,
};

/// Invokes the `codex` CLI in non-interactive `exec` mode with the gateway
/// configured as the OpenAI base URL, and asserts the model's reply
/// contains "Tokyo". Requires the `codex` binary on `PATH` (the e2e test
/// container installs `@openai/codex` globally; see `crates/Dockerfile.tests`).
///
/// Cells covered:
/// - `builtin` — exercised below.
/// - `gateway-auth` — skipped. The auth lane is exhaustively covered by
///   `tests/e2e/auth.rs`.
/// - `dynamic` — N/A. The Codex CLI surfaces no per-request header for
///   tenant secret injection.
/// - `streaming` — N/A. `codex exec` produces one final answer on
///   stdout; there is no streaming output surface to assert against.
#[tokio::test]
async fn test_codex_cli_returns_tokyo() {
    let api_key = std::env::var("OPENAI_API_KEY").expect("`OPENAI_API_KEY` must be set");
    let gw = start_gateway(None, vec![("OPENAI_API_KEY", api_key.as_str())]);
    let base_url = gw.url("/v1/proxy/openai/v1");

    // Codex refuses to set up helper binaries when `CODEX_HOME` is under
    // `std::env::temp_dir()` — i.e., `/tmp` on Linux, `/var/folders/...`
    // on macOS. `tempfile::tempdir()` lands there by default, so create
    // the sandbox under `$HOME` instead.
    let parent = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().expect("HOME unset and current_dir failed"));
    let home = tempfile::Builder::new()
        .prefix("codex-cli-test-")
        .tempdir_in(&parent)
        .expect("create tempdir for CODEX_HOME under $HOME");
    let cwd = home.path().to_path_buf();

    // Codex reads `openai_base_url` from `$CODEX_HOME/config.toml`; it does
    // not honor `OPENAI_BASE_URL` directly. `forced_login_method = "api"`
    // pins API-key auth so the CLI doesn't try to spin up the ChatGPT
    // browser login flow in CI. The three `false` toggles silence
    // background network activity (update check, analytics, feedback)
    // that would otherwise run during the test. `web_search = "disabled"`
    // prevents the model from invoking the web-search tool — the answer
    // ("Tokyo") is well within training data, so disabling avoids an
    // unnecessary extra network call.
    let config = format!(
        "openai_base_url = \"{base_url}\"\n\
         forced_login_method = \"api\"\n\
         check_for_update_on_startup = false\n\
         analytics = {{ enabled = false }}\n\
         feedback = {{ enabled = false }}\n\
         web_search = \"disabled\"\n"
    );
    std::fs::write(cwd.join("config.toml"), config).expect("write config.toml");

    let output = tokio::task::spawn_blocking(move || {
        Command::new("codex")
            .arg("exec")
            // Tempdir cwd isn't a git repo; without this flag `codex exec`
            // aborts up front.
            .arg("--skip-git-repo-check")
            .arg("What is the capital of Japan? Respond with only the city name.")
            .current_dir(&cwd)
            .env("HOME", &cwd)
            .env("CODEX_HOME", &cwd)
            .env("OPENAI_API_KEY", &api_key)
            .stdin(Stdio::null())
            .output()
            .expect("failed to spawn `codex` CLI (is `@openai/codex` installed?)")
    })
    .await
    .expect("spawn_blocking join");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "`codex` exited non-zero: status={:?}\nstdout: {stdout}\nstderr: {stderr}",
        output.status.code(),
    );
    assert!(
        stdout.to_ascii_lowercase().contains("tokyo"),
        "`codex` output did not contain 'tokyo':\nstdout: {stdout}\nstderr: {stderr}"
    );

    // Verify the request actually flowed through the gateway — a regression
    // that left `openai_base_url` unset (or Codex ignoring it) would still
    // produce a passing "tokyo" assertion above. The gateway bumps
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
         codex stdout: {stdout}\ncodex stderr: {stderr}"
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
        if let Ok(value) = rest.trim().parse::<u64>() {
            return value;
        }
    }
    0
}

/// Drives the `codex exec` CLI against an in-process OpenAI-shaped mock
/// with the gateway running in `auth.required = true` mode and the
/// openai provider configured as fully BYO (no upstream credential — the
/// client's own `Authorization` passes through). Asserts the end-to-end
/// auth shape reaches the mock correctly:
///
/// - Gateway authenticates via `Proxy-Authorization: Bearer sk-t0-…`
///   delivered by Codex through its provider-level `env_http_headers`
///   config. The side header must be absent from the captured upstream
///   request (hop-by-hop + middleware-consumed strip).
/// - Client-supplied `Authorization: Bearer <OPENAI_API_KEY>` flows
///   through to upstream untouched — the BYO carve-out applies because
///   the gateway has no configured credential to inject.
/// - No `sk-t0-…` value appears in upstream `Authorization` (outbound
///   safety net would refuse to forward).
///
/// Requires the `codex` binary on `PATH` and a reachable Postgres for
/// the gateway's auth store (see `NANOGATEWAY_POSTGRES_URL`).
#[tokio::test]
async fn test_codex_cli_against_mock_with_gateway_auth() {
    use serde_json::json;

    let (mock_port, captures) = start_capturing_genai_mock();
    let postgres_url = postgres_url();

    // BYO mode: explicitly clear the builtin `env::OPENAI_API_KEY` bearer
    // credential so the client's own `Authorization` header passes through.
    let config_toml = format!(
        r#"
        [auth]
        required = true

        [providers.openai]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        credentials = []
        special_routes = [
            {{ type = "openai_v1_responses", route = "/v1/responses" }},
            {{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }},
        ]
        "#
    );
    let gw =
        start_auth_gateway_with_env(&config_toml, &postgres_url, "admin-secret-codex-mock", &[]);

    let key_resp = http_client()
        .post(gw.admin_url("/v1/api_keys"))
        .bearer_auth(gw.admin_api_key())
        .json(&json!({"workspace": "codex-mock-test"}))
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

    // CODEX_HOME must live under $HOME (Codex refuses tempdirs under
    // /tmp); mirrors the live-API test above.
    let parent = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().expect("HOME unset and current_dir failed"));
    let home = tempfile::Builder::new()
        .prefix("codex-cli-mock-test-")
        .tempdir_in(&parent)
        .expect("create tempdir for CODEX_HOME under $HOME");
    let cwd = home.path().to_path_buf();

    // Codex reserves `openai` (and other builtin names) for its own
    // provider definitions; defining a `[model_providers.openai]` table
    // is rejected at config-load time. Instead, declare a custom provider
    // (`openai-gateway`) that talks the OpenAI Responses wire protocol
    // and select it via `model_provider`. The URL still routes through
    // the gateway's `/v1/proxy/openai/...` namespace because that's the
    // base URL we point Codex at — the gateway provider name in the
    // route prefix is independent of Codex's internal provider name.
    //
    // `env_http_headers` reads the value from the named env var at
    // request time and inserts it as the header value, so the env var
    // holds `Bearer sk-t0-…`.
    let base_url = gw.proxy_url("/v1/proxy/openai/v1");
    let config = format!(
        "forced_login_method = \"api\"\n\
         check_for_update_on_startup = false\n\
         analytics = {{ enabled = false }}\n\
         feedback = {{ enabled = false }}\n\
         web_search = \"disabled\"\n\
         model_provider = \"openai-gateway\"\n\
         \n\
         [model_providers.openai-gateway]\n\
         name = \"OpenAI Gateway\"\n\
         base_url = \"{base_url}\"\n\
         wire_api = \"responses\"\n\
         env_key = \"OPENAI_API_KEY\"\n\
         env_http_headers = {{ \"Proxy-Authorization\" = \"NANOGATEWAY_KEY\" }}\n"
    );
    std::fs::write(cwd.join("config.toml"), config).expect("write config.toml");

    let gw_bearer = format!("Bearer {gw_key}");
    let output = tokio::task::spawn_blocking(move || {
        Command::new("codex")
            .arg("exec")
            .arg("--skip-git-repo-check")
            .arg("What is the capital of Japan? Respond with only the city name.")
            .current_dir(&cwd)
            .env("HOME", &cwd)
            .env("CODEX_HOME", &cwd)
            // Codex sends this as `Authorization: Bearer <value>` — the
            // BYO client credential that passes through to upstream.
            .env("OPENAI_API_KEY", "client-supplied-openai-key")
            // Gateway-side auth bearer that Codex injects as
            // `Proxy-Authorization`. The gateway strips it before
            // forwarding upstream.
            .env("NANOGATEWAY_KEY", &gw_bearer)
            .stdin(Stdio::null())
            .output()
            .expect("failed to spawn `codex` CLI (is `@openai/codex` installed?)")
    })
    .await
    .expect("spawn_blocking join");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "`codex` exited non-zero: status={:?}\nstdout: {stdout}\nstderr: {stderr}",
        output.status.code(),
    );

    // Drain captures and assert the upstream header shape. The Responses
    // stream the mock emits is minimal (response.created +
    // response.completed only, no `output_text.delta` events), so Codex
    // recognizes the response as completed but prints no assistant
    // message text — that's fine for this test. What we care about is
    // that the request reached upstream with the expected headers; the
    // header assertions below are the load-bearing checks.
    let captured = captures.lock().expect("lock captures").clone();
    assert!(
        !captured.is_empty(),
        "mock received no requests; codex may not have reached upstream.\n\
         stdout: {stdout}\nstderr: {stderr}"
    );
    let req = captured.last().expect("at least one captured request");
    assert_eq!(
        req.path, "/v1/responses",
        "Codex should hit the Responses API; got {} (headers={:?})",
        req.path, req.headers
    );
    assert_eq!(
        req.header("authorization"),
        Some("Bearer client-supplied-openai-key"),
        "client Authorization must pass through to upstream in BYO mode: \
         headers = {:?}",
        req.headers,
    );
    assert!(
        req.header("proxy-authorization").is_none(),
        "Proxy-Authorization must never reach upstream: headers = {:?}",
        req.headers,
    );
    // Defense in depth: even if Authorization is set differently, it
    // must not carry the gateway key.
    if let Some(auth) = req.header("authorization") {
        assert!(
            !auth.contains("sk-t0-"),
            "gateway key leaked upstream in Authorization: {auth}"
        );
    }
}
