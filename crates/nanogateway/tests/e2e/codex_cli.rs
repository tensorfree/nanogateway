#![expect(
    clippy::disallowed_methods,
    reason = "e2e test reads `OPENAI_API_KEY` and `PATH` to drive the Codex CLI \
              as a subprocess against the gateway"
)]

use std::path::PathBuf;
use std::process::{Command, Stdio};

use crate::helpers::{http_client, start_gateway};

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
