#![cfg(feature = "e2e_tests")]
#![expect(clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::io::Write;
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};

use axum::Json;
use axum::extract::Query;
use axum::routing::get;
use socket2::{Domain, Socket, Type};

fn nanogateway_bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_nanogateway"))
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
fn start_gateway(config: Option<&std::path::Path>) -> GatewayProcess {
    let (bound_socket, port) = bind_reuseport();

    let mut cmd = nanogateway_bin();
    cmd.args(["--bind-address", &format!("127.0.0.1:{port}")]);
    if let Some(path) = config {
        cmd.args(["--config", path.to_str().expect("valid path")]);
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
    let gw = start_gateway(None);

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
    let gw = start_gateway(None);

    let resp = reqwest::Client::new()
        .get(gw.url("/"))
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 400);
}

#[tokio::test]
async fn test_valid_provider_forwards_request() {
    let gw = start_gateway(None);

    let api_key = std::env::var("OPENAI_API_KEY").expect("OPENAI_API_KEY must be set");
    let resp = reqwest::Client::new()
        .get(gw.url("/openai/v1/models"))
        .header("Authorization", format!("Bearer {api_key}"))
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
}

#[tokio::test]
async fn test_custom_provider_from_config() {
    let mock_port = start_mock_upstream();
    let tmp = write_mock_provider_config(mock_port);

    let gw = start_gateway(Some(tmp.path()));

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

    let gw = start_gateway(Some(tmp.path()));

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

    let gw = start_gateway(Some(tmp.path()));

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
