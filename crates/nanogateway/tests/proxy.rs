#![cfg(feature = "e2e_tests")]
#![expect(clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::io::Write;
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};

use axum::Json;
use axum::extract::Query;
use axum::http::HeaderMap;
use axum::routing::get;
use socket2::{Domain, Socket, Type};

/// Returns a `Command` for the nanogateway binary with a clean environment.
/// Only `PATH` (for DNS resolution) and `RUST_LOG` (for tracing output) are preserved.
fn nanogateway_bin() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_nanogateway"));
    cmd.env_clear();
    if let Ok(path) = std::env::var("PATH") {
        cmd.env("PATH", path);
    }
    cmd.env("RUST_LOG", "error");
    cmd
}

/// Binds a socket with `SO_REUSEPORT` to port 0 and returns the bound socket and actual port.
/// The bound socket must be kept alive until Pingora has bound the same address.
fn bind_reuseport() -> (Socket, u16) {
    let socket = Socket::new(Domain::IPV4, Type::STREAM, None).expect("create socket");
    socket.set_reuse_port(true).expect("set SO_REUSEPORT");
    socket
        .bind(
            &"127.0.0.1:0"
                .parse::<std::net::SocketAddr>()
                .expect("parse addr")
                .into(),
        )
        .expect("bind");
    let addr = socket.local_addr().expect("local addr");
    let port = addr.as_socket_ipv4().expect("ipv4 addr").port();
    (socket, port)
}

struct GatewayProcess {
    child: Child,
    port: u16,
    // Holds the bound `SO_REUSEPORT` socket alive until dropped.
    // Dropping this before the gateway binds would reintroduce the TOCTOU race.
    _bound_socket: Socket,
}

impl GatewayProcess {
    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
}

impl Drop for GatewayProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Starts the gateway on a random port and waits for it to be ready.
/// Uses `SO_REUSEPORT` to avoid any TOCTOU race on port allocation.
fn start_gateway(config: Option<&std::path::Path>, env_vars: Vec<(&str, &str)>) -> GatewayProcess {
    let (bound_socket, port) = bind_reuseport();

    let mut cmd = nanogateway_bin();
    cmd.args(["--bind-address", &format!("127.0.0.1:{port}")]);
    if let Some(path) = config {
        cmd.args(["--config", path.to_str().expect("valid path")]);
    }
    for (key, value) in env_vars {
        cmd.env(key, value);
    }
    cmd.stderr(Stdio::piped());

    let mut child = cmd.spawn().expect("failed to spawn gateway");

    // Wait for the server to be ready by polling the port.
    // Our reservation socket is only bound (not listening), so a successful
    // TCP connect means Pingora is now accepting connections on this port.
    for _ in 0..50 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        // Check if the child has exited (startup failure)
        if let Some(status) = child.try_wait().expect("try_wait") {
            panic!("gateway exited during startup with {status}");
        }
        if std::net::TcpStream::connect(format!("127.0.0.1:{port}")).is_ok() {
            return GatewayProcess {
                child,
                port,
                _bound_socket: bound_socket,
            };
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    panic!("gateway did not start within 5 seconds");
}

/// Starts a local HTTP mock server that echoes request details back as JSON.
/// Returns the server's port. The server runs in a background tokio task.
fn start_mock_upstream() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
    let port = listener.local_addr().expect("local addr").port();

    let echo_handler = get(|Query(params): Query<HashMap<String, String>>| async move {
        Json(serde_json::json!({ "args": params }))
    });

    let app = axum::Router::new()
        .route("/echo", echo_handler.clone())
        .route(
            "/health",
            get(|| async { Json(serde_json::json!({ "status": "ok" })) }),
        )
        .route(
            "/headers",
            get(|headers: HeaderMap| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                let x_api_key = headers
                    .get("x-api-key")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                Json(serde_json::json!({ "authorization": auth, "x-api-key": x_api_key }))
            }),
        )
        // Catch-all: echoes query params from any path (e.g. "/?key=val")
        .fallback(echo_handler);

    // Spawn in a background thread so it outlives the test's tokio runtime setup
    listener
        .set_nonblocking(true)
        .expect("set_nonblocking on mock listener");

    std::thread::spawn(move || {
        tokio::runtime::Runtime::new()
            .expect("create runtime")
            .block_on(async {
                let listener = tokio::net::TcpListener::from_std(listener).expect("from_std");
                axum::serve(listener, app).await.expect("serve");
            });
    });

    // Wait for the mock server to be ready
    for _ in 0..50 {
        std::thread::sleep(std::time::Duration::from_millis(50));
        if std::net::TcpStream::connect(format!("127.0.0.1:{port}")).is_ok() {
            return port;
        }
    }
    panic!("mock server did not start");
}

/// Writes a config file that points a provider at a local mock server (plain HTTP).
fn write_mock_provider_config(mock_port: u16) -> tempfile::NamedTempFile {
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
    tmp
}

#[tokio::test]
async fn test_unknown_provider_returns_404() {
    let gw = start_gateway(None, vec![]);

    let resp = reqwest::Client::new()
        .get(gw.url("/unknown_provider/v1/chat/completions"))
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 404);
    let body = resp.text().await.expect("read body");
    assert!(body.contains("unknown provider"), "body: {body}");
}

