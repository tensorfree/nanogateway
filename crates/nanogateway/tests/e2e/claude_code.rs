#![expect(
    clippy::disallowed_methods,
    reason = "e2e test reads `ANTHROPIC_API_KEY` and `PATH` to drive the Claude Code CLI \
              as a subprocess against the gateway"
)]

use std::process::{Command, Stdio};

use crate::helpers::{http_client, start_gateway};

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
