//! Post-build e2e tests that exercise the published `nanogateway` Docker
//! image rather than the host-compiled binary spawned by the rest of the
//! suite.
//!
//! The default e2e harness runs the binary baked into the test container
//! (`rust:1.93.0-slim`), which does not catch regressions that surface only
//! inside the distroless runtime image — e.g. a new crate dependency that
//! pulls in a dynamic library `gcr.io/distroless/cc-debian13` doesn't ship,
//! or a startup path that relies on something not present in distroless.
//!
//! Tests in this module read `NANOGATEWAY_DOCKER_IMAGE` (the fully qualified
//! reference of the just-built `nanogateway-dev` container) and drive the
//! image via `docker run`. They panic when the env var is unset, so they're
//! intended to run from the dedicated `gateway-image-tests` job in
//! `.github/workflows/ci.yml` after `build-gateway-container`, not from a
//! default `cargo test`.

#![expect(
    clippy::disallowed_methods,
    reason = "post-build e2e harness reads live env (`NANOGATEWAY_DOCKER_IMAGE`, \
              `OPENAI_API_KEY`) to drive the published Docker image"
)]

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::helpers::http_client;

/// Returns the fully-qualified image reference under test. Panics if unset —
/// the dedicated CI job wires this up.
fn docker_image() -> String {
    let img = std::env::var("NANOGATEWAY_DOCKER_IMAGE").unwrap_or_default();
    assert!(
        !img.is_empty(),
        "`NANOGATEWAY_DOCKER_IMAGE` must be set for post-build container e2e tests"
    );
    img
}

/// A `docker run -d` gateway container with the proxy port (`3000`) mapped to
/// an ephemeral host port. `Drop` runs `docker rm -f` so a panicking test
/// can't leak containers.
struct GatewayContainer {
    id: String,
    host_port: u16,
}

impl GatewayContainer {
    /// Start the container, wait for `/health` to come up, and return a
    /// handle. `extra_env` is forwarded as repeated `-e KEY=VALUE` flags —
    /// use it to inject provider credentials (e.g. `OPENAI_API_KEY`).
    async fn start(image: &str, extra_env: &[(&str, &str)]) -> Self {
        let mut cmd = Command::new("docker");
        cmd.args(["run", "-d", "--rm", "-P"]);
        for (k, v) in extra_env {
            cmd.args(["-e", &format!("{k}={v}")]);
        }
        cmd.arg(image);
        let output = cmd
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("failed to spawn `docker run`");
        assert!(
            output.status.success(),
            "`docker run` failed: stderr=\n{}",
            String::from_utf8_lossy(&output.stderr),
        );
        let id = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let host_port = resolve_host_port(&id);
        let container = Self { id, host_port };
        container.wait_for_health(Duration::from_secs(30)).await;
        container
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.host_port)
    }

    async fn wait_for_health(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let client = http_client();
        loop {
            if Instant::now() >= deadline {
                panic!(
                    "gateway container {} did not pass /health within {:?}; logs:\n{}",
                    self.id,
                    timeout,
                    self.dump_logs(),
                );
            }
            if let Ok(resp) = client.get(self.url("/health")).send().await
                && resp.status().is_success()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    fn dump_logs(&self) -> String {
        Command::new("docker")
            .args(["logs", &self.id])
            .output()
            .map(|o| {
                let mut s = String::from_utf8_lossy(&o.stdout).into_owned();
                s.push_str(&String::from_utf8_lossy(&o.stderr));
                s
            })
            .unwrap_or_default()
    }
}

impl Drop for GatewayContainer {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rm", "-f", &self.id])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Parse `docker port <id> 3000/tcp` output (e.g. `0.0.0.0:32768`) into the
/// host port mapped to the gateway's proxy listener.
fn resolve_host_port(id: &str) -> u16 {
    let out = Command::new("docker")
        .args(["port", id, "3000/tcp"])
        .output()
        .expect("`docker port` invocation");
    assert!(
        out.status.success(),
        "`docker port {id} 3000/tcp` failed: {}",
        String::from_utf8_lossy(&out.stderr),
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let line = stdout.lines().next().expect("at least one mapping line");
    line.rsplit(':')
        .next()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or_else(|| panic!("unparsable `docker port` output: {stdout:?}"))
}

// `#[ignore]` keeps these out of the default e2e test binary: the rest of
// the suite runs under `cargo nextest run` (see `Dockerfile.tests`) with no
// `NANOGATEWAY_DOCKER_IMAGE` in scope, and unconditional inclusion would
// panic those runs. The dedicated `gateway-image-tests` CI job opts in by
// running the pre-built test image with `--run-ignored all -E
// 'test(docker_image)'` appended to its nextest ENTRYPOINT.

#[tokio::test]
#[ignore = "post-build: requires NANOGATEWAY_DOCKER_IMAGE pointing at a built gateway image"]
async fn health_endpoint_responds_inside_docker() {
    // `GatewayContainer::start` already polls `/health` and panics on
    // failure; this test is a named gate over the basic boot path
    // (binary execs against the distroless base, HTTP server binds, etc.).
    let image = docker_image();
    let _container = GatewayContainer::start(&image, &[]).await;
}

#[tokio::test]
#[ignore = "post-build: requires NANOGATEWAY_DOCKER_IMAGE pointing at a built gateway image"]
async fn proxies_openai_chat_completions_inside_docker() {
    let image = docker_image();
    let api_key = std::env::var("OPENAI_API_KEY").expect("`OPENAI_API_KEY` must be set");
    let container = GatewayContainer::start(&image, &[("OPENAI_API_KEY", api_key.as_str())]).await;

    let resp = http_client()
        .post(container.url("/v1/proxy/openai/v1/chat/completions"))
        .json(&json!({
            "model": "gpt-4o-mini",
            "max_tokens": 16,
            "messages": [{"role": "user", "content": "What is the capital of Japan?"}],
        }))
        .send()
        .await
        .expect("request failed");
    let status = resp.status();
    let body = resp.text().await.expect("read body");
    assert_eq!(status, 200, "body: {body}");
    assert!(
        body.to_ascii_lowercase().contains("tokyo"),
        "body did not mention Tokyo: {body}",
    );
}
