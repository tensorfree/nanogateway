use std::collections::HashMap;
use std::io::Write;
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};

use axum::Json;
use axum::extract::Query;
use axum::http::HeaderMap;
use axum::routing::{get, post};
use socket2::{Domain, Socket, Type};

fn header_json(headers: &HeaderMap) -> serde_json::Value {
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let x_api_key = headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    serde_json::json!({ "authorization": auth, "x-api-key": x_api_key })
}

/// Returns a `Command` for the nanogateway binary with a clean environment.
/// Only `PATH` (for DNS resolution) and `RUST_LOG` (for tracing output) are preserved.
pub fn nanogateway_bin() -> Command {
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

pub struct GatewayProcess {
    child: Child,
    port: u16,
    // Holds the bound `SO_REUSEPORT` socket alive until dropped.
    // Dropping this before the gateway binds would reintroduce the TOCTOU race.
    _bound_socket: Socket,
}

impl GatewayProcess {
    pub fn url(&self, path: &str) -> String {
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
pub fn start_gateway(
    config: Option<&std::path::Path>,
    env_vars: Vec<(&str, &str)>,
) -> GatewayProcess {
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
pub fn start_mock_upstream() -> u16 {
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
            get(|headers: HeaderMap| async move { Json(header_json(&headers)) })
                .post(|headers: HeaderMap| async move { Json(header_json(&headers)) }),
        )
        .route(
            "/v1/chat/completions",
            post(|Json(body): Json<serde_json::Value>| async move { Json(body) }),
        )
        .route(
            "/v1/responses",
            post(|Json(body): Json<serde_json::Value>| async move { Json(body) }),
        )
        .route(
            "/v1/messages",
            post(|Json(body): Json<serde_json::Value>| async move { Json(body) }),
        )
        // Catch-all: handles any path for GET (echoes query params) and POST (echoes body).
        .fallback(
            get(|Query(params): Query<HashMap<String, String>>| async move {
                Json(serde_json::json!({ "args": params }))
            })
            .post(|| async { Json(serde_json::json!({ "ok": true })) }),
        );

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
pub fn write_mock_provider_config(mock_port: u16) -> tempfile::NamedTempFile {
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

/// Writes a TOML config string to a temp file.
pub fn write_config(toml: &str) -> tempfile::NamedTempFile {
    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(toml.as_bytes()).expect("write temp file");
    tmp
}
