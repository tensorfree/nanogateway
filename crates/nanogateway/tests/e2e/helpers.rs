use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};

use axum::Json;
use axum::body::Body;
use axum::extract::Query;
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use futures_util::stream;
use tokio_stream::StreamExt;

/// Returns all request headers as a JSON object.
/// If a header appears multiple times, values are joined with `, ` (HTTP semantics).
fn header_json(headers: &HeaderMap) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    for (name, value) in headers.iter() {
        let key = name.as_str().to_owned();
        let val = value.to_str().unwrap_or("").to_owned();
        map.entry(key)
            .and_modify(|existing| {
                if let serde_json::Value::String(s) = existing {
                    s.push_str(", ");
                    s.push_str(&val);
                }
            })
            .or_insert(serde_json::Value::String(val));
    }
    serde_json::Value::Object(map)
}

/// Returns the path to the nanogateway binary.
///
/// Prefers `NEXTEST_BIN_EXE_nanogateway` (set at runtime by `cargo nextest run
/// --archive-file` after extracting a relocated archive) and falls back to the
/// compile-time `CARGO_BIN_EXE_nanogateway` for regular `cargo test` / non-archive
/// nextest runs.
fn nanogateway_bin_path() -> String {
    std::env::var("NEXTEST_BIN_EXE_nanogateway")
        .unwrap_or_else(|_| env!("CARGO_BIN_EXE_nanogateway").to_owned())
}

/// Returns a `Command` for the nanogateway binary with a clean environment.
/// Only `PATH` (for DNS resolution) and `RUST_LOG` (for tracing output) are preserved.
pub fn nanogateway_bin() -> Command {
    let mut cmd = Command::new(nanogateway_bin_path());
    cmd.env_clear();
    if let Ok(path) = std::env::var("PATH") {
        cmd.env("PATH", path);
    }
    cmd.env("RUST_LOG", "error");
    cmd
}

pub struct GatewayProcess {
    child: Child,
    port: u16,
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

/// Starts the gateway on port 0 (OS-assigned) and discovers the actual port
/// by parsing the "listening on ..." log line from stdout.
pub fn start_gateway(
    config: Option<&std::path::Path>,
    env_vars: Vec<(&str, &str)>,
) -> GatewayProcess {
    let mut cmd = nanogateway_bin();
    cmd.args(["--bind-address", "127.0.0.1:0"]);
    if let Some(path) = config {
        cmd.args(["--config", path.to_str().expect("valid path")]);
    }
    for (key, value) in env_vars {
        cmd.env(key, value);
    }
    // tracing outputs to stdout by default; capture it to parse the listening port.
    cmd.env("RUST_LOG", "info");
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    let mut child = cmd.spawn().expect("failed to spawn gateway");
    let stdout = child.stdout.take().expect("stdout");
    let reader = BufReader::new(stdout);

    // Parse the port from the "listening on 127.0.0.1:<port>" log line.
    let mut port = None;
    let mut lines = reader.lines();
    for line in &mut lines {
        let line = line.expect("read line");
        if line.contains("listening on ")
            && let Some(p) = line.rsplit(':').next().and_then(|p| p.parse::<u16>().ok())
        {
            port = Some(p);
            break;
        }
    }

    let port = port.expect("gateway did not log listening address");

    // Drain remaining stdout in a background thread to prevent the gateway
    // from blocking on stdout writes when the pipe buffer fills up.
    std::thread::spawn(move || for _ in lines {});

    GatewayProcess { child, port }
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
        // Sends 3 chunks with 500ms delays between them (total ~1s).
        // Used to verify the proxy streams responses instead of buffering.
        .route(
            "/slow-stream",
            get(|| async {
                let chunks: Vec<Result<String, std::io::Error>> = vec![
                    Ok("chunk1\n".to_owned()),
                    Ok("chunk2\n".to_owned()),
                    Ok("chunk3\n".to_owned()),
                ];
                let stream = stream::iter(chunks).throttle(std::time::Duration::from_millis(500));
                Body::from_stream(stream).into_response()
            }),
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