#[tokio::test]
async fn test_empty_path_returns_400() {
    let gw = start_gateway(None, vec![]);

    let resp = reqwest::Client::new()
        .get(gw.url("/"))
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 400);
}

#[tokio::test]
async fn test_valid_provider_forwards_request() {
    // Explicitly pass `OPENAI_API_KEY` since the child env is clean.
    let api_key = std::env::var("OPENAI_API_KEY").expect("`OPENAI_API_KEY` must be set");
    let gw = start_gateway(None, vec![("OPENAI_API_KEY", &api_key)]);

    let resp = reqwest::Client::new()
        .get(gw.url("/openai/v1/models"))
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
}

#[tokio::test]
async fn test_custom_provider_from_config() {
    let mock_port = start_mock_upstream();
    let tmp = write_mock_provider_config(mock_port);

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = reqwest::Client::new()
        .get(gw.url("/mock/health"))
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(body["status"], "ok");
}

#[tokio::test]
async fn test_query_string_preserved() {
    let mock_port = start_mock_upstream();
    let tmp = write_mock_provider_config(mock_port);

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = reqwest::Client::new()
        .get(gw.url("/mock/echo?foo=bar&baz=123"))
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(body["args"]["foo"], "bar");
    assert_eq!(body["args"]["baz"], "123");
}

#[tokio::test]
async fn test_query_string_on_bare_provider_path() {
    let mock_port = start_mock_upstream();
    let tmp = write_mock_provider_config(mock_port);

    let gw = start_gateway(Some(tmp.path()), vec![]);

    // "/mock?foo=bar" — no subpath, just provider + query string
    let resp = reqwest::Client::new()
        .get(gw.url("/mock?foo=bar"))
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(body["args"]["foo"], "bar");
}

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
            credential = {{ type = "bearer", source = "env::NANOGATEWAY_TEST_SECRET" }}
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(
        Some(tmp.path()),
        vec![("NANOGATEWAY_TEST_SECRET", "test-token-12345")],
    );

    let resp = reqwest::Client::new()
        .get(gw.url("/mock/headers"))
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
            credential = {{ type = "header", source = "env::NANOGATEWAY_TEST_SECRET", header = "X-API-Key" }}
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");

    let gw = start_gateway(
        Some(tmp.path()),
        vec![("NANOGATEWAY_TEST_SECRET", "test-header-token-99")],
    );

    let resp = reqwest::Client::new()
        .get(gw.url("/mock/headers"))
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(body["x-api-key"], "test-header-token-99");
}

#[tokio::test]
async fn test_credential_none_no_auth_header() {
    let mock_port = start_mock_upstream();
    let tmp = write_mock_provider_config(mock_port);

    let gw = start_gateway(Some(tmp.path()), vec![]);

    // mock provider has no credential — Authorization header should not be injected
    let resp = reqwest::Client::new()
        .get(gw.url("/mock/headers"))
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(body["authorization"], "");
}

/// Builtin provider with missing credential env var is silently removed.
/// The gateway starts fine, but the provider is not available.
#[tokio::test]
async fn test_builtin_provider_skipped_when_credential_missing() {
    // Start gateway with no `OPENAI_API_KEY` — the builtin `openai` provider should be skipped.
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

    // Mock provider should still work
    let resp = reqwest::Client::new()
        .get(gw.url("/mock/health"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);

    // OpenAI should be gone — returns 404
    let resp = reqwest::Client::new()
        .get(gw.url("/openai/v1/models"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 404);
}

/// User-specified provider with missing credential env var is a hard error.
/// The gateway should fail to start.
#[tokio::test]
async fn test_user_provider_fails_when_credential_missing() {
    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        br#"
        [providers.my_provider]
        hostname = "api.example.com"
        credential = { type = "bearer", source = "env::NONEXISTENT_SECRET_12345" }
        "#,
    )
    .expect("write temp file");

    // Gateway should fail to start because user-specified provider has missing credential.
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
        credential = { type = "header", source = "env::NANOGATEWAY_TEST_SECRET", header = "X API Key" }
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

    // User touched `openai`, so its credential (`env::OPENAI_API_KEY` from defaults) is mandatory.
    // Start without `OPENAI_API_KEY` — should fail.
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

    // Allowed route
    let resp = reqwest::Client::new()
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

    // Not in allowlist — blocked
    let resp = reqwest::Client::new()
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
    let resp = reqwest::Client::new()
        .get(gw.url("/mock/echo"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 403);

    // Not denied — allowed
    let resp = reqwest::Client::new()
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
    let resp = reqwest::Client::new()
        .get(gw.url("/mock/health"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 403);

    // Matches `/v1/.*`
    let resp = reqwest::Client::new()
        .get(gw.url("/mock/v1/anything"))
        .send()
        .await
        .expect("request failed");
    // Falls through to the mock's catch-all, returns 200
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
    let resp = reqwest::Client::new()
        .get(gw.url("/mock/echo?foo=bar"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(body["args"]["foo"], "bar");

    // `/health` is not in the allowlist — blocked even without query string.
    let resp = reqwest::Client::new()
        .get(gw.url("/mock/health?foo=bar"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 403);
}
