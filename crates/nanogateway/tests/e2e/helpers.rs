#![expect(clippy::unwrap_used)]
#![expect(
    clippy::disallowed_methods,
    reason = "e2e test harness reads live env (`NEXTEST_BIN_EXE_nanogateway`, `PATH`, `NANOGATEWAY_E2E_PROXY`, `NANOGATEWAY_POSTGRES_URL`, `NANOGATEWAY_VALKEY_URL`) to wire up the gateway subprocess against real infrastructure"
)]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::body::Body;
use axum::extract::Query;
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use futures_util::stream;
use tensorzero_http::TensorzeroHttpClient;
use tokio_stream::StreamExt;

/// Returns a `TensorzeroHttpClient` configured for tests. Each test call
/// builds a fresh client to mirror the previous `reqwest::Client::new()`
/// pattern; the underlying `TensorzeroHttpClient` is cheap to construct
/// (sub-clients are lazily initialized on first use). Honors
/// `NANOGATEWAY_E2E_PROXY` to match the gateway binary under test.
pub fn http_client() -> TensorzeroHttpClient {
    nanogateway::proxy::build_http_client(&nanogateway_config::GatewayConfig::default()).unwrap()
}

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
/// Only `PATH` (for DNS resolution) and `RUST_LOG` (for tracing output) are
/// preserved, plus `NANOGATEWAY_E2E_PROXY` so the gateway routes outbound
/// provider traffic through the caching MITM proxy when CI sets it.
pub fn nanogateway_bin() -> Command {
    let mut cmd = Command::new(nanogateway_bin_path());
    cmd.env_clear();
    if let Ok(path) = std::env::var("PATH") {
        cmd.env("PATH", path);
    }
    if let Ok(proxy) = std::env::var("NANOGATEWAY_E2E_PROXY") {
        cmd.env("NANOGATEWAY_E2E_PROXY", proxy);
    }
    cmd.env("RUST_LOG", "error");
    cmd
}

pub struct GatewayProcess {
    child: Child,
    port: u16,
    admin_port: u16,
    captured_stdout: Arc<Mutex<Vec<String>>>,
    captured_stderr: Arc<Mutex<Vec<String>>>,
}

impl GatewayProcess {
    pub fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    pub fn admin_url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.admin_port)
    }

    /// Snapshot of the gateway subprocess's captured stdout/stderr lines so
    /// far. The background drainer threads append into a shared buffer;
    /// callers (typically test failure paths) use this to dump diagnostic
    /// output that would otherwise be silently discarded.
    pub fn captured_output(&self) -> (Vec<String>, Vec<String>) {
        let stdout = self.captured_stdout.lock().unwrap().clone();
        let stderr = self.captured_stderr.lock().unwrap().clone();
        (stdout, stderr)
    }

    /// Send SIGTERM and block until the gateway exits. Used by tests that
    /// need the §11.3 graceful-shutdown path to run — e.g. the OTel e2e
    /// tests, where the OTLP exporter only flushes batched spans on
    /// shutdown.
    ///
    /// `unsafe_code = "forbid"` rules out a direct `libc::kill` call, so
    /// this shells out to `/bin/kill`. Shell ≠ great taste, but the only
    /// alternative is a new dep (`nix`) for one signal send.
    pub fn shutdown_gracefully(mut self, timeout: std::time::Duration) {
        send_signal_and_wait(&mut self.child, "-TERM", timeout);
    }

    /// Same as [`shutdown_gracefully`] but sends SIGINT — what an
    /// interactive shell delivers on Ctrl-C. The gateway's signal handler
    /// treats both the same, but tests that specifically exercise the
    /// Ctrl-C path (e.g. verifying spans are still flushed when the
    /// operator interrupts an in-flight request) use this entry point so
    /// the intent is explicit at the call site.
    pub fn shutdown_via_sigint(mut self, timeout: std::time::Duration) {
        send_signal_and_wait(&mut self.child, "-INT", timeout);
    }
}

impl Drop for GatewayProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Send `signal_flag` (e.g. `"-TERM"`, `"-INT"`) to `child` via
/// `/bin/kill` and poll until it exits or `timeout` elapses, falling back
/// to SIGKILL if the process doesn't shut down in time. `Child::try_wait`
/// is non-blocking; the OTel shutdown path waits up to ~15s for in-flight
/// spans + an OTLP batch flush, so callers pass a timeout that covers it.
fn send_signal_and_wait(child: &mut Child, signal_flag: &str, timeout: std::time::Duration) {
    let pid = child.id().to_string();
    let _ = Command::new("/bin/kill").args([signal_flag, &pid]).status();

    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if std::time::Instant::now() >= deadline => break,
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(20)),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Starts the gateway on OS-assigned ports for both the proxy and admin
/// listeners, then discovers the actual ports by parsing the two
/// "listening on ..." log lines from stdout.
pub fn start_gateway(
    config: Option<&std::path::Path>,
    env_vars: Vec<(&str, &str)>,
) -> GatewayProcess {
    start_gateway_with_env_removes(config, env_vars, &[])
}

/// Like [`start_gateway`], but also explicitly removes the given env
/// vars from the spawned gateway's environment.
///
/// The default `Command` spawn inherits the parent's environment, so
/// omitting an env var from the explicit `env_vars` list does *not*
/// prevent the child from seeing it. Callers that need a
/// guaranteed-absent env var in the child must list it in
/// `env_removes` — used by the dynamic SDK matrix cell to verify the
/// gateway can't silently fall back to an inherited credential env
/// var when the per-request `dynamic::` override regresses.
pub fn start_gateway_with_env_removes(
    config: Option<&std::path::Path>,
    env_vars: Vec<(&str, &str)>,
    env_removes: &[&str],
) -> GatewayProcess {
    let mut cmd = nanogateway_bin();
    cmd.args([
        "--bind-address",
        "127.0.0.1:0",
        "--admin-bind-address",
        "127.0.0.1:0",
    ]);
    if let Some(path) = config {
        cmd.args(["--config", path.to_str().expect("valid path")]);
    }
    for (key, value) in env_vars {
        cmd.env(key, value);
    }
    for name in env_removes {
        cmd.env_remove(name);
    }
    // tracing outputs to stdout by default; capture it to parse the listening port.
    cmd.env("RUST_LOG", "info");
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    let mut child = cmd.spawn().expect("failed to spawn gateway");
    let stdout = child.stdout.take().expect("stdout");
    let stderr = child.stderr.take().expect("stderr");
    let reader = BufReader::new(stdout);

    let captured_stdout: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_stderr: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    // Spawn the stderr drainer up front (rather than after we've found the
    // listening-address lines) so that if the gateway exits during startup
    // we have its stderr available to surface in the failure-dump panic
    // below. Otherwise stderr stays buffered in the pipe and the operator
    // sees only `gateway did not log proxy listening address` with no
    // explanation.
    let stderr_buf = Arc::clone(&captured_stderr);
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            stderr_buf.lock().unwrap().push(line);
        }
    });

    let mut port = None;
    let mut admin_port = None;
    let mut lines = reader.lines();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    for line in &mut lines {
        let line = line.expect("read line");
        if let Some(rest) = line.split_once("proxy listening on ") {
            port = parse_port_from_addr(rest.1);
        } else if let Some(rest) = line.split_once("admin API listening on ") {
            admin_port = parse_port_from_addr(rest.1);
        }
        captured_stdout.lock().unwrap().push(line);
        if port.is_some() && admin_port.is_some() {
            break;
        }
        if std::time::Instant::now() >= deadline {
            break;
        }
    }

    let port = port.unwrap_or_else(|| {
        panic!(
            "gateway did not log proxy listening address\n\
             --- gateway stdout ---\n{}\n\
             --- gateway stderr ---\n{}",
            captured_stdout.lock().unwrap().join("\n"),
            captured_stderr.lock().unwrap().join("\n"),
        )
    });
    let admin_port = admin_port.unwrap_or_else(|| {
        panic!(
            "gateway did not log admin listening address\n\
             --- gateway stdout ---\n{}\n\
             --- gateway stderr ---\n{}",
            captured_stdout.lock().unwrap().join("\n"),
            captured_stderr.lock().unwrap().join("\n"),
        )
    });

    // Drain remaining stdout in a background thread to prevent the gateway
    // from blocking on stdout writes when the pipe buffer fills up. Capture
    // lines into the shared buffer so test failures can dump them later
    // (the gateway logs tracing output to stdout at RUST_LOG=info).
    let stdout_buf = Arc::clone(&captured_stdout);
    std::thread::spawn(move || {
        for line in lines.map_while(Result::ok) {
            stdout_buf.lock().unwrap().push(line);
        }
    });

    GatewayProcess {
        child,
        port,
        admin_port,
        captured_stdout,
        captured_stderr,
    }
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
        // Sleeps before returning the response head — exercises the
        // overhead-tracking middleware's egress-subtraction path. Total
        // upstream latency dominates request time, but the recorded
        // overhead histogram should stay small.
        .route(
            "/slow",
            get(|| async {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                Json(serde_json::json!({ "status": "ok" }))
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

/// Starts a mock upstream whose `POST /v1/chat/completions` handler
/// returns `fail_status` for the first `fail_count` requests, then
/// echoes the request body with 200 for every subsequent request.
///
/// Used to exercise the retry loop in `Strategy::Request`: a test sets
/// `retries = N` on the routing entry and points the target at a flaky
/// mock to assert which status codes trigger a retry and which don't.
/// Counter is server-side state so the gateway's repeated dispatches
/// against the same URL see different responses.
pub fn start_flaky_mock_upstream(fail_status: u16, fail_count: usize) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind flaky mock");
    let port = listener.local_addr().expect("local addr").port();

    // Count requests served so we can fail the first `fail_count` and pass
    // everything after. `fetch_add(1)` returns the *prior* value, so the
    // first request reads 0, second reads 1, etc. — clean off-by-one-free
    // comparison against `fail_count`. Unbounded growth doesn't matter:
    // tests are short-lived and a `usize` won't roll over.
    let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let fail_status_code =
        axum::http::StatusCode::from_u16(fail_status).expect("valid fail_status");

    let chat_handler = post(move |Json(body): Json<serde_json::Value>| {
        let seen = Arc::clone(&seen);
        async move {
            let prior = seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if prior < fail_count {
                (
                    fail_status_code,
                    Json(serde_json::json!({"error": {"message": "flaky mock failure", "code": fail_status}})),
                )
                    .into_response()
            } else {
                (axum::http::StatusCode::OK, Json(body)).into_response()
            }
        }
    });

    let app = axum::Router::new().route("/v1/chat/completions", chat_handler);

    listener
        .set_nonblocking(true)
        .expect("set_nonblocking on flaky mock listener");
    std::thread::spawn(move || {
        tokio::runtime::Runtime::new()
            .expect("create runtime")
            .block_on(async {
                let listener = tokio::net::TcpListener::from_std(listener).expect("from_std");
                axum::serve(listener, app).await.expect("serve");
            });
    });

    for _ in 0..50 {
        std::thread::sleep(std::time::Duration::from_millis(50));
        if std::net::TcpStream::connect(format!("127.0.0.1:{port}")).is_ok() {
            return port;
        }
    }
    panic!("flaky mock server did not start");
}

/// Starts a mock upstream that returns canned realistic completion bodies.
/// Use this when a test needs the parser/IntoGenAi pipeline to actually
/// see provider-shaped responses — `start_mock_upstream`'s echo handler
/// would parse but populate almost nothing on `ResponseParts`.
///
/// Routes:
///
/// - `POST /v1/chat/completions` — OpenAI Chat Completions (non-streaming).
/// - `POST /v1/chat/completions/stream` — OpenAI streaming (SSE).
/// - `POST /v1/responses` — OpenAI Responses API (non-streaming). Returns a
///   `usage.output_tokens_details.reasoning_tokens` breakdown so the
///   `gen_ai.usage.reasoning.output_tokens` span attribute lands.
/// - `POST /v1/messages` — Anthropic Messages (non-streaming). Switches to
///   SSE when the request body sets `"stream": true`.
/// - `POST /v1beta/models/gemini-mock:generateContent` — Gemini (Google
///   AI Studio), non-streaming.
/// - `POST /v1beta/models/gemini-mock:streamGenerateContent` — Gemini
///   streaming (SSE; each event is a partial GenerateContentResponse).
pub fn start_canned_genai_upstream() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind canned upstream");
    let port = listener.local_addr().expect("local addr").port();

    let chat_handler = post(|Json(body): Json<serde_json::Value>| async move {
        let req_model = body
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or("gpt-4o-mini");
        // Mirror the OpenAI Chat Completions response shape closely
        // enough that `parse_response` populates response_id / model /
        // finish reasons / usage / output messages.
        Json(serde_json::json!({
            "id": "chatcmpl-mock-001",
            "object": "chat.completion",
            "created": 1_700_000_000,
            "model": format!("{req_model}-2024"),
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "Hi from the canned mock."},
                "finish_reason": "stop",
            }],
            "usage": {
                "prompt_tokens": 11,
                "completion_tokens": 7,
                "total_tokens": 18,
            },
        }))
    });

    let chat_stream_handler = post(|Json(body): Json<serde_json::Value>| async move {
        let req_model = body
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or("gpt-4o-mini")
            .to_owned();
        // Two delta chunks (role+content + content) and a final chunk
        // with `finish_reason`. `[DONE]` sentinel mirrors the live
        // OpenAI stream.
        let chunks: Vec<Result<String, std::io::Error>> = vec![
            Ok(format!(
                "data: {{\"id\":\"chatcmpl-mock-stream\",\"object\":\"chat.completion.chunk\",\"model\":\"{req_model}-stream\",\"choices\":[{{\"index\":0,\"delta\":{{\"role\":\"assistant\",\"content\":\"Hi \"}},\"finish_reason\":null}}]}}\n\n",
            )),
            Ok(format!(
                "data: {{\"id\":\"chatcmpl-mock-stream\",\"object\":\"chat.completion.chunk\",\"model\":\"{req_model}-stream\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"streaming.\"}},\"finish_reason\":null}}]}}\n\n",
            )),
            Ok(format!(
                "data: {{\"id\":\"chatcmpl-mock-stream\",\"object\":\"chat.completion.chunk\",\"model\":\"{req_model}-stream\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":11,\"completion_tokens\":4,\"total_tokens\":15}}}}\n\n",
            )),
            Ok("data: [DONE]\n\n".to_owned()),
        ];
        let stream = stream::iter(chunks);
        (
            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
            Body::from_stream(stream),
        )
    });

    let responses_handler = post(|Json(body): Json<serde_json::Value>| async move {
        let req_model = body
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or("gpt-5")
            .to_owned();
        // Mirror the OpenAI Responses-API shape closely enough that
        // `openai_responses::parse_response` populates response_id / model
        // / output messages / status -> finish_reason / usage including
        // the reasoning-tokens breakdown.
        Json(serde_json::json!({
            "id": "resp_mock-001",
            "object": "response",
            "created_at": 1_700_000_000,
            "model": req_model,
            "status": "completed",
            "output": [{
                "type": "message",
                "id": "msg_mock-001",
                "role": "assistant",
                "status": "completed",
                "content": [{
                    "type": "output_text",
                    "text": "Hi from the canned mock.",
                    "annotations": [],
                }],
            }],
            "usage": {
                "input_tokens": 11,
                "output_tokens": 9,
                "input_tokens_details": {"cached_tokens": 0},
                "output_tokens_details": {"reasoning_tokens": 4},
                "total_tokens": 20,
            },
        }))
    });

    let messages_handler = post(|Json(body): Json<serde_json::Value>| async move {
        let req_model = body
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or("claude-3-5-sonnet")
            .to_owned();
        let stream_requested = body
            .get("stream")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        if !stream_requested {
            return Json(serde_json::json!({
                "id": "msg_mock-001",
                "type": "message",
                "role": "assistant",
                "model": req_model,
                "content": [{"type": "text", "text": "Hi from the canned mock."}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 12, "output_tokens": 6},
            }))
            .into_response();
        }

        // Anthropic streaming uses named SSE events with the explicit
        // content-block lifecycle. Three deltas → stop.
        let chunks: Vec<Result<String, std::io::Error>> = vec![
                Ok(format!(
                    "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_mock-stream\",\"role\":\"assistant\",\"model\":\"{req_model}\",\"usage\":{{\"input_tokens\":12,\"output_tokens\":0}}}}}}\n\n",
                )),
                Ok("event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n".to_owned()),
                Ok("event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hi \"}}\n\n".to_owned()),
                Ok("event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"streaming.\"}}\n\n".to_owned()),
                Ok("event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n".to_owned()),
                Ok("event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":4}}\n\n".to_owned()),
                Ok("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_owned()),
            ];
        let stream = stream::iter(chunks);
        (
            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
            Body::from_stream(stream),
        )
            .into_response()
    });

    // Gemini handler — `:generateContent` returns a non-streaming
    // GenerateContentResponse; `:streamGenerateContent` returns an SSE
    // stream of partial GenerateContentResponse payloads. We hardcode
    // `gemini-mock` as the model in the path so the gateway's
    // SpecialRoute pattern can match a literal route.
    let generate_handler = post(|Json(body): Json<serde_json::Value>| async move {
        let req_model = body
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or("gemini-mock")
            .to_owned();
        Json(serde_json::json!({
            "candidates": [{
                "content": {"role": "model", "parts": [{"text": "Hi from the canned mock."}]},
                "finishReason": "STOP",
                "index": 0,
            }],
            "usageMetadata": {
                "promptTokenCount": 9,
                "candidatesTokenCount": 6,
                "totalTokenCount": 15,
            },
            "modelVersion": format!("{req_model}-001"),
            "responseId": "resp_mock-001",
        }))
    });

    let stream_generate_handler = post(|_body: Json<serde_json::Value>| async move {
        // Gemini streaming: each `data:` event is a partial
        // GenerateContentResponse. Three text chunks then a final event
        // with finishReason + usageMetadata.
        let chunks: Vec<Result<String, std::io::Error>> = vec![
            Ok("data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Hi \"}]},\"index\":0}]}\n\n".to_owned()),
            Ok("data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"streaming.\"}]},\"index\":0}]}\n\n".to_owned()),
            Ok("data: {\"candidates\":[{\"finishReason\":\"STOP\",\"index\":0}],\"usageMetadata\":{\"promptTokenCount\":9,\"candidatesTokenCount\":4,\"totalTokenCount\":13},\"modelVersion\":\"gemini-mock-001\",\"responseId\":\"resp_mock-stream\"}\n\n".to_owned()),
        ];
        let stream = stream::iter(chunks);
        (
            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
            Body::from_stream(stream),
        )
    });

    // JSON-array streaming variant — both AI Studio and Vertex's
    // streamGenerateContent return this format when `?alt=sse` is not
    // set: a single JSON-array body whose elements are partial
    // GenerateContentResponses. Same content as the SSE handler,
    // re-shaped as an array, served with Content-Type application/json.
    let stream_generate_jsonarray_handler = post(|_body: Json<serde_json::Value>| async move {
        let body = serde_json::json!([
            {"candidates":[{"content":{"role":"model","parts":[{"text":"Hi "}]},"index":0}]},
            {"candidates":[{"content":{"role":"model","parts":[{"text":"streaming."}]},"index":0}]},
            {"candidates":[{"finishReason":"STOP","index":0}],"usageMetadata":{"promptTokenCount":9,"candidatesTokenCount":4,"totalTokenCount":13},"modelVersion":"gemini-mock-001","responseId":"resp_mock-stream"},
        ]);
        Json(body)
    });

    // AWS Bedrock Converse handler — non-streaming. Returns a canned
    // ConverseOutput envelope shaped per the API reference. The
    // hardcoded `bedrock-mock` model name lines up with the
    // `/model/bedrock-mock/converse` literal route used by the e2e test.
    let bedrock_converse_handler = post(|_body: Json<serde_json::Value>| async move {
        Json(serde_json::json!({
            "output": {
                "message": {
                    "role": "assistant",
                    "content": [{"text": "Hi from the canned bedrock mock."}],
                },
            },
            "stopReason": "end_turn",
            "usage": {
                "inputTokens": 11,
                "outputTokens": 7,
                "totalTokens": 18,
            },
            "metrics": {"latencyMs": 42},
        }))
    });

    let app = axum::Router::new()
        .route("/v1/chat/completions", chat_handler.clone())
        .route("/v1/chat/completions/stream", chat_stream_handler.clone())
        // Azure OpenAI uses the same chat-completions wire format but a
        // different URL shape: deployment name in path. Hardcode
        // `azure-mock` as the deployment so the e2e config can use a
        // literal `SpecialRoute`.
        .route(
            "/openai/deployments/azure-mock/chat/completions",
            chat_handler,
        )
        .route(
            "/openai/deployments/azure-mock/chat/completions/stream",
            chat_stream_handler,
        )
        .route("/v1/messages", messages_handler)
        .route("/v1/responses", responses_handler)
        .route(
            "/v1beta/models/gemini-mock:generateContent",
            generate_handler.clone(),
        )
        .route(
            "/v1beta/models/gemini-mock:streamGenerateContent",
            stream_generate_handler.clone(),
        )
        // JSON-array streaming variant under a distinct model name so the
        // SSE-shaped routes above keep their existing test coverage.
        .route(
            "/v1beta/models/gemini-mock-jsonarray:streamGenerateContent",
            stream_generate_jsonarray_handler.clone(),
        )
        // Vertex shares the Gemini wire format, served at the canonical
        // Vertex URL shape: `/v1/projects/.../locations/.../publishers/google/models/{model}:{generate,streamGenerate}Content`.
        .route(
            "/v1/projects/{project}/locations/{location}/publishers/google/models/gemini-mock:generateContent",
            generate_handler,
        )
        .route(
            "/v1/projects/{project}/locations/{location}/publishers/google/models/gemini-mock:streamGenerateContent",
            stream_generate_handler,
        )
        .route(
            "/v1/projects/{project}/locations/{location}/publishers/google/models/gemini-mock-jsonarray:streamGenerateContent",
            stream_generate_jsonarray_handler,
        )
        .route("/model/bedrock-mock/converse", bedrock_converse_handler);

    listener
        .set_nonblocking(true)
        .expect("set_nonblocking on canned listener");

    std::thread::spawn(move || {
        tokio::runtime::Runtime::new()
            .expect("create runtime")
            .block_on(async {
                let listener = tokio::net::TcpListener::from_std(listener).expect("from_std");
                axum::serve(listener, app).await.expect("serve");
            });
    });

    for _ in 0..50 {
        std::thread::sleep(std::time::Duration::from_millis(50));
        if std::net::TcpStream::connect(format!("127.0.0.1:{port}")).is_ok() {
            return port;
        }
    }
    panic!("canned upstream did not start");
}

/// Starts a raw-TCP mock upstream that flushes a fully-formed response
/// head plus a partial body and then closes the connection without the
/// terminating chunked trailer. Used to exercise the gateway's
/// tee-stream-error path: the upstream advertises chunked transfer-
/// encoding, writes one chunk, then drops the socket — so reqwest's
/// `send()` succeeds (head is intact, status 200) but `bytes_stream()`
/// observes `Poll::Ready(Some(Err(_)))` mid-flight. The tee stashes the
/// formatted error on `CapturedBody::Full`, and the proxy surfaces it
/// on the inner CLIENT span.
///
/// We bypass axum here on purpose: `axum::serve` + `Body::from_stream`
/// folds a stream-error into a connection abort *before* writing the
/// response head, which produces a `send()`-side failure rather than a
/// body-stream error — the wrong path for this test.
pub fn start_failing_stream_upstream() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind failing upstream");
    let port = listener.local_addr().expect("local addr").port();
    listener.set_nonblocking(false).expect("blocking listener");

    std::thread::spawn(move || {
        loop {
            let mut stream = match listener.accept() {
                Ok((s, _)) => s,
                Err(_) => return,
            };
            // Drain the request head so the client sees its write flush.
            // Reading until \r\n\r\n is enough — we don't care about the
            // body for this test (POST payload may follow but the test
            // closes the socket after writing the partial response).
            let mut buf = [0u8; 4096];
            let mut accumulated = Vec::new();
            while accumulated.windows(4).all(|w| w != b"\r\n\r\n") {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => accumulated.extend_from_slice(&buf[..n]),
                }
                if accumulated.len() > 64 * 1024 {
                    break;
                }
            }

            // Chunked-encoded response with one chunk and no terminator.
            // The hex length (`3e` == 62 bytes) matches the body fragment
            // below so reqwest reads the full chunk before the EOF.
            let response = b"HTTP/1.1 200 OK\r\n\
                Content-Type: application/json\r\n\
                Transfer-Encoding: chunked\r\n\
                Connection: close\r\n\
                \r\n\
                3e\r\n\
                {\"id\":\"chatcmpl-mock-fail\",\"object\":\"chat.completion\",\"choices\":[\r\n";
            let _ = stream.write_all(response);
            // Drop without writing the `0\r\n\r\n` terminator — reqwest
            // surfaces an error from `bytes_stream()`.
            drop(stream);
        }
    });

    for _ in 0..50 {
        std::thread::sleep(std::time::Duration::from_millis(50));
        if std::net::TcpStream::connect(format!("127.0.0.1:{port}")).is_ok() {
            return port;
        }
    }
    panic!("failing upstream did not start");
}

/// Starts a mock upstream that emits an OpenAI Chat Completions SSE stream
/// with `chunk_delay_ms` between every chunk. Three text delta chunks then
/// a final chunk with `finish_reason=stop`. Routes both `/v1/chat/completions`
/// and `/v1/chat/completions/stream` so a `special_routes` declaration of
/// either form picks the streaming parser path.
///
/// Used by the client-disconnect e2e tests: spaced-out chunks give the test
/// client time to receive a few bytes from the gateway, then drop the
/// response without reading the rest. The gateway's response-body tee
/// observes that drop and flips `nanogateway.otel.client_disconnected` on
/// the inner CLIENT span.
pub fn start_slow_streaming_chat_completions_upstream(chunk_delay_ms: u64) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind slow stream upstream");
    let port = listener.local_addr().expect("local addr").port();

    let handler = post(move || async move {
        let chunk = |delta: serde_json::Value, finish_reason: Option<&'static str>| {
            format!(
                "data: {}\n\n",
                serde_json::json!({
                    "id": "chatcmpl-mock-slow",
                    "object": "chat.completion.chunk",
                    "model": "gpt-4o-slow",
                    "choices": [{
                        "index": 0,
                        "delta": delta,
                        "finish_reason": finish_reason,
                    }],
                })
            )
        };
        let final_chunk = format!(
            "data: {}\n\n",
            serde_json::json!({
                "id": "chatcmpl-mock-slow",
                "object": "chat.completion.chunk",
                "model": "gpt-4o-slow",
                "choices": [{
                    "index": 0,
                    "delta": {},
                    "finish_reason": "stop",
                }],
                "usage": {
                    "prompt_tokens": 11,
                    "completion_tokens": 4,
                    "total_tokens": 15,
                },
            })
        );
        let chunks: Vec<Result<String, std::io::Error>> = vec![
            Ok(chunk(
                serde_json::json!({"role": "assistant", "content": "Hi "}),
                None,
            )),
            Ok(chunk(serde_json::json!({"content": "slow "}), None)),
            Ok(chunk(serde_json::json!({"content": "stream."}), None)),
            Ok(final_chunk),
            Ok("data: [DONE]\n\n".to_owned()),
        ];
        let stream =
            stream::iter(chunks).throttle(std::time::Duration::from_millis(chunk_delay_ms));
        (
            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
            Body::from_stream(stream),
        )
    });

    let app = axum::Router::new()
        .route("/v1/chat/completions", handler.clone())
        .route("/v1/chat/completions/stream", handler);

    listener
        .set_nonblocking(true)
        .expect("set_nonblocking on slow stream upstream");

    std::thread::spawn(move || {
        tokio::runtime::Runtime::new()
            .expect("create runtime")
            .block_on(async {
                let listener = tokio::net::TcpListener::from_std(listener).expect("from_std");
                axum::serve(listener, app).await.expect("serve");
            });
    });

    for _ in 0..50 {
        std::thread::sleep(std::time::Duration::from_millis(50));
        if std::net::TcpStream::connect(format!("127.0.0.1:{port}")).is_ok() {
            return port;
        }
    }
    panic!("slow stream upstream did not start");
}

/// Starts a mock upstream that responds to `POST /v1/chat/completions` (and
/// any other path, via the axum fallback) with a fixed status code, headers,
/// and JSON body. Used by error-propagation tests to pin how the gateway
/// treats specific upstream signals — e.g. a `503` body that must round-trip
/// to the client, or a `429` with `Retry-After` whose header must forward.
///
/// Returns `(port, attempts)`, where `attempts` is an `AtomicUsize` the
/// mock bumps once per request received. Tests that exercise retry loops
/// read it to verify the gateway actually re-hit the upstream the expected
/// number of times.
pub fn start_status_mock_upstream(
    status: u16,
    headers: Vec<(String, String)>,
    body: serde_json::Value,
) -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind status mock");
    let port = listener.local_addr().expect("local addr").port();

    let status_code =
        axum::http::StatusCode::from_u16(status).expect("status code in valid HTTP range");
    let header_pairs = Arc::new(headers);
    let body_bytes = Arc::new(serde_json::to_vec(&body).expect("serialize mock body"));
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    let make_handler = {
        let header_pairs = Arc::clone(&header_pairs);
        let body_bytes = Arc::clone(&body_bytes);
        let attempts = Arc::clone(&attempts);
        move || {
            let header_pairs = Arc::clone(&header_pairs);
            let body_bytes = Arc::clone(&body_bytes);
            let attempts = Arc::clone(&attempts);
            async move {
                attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let mut builder = axum::response::Response::builder()
                    .status(status_code)
                    .header(axum::http::header::CONTENT_TYPE, "application/json");
                for (name, value) in header_pairs.iter() {
                    builder = builder.header(name, value);
                }
                builder
                    .body(Body::from((*body_bytes).clone()))
                    .expect("build response")
            }
        }
    };

    let app = axum::Router::new()
        .route("/v1/chat/completions", post(make_handler.clone()))
        .fallback(post(make_handler));

    listener
        .set_nonblocking(true)
        .expect("set_nonblocking on status mock");

    std::thread::spawn(move || {
        tokio::runtime::Runtime::new()
            .expect("create runtime")
            .block_on(async {
                let listener = tokio::net::TcpListener::from_std(listener).expect("from_std");
                axum::serve(listener, app).await.expect("serve");
            });
    });

    for _ in 0..50 {
        std::thread::sleep(std::time::Duration::from_millis(50));
        if std::net::TcpStream::connect(format!("127.0.0.1:{port}")).is_ok() {
            return (port, attempts);
        }
    }
    panic!("status mock did not start");
}

/// Start a mock upstream that accepts a TCP connection, drains the HTTP
/// request head, and then sleeps `delay_ms` before replying with a
/// minimal `200 OK` JSON body. Used to drive the routing-entry
/// total-deadline timeout: a target that completes only after the
/// deadline gives the walker enough time to push earlier completed legs
/// into the shared `entries` buffer before the outer `tokio::time::timeout`
/// fires.
///
/// Like [`start_failing_stream_upstream`], this bypasses axum so the
/// sleep happens *between* parsing the request and writing the response,
/// not inside an async handler that axum might pre-schedule.
pub fn start_slow_mock_upstream(delay_ms: u64) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind slow mock");
    let port = listener.local_addr().expect("local addr").port();
    listener.set_nonblocking(false).expect("blocking listener");

    std::thread::spawn(move || {
        loop {
            let mut stream = match listener.accept() {
                Ok((s, _)) => s,
                Err(_) => return,
            };
            // Drain the request head so the client sees its write flush.
            let mut buf = [0u8; 4096];
            let mut accumulated = Vec::new();
            while accumulated.windows(4).all(|w| w != b"\r\n\r\n") {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => accumulated.extend_from_slice(&buf[..n]),
                }
                if accumulated.len() > 64 * 1024 {
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            let response = b"HTTP/1.1 200 OK\r\n\
                Content-Type: application/json\r\n\
                Content-Length: 13\r\n\
                Connection: close\r\n\
                \r\n\
                {\"ok\":true}\r\n";
            let _ = stream.write_all(response);
            drop(stream);
        }
    });

    // No readiness probe: the listener is already bound, so the kernel
    // queues incoming connects in the backlog until the server thread
    // reaches `accept()`. A naked `TcpStream::connect` probe here would
    // be accepted as a real request — drained to EOF, then blocked on
    // `sleep(delay_ms)` — making the first actual test request wait an
    // extra `delay_ms` for the only worker slot.
    port
}

/// Returns a port we briefly bound and then released — subsequent `connect`s
/// fail with ECONNREFUSED on loopback. Used as a deterministic "unreachable
/// upstream" sink for `SendError::Network` paths.
///
/// Some test runners can race the kernel into reusing the port; callers
/// should point a config at this port immediately and not hold it across
/// long sleeps.
pub fn unreachable_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind probe");
    let port = listener.local_addr().expect("local addr").port();
    drop(listener);
    port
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

/// Reads `NANOGATEWAY_POSTGRES_URL`, panicking if it's unset or empty.
/// Auth tests require Postgres — run `docker compose up postgres -d`
/// (or point `NANOGATEWAY_POSTGRES_URL` at any reachable Postgres) before
/// running them.
pub fn postgres_url() -> String {
    let url = std::env::var("NANOGATEWAY_POSTGRES_URL").unwrap_or_default();
    assert!(
        !url.is_empty(),
        "NANOGATEWAY_POSTGRES_URL must be set for auth e2e tests"
    );
    url
}

/// Reads `NANOGATEWAY_VALKEY_URL`, panicking with a helpful message if it's
/// unset or empty. Rate-limit e2e tests require Valkey — run
/// `docker compose up valkey -d` (or point the env var at any reachable
/// Valkey/Redis 7+ instance) before running them.
pub fn valkey_url() -> String {
    let url = std::env::var("NANOGATEWAY_VALKEY_URL").unwrap_or_default();
    assert!(
        !url.is_empty(),
        "NANOGATEWAY_VALKEY_URL must be set for rate-limit e2e tests \
         (e.g. `docker compose up valkey -d` then \
         NANOGATEWAY_VALKEY_URL=redis://localhost:6379)",
    );
    url
}

/// Connect to Valkey and run `FLUSHDB`. Called by each rate-limit test to
/// isolate from other runs and from earlier test cases — bucket keys would
/// otherwise persist across tests and produce surprising 429s.
///
/// Note: `FLUSHDB` only clears the *currently selected* logical database, so
/// pairing each test with its own DB via [`valkey_url_with_db`] keeps
/// concurrent tests from clobbering each other's state.
pub async fn flush_valkey(url: &str) {
    let client = redis::Client::open(url).expect("open redis client");
    let mut conn = client
        .get_multiplexed_async_connection()
        .await
        .expect("connect to valkey");
    let _: () = redis::cmd("FLUSHDB")
        .query_async(&mut conn)
        .await
        .expect("FLUSHDB");
}

/// Returns the configured Valkey URL with its logical-database number forced
/// to `db`. `cargo test` runs tests in parallel by default, and `FLUSHDB`
/// scoped to a shared database would have one test wipe another's seeded
/// state mid-run; assigning every rate-limit test its own DB number (0–15
/// are available by default on both Valkey and Redis) restores isolation.
///
/// Strips a trailing `/<digits>` from the env-supplied URL so callers can
/// pass `redis://host:6379`, `redis://host:6379/`, or `redis://host:6379/0`
/// interchangeably; in all three cases the result is `redis://host:6379/<db>`.
pub fn valkey_url_with_db(db: u8) -> String {
    let base = valkey_url();
    let trimmed = base.trim_end_matches(|c: char| c.is_ascii_digit());
    let trimmed = trimmed.trim_end_matches('/');
    format!("{trimmed}/{db}")
}

/// Auth-enabled gateway subprocess holding both the proxy port and the
/// admin port the binary discovered at startup. Like [`GatewayProcess`],
/// the child is killed on drop.
pub struct AuthGateway {
    child: Child,
    proxy_port: u16,
    admin_port: u16,
    admin_api_key: String,
    captured_stdout: Arc<Mutex<Vec<String>>>,
    captured_stderr: Arc<Mutex<Vec<String>>>,
}

impl AuthGateway {
    pub fn proxy_url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.proxy_port)
    }

    pub fn admin_url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.admin_port)
    }

    pub fn admin_api_key(&self) -> &str {
        &self.admin_api_key
    }

    /// Snapshot of the gateway subprocess's captured stdout/stderr lines
    /// so far. Mirrors [`GatewayProcess::captured_output`] — the
    /// background drainer threads append into the shared buffers, and
    /// callers (typically test failure paths) use this to dump
    /// diagnostic output that would otherwise be silently discarded.
    pub fn captured_output(&self) -> (Vec<String>, Vec<String>) {
        let stdout = self.captured_stdout.lock().unwrap().clone();
        let stderr = self.captured_stderr.lock().unwrap().clone();
        (stdout, stderr)
    }
}

impl Drop for AuthGateway {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Auth-enabled gateway subprocess started without `NANOGATEWAY_ADMIN_API_KEY`.
/// Both listeners bind — the admin listener serves only `/metrics`; the
/// `/v1/api_keys` routes are not mounted.
pub struct AuthGatewayNoAdminKey {
    child: Child,
    proxy_port: u16,
    admin_port: u16,
    /// Captured `admin /v1/api_keys routes disabled (...)` line. Tests
    /// assert this is `Some` to confirm the gateway took the disabled
    /// path explicitly rather than silently failing to mount the routes.
    admin_disabled_line: Option<String>,
}

impl AuthGatewayNoAdminKey {
    pub fn proxy_url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.proxy_port)
    }

    pub fn admin_url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.admin_port)
    }

    pub fn admin_disabled_line(&self) -> Option<&str> {
        self.admin_disabled_line.as_deref()
    }
}

impl Drop for AuthGatewayNoAdminKey {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Spawns the gateway with auth enabled, on OS-assigned ports for both the
/// proxy and the admin listener. Parses the two `proxy listening on ...` /
/// `admin API listening on ...` log lines emitted by `main.rs` to discover
/// the bound ports.
///
/// The caller supplies the proxy-side TOML config (which must enable auth
/// and point providers at whatever mock upstream the test uses). Postgres
/// URL and admin API key are wired through env vars.
pub fn start_auth_gateway(
    config_toml: &str,
    postgres_url: &str,
    admin_api_key: &str,
) -> AuthGateway {
    start_auth_gateway_with_env(config_toml, postgres_url, admin_api_key, &[])
}

/// Same as [`start_auth_gateway`] but forwards additional env vars onto
/// the gateway subprocess. Used by the SDK matrix harness so the
/// gateway-auth cell can drive *real* upstreams — the test still
/// provisions a gateway-issued bearer via `POST /v1/api_keys`, but the
/// gateway also needs the provider's own credential env (e.g.
/// `OPENAI_API_KEY`, `GOOGLE_APPLICATION_CREDENTIALS`, the AWS triple)
/// to authenticate on the upstream hop.
pub fn start_auth_gateway_with_env(
    config_toml: &str,
    postgres_url: &str,
    admin_api_key: &str,
    extra_env: &[(&str, &str)],
) -> AuthGateway {
    let config_file = write_config(config_toml);

    let mut cmd = nanogateway_bin();
    cmd.args([
        "--bind-address",
        "127.0.0.1:0",
        "--admin-bind-address",
        "127.0.0.1:0",
        "--config",
        config_file.path().to_str().expect("valid path"),
    ]);
    cmd.env("NANOGATEWAY_POSTGRES_URL", postgres_url);
    cmd.env("NANOGATEWAY_ADMIN_API_KEY", admin_api_key);
    cmd.env("RUST_LOG", "info");
    for (key, value) in extra_env {
        cmd.env(key, value);
    }
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    let mut child = cmd.spawn().expect("failed to spawn gateway");
    let stdout = child.stdout.take().expect("stdout");
    let stderr = child.stderr.take().expect("stderr");

    let captured_stdout: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_stderr: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    // Drain stderr into the shared buffer in a background thread so the
    // gateway doesn't block on log writes once stderr's pipe buffer
    // fills up. The buffer is what test failure paths dump.
    let stderr_buf = Arc::clone(&captured_stderr);
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            stderr_buf.lock().unwrap().push(line);
        }
    });

    // stdout is forked: a channel feeds the port-discovery loop below,
    // and the same lines are appended to the shared buffer for
    // post-mortem dumps. The drainer keeps running after the discovery
    // loop returns so stdout doesn't block when the pipe buffer fills.
    let reader = BufReader::new(stdout);
    let (line_tx, line_rx) = mpsc::channel::<String>();
    let stdout_buf = Arc::clone(&captured_stdout);
    std::thread::spawn(move || {
        for line in reader.lines().map_while(Result::ok) {
            stdout_buf.lock().unwrap().push(line.clone());
            // Receiver may be dropped once port discovery finishes —
            // that's expected; keep draining the pipe regardless.
            let _ = line_tx.send(line);
        }
    });

    let mut proxy_port = None;
    let mut admin_port = None;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while std::time::Instant::now() < deadline && (proxy_port.is_none() || admin_port.is_none()) {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        match line_rx.recv_timeout(remaining) {
            Ok(line) => {
                if let Some(rest) = line.split_once("proxy listening on ") {
                    proxy_port = parse_port_from_addr(rest.1);
                } else if let Some(rest) = line.split_once("admin API listening on ") {
                    admin_port = parse_port_from_addr(rest.1);
                }
            }
            Err(_) => break,
        }
    }

    let proxy_port = proxy_port.unwrap_or_else(|| {
        panic!(
            "gateway did not log proxy listening address\n\
             --- gateway stdout ---\n{}\n\
             --- gateway stderr ---\n{}",
            captured_stdout.lock().unwrap().join("\n"),
            captured_stderr.lock().unwrap().join("\n"),
        )
    });
    let admin_port = admin_port.unwrap_or_else(|| {
        panic!(
            "gateway did not log admin listening address\n\
             --- gateway stdout ---\n{}\n\
             --- gateway stderr ---\n{}",
            captured_stdout.lock().unwrap().join("\n"),
            captured_stderr.lock().unwrap().join("\n"),
        )
    });

    AuthGateway {
        child,
        proxy_port,
        admin_port,
        admin_api_key: admin_api_key.to_owned(),
        captured_stdout,
        captured_stderr,
    }
}

/// Spawns the gateway with `auth.required = true` but without
/// `NANOGATEWAY_ADMIN_API_KEY`. Both listeners bind. Captures the
/// "admin /v1/api_keys routes disabled" log line as positive evidence
/// that the gateway took the disabled-routes path on purpose.
pub fn start_auth_gateway_without_admin_key(
    config_toml: &str,
    postgres_url: &str,
) -> AuthGatewayNoAdminKey {
    let config_file = write_config(config_toml);

    let mut cmd = nanogateway_bin();
    cmd.args([
        "--bind-address",
        "127.0.0.1:0",
        "--admin-bind-address",
        "127.0.0.1:0",
        "--config",
        config_file.path().to_str().expect("valid path"),
    ]);
    cmd.env("NANOGATEWAY_POSTGRES_URL", postgres_url);
    cmd.env("RUST_LOG", "info");
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    let mut child = cmd.spawn().expect("failed to spawn gateway");
    let stdout = child.stdout.take().expect("stdout");
    let stderr = child.stderr.take().expect("stderr");

    // Drain stderr in a background thread so the gateway doesn't block on
    // log writes once stderr's pipe buffer fills up.
    std::thread::spawn(move || {
        let reader = BufReader::new(stderr);
        for _ in reader.lines() {}
    });

    let reader = BufReader::new(stdout);
    let (line_tx, line_rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        for line in reader.lines() {
            match line {
                Ok(l) => {
                    if line_tx.send(l).is_err() {
                        return;
                    }
                }
                Err(_) => return,
            }
        }
    });

    let mut proxy_port = None;
    let mut admin_port = None;
    let mut admin_disabled_line = None;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while std::time::Instant::now() < deadline
        && (proxy_port.is_none() || admin_port.is_none() || admin_disabled_line.is_none())
    {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        match line_rx.recv_timeout(remaining) {
            Ok(line) => {
                if let Some(rest) = line.split_once("proxy listening on ") {
                    proxy_port = parse_port_from_addr(rest.1);
                } else if let Some(rest) = line.split_once("admin API listening on ") {
                    admin_port = parse_port_from_addr(rest.1);
                } else if line.contains("admin /v1/api_keys routes disabled") {
                    admin_disabled_line = Some(line);
                }
            }
            Err(_) => break,
        }
    }

    let proxy_port = proxy_port.expect("gateway did not log proxy listening address");
    let admin_port = admin_port.expect("gateway did not log admin listening address");

    AuthGatewayNoAdminKey {
        child,
        proxy_port,
        admin_port,
        admin_disabled_line,
    }
}

/// Spawns the gateway with `auth.required = false` but with both
/// `NANOGATEWAY_POSTGRES_URL` and `NANOGATEWAY_ADMIN_API_KEY` set, so the
/// admin `/v1/api_keys` routes mount while the proxy stays open. Returns
/// an [`AuthGateway`] for symmetry with `start_auth_gateway` — the proxy
/// port is reachable without a Bearer, but the admin port behaves the
/// same as in the enforced case.
pub fn start_admin_only_gateway(
    config_toml: &str,
    postgres_url: &str,
    admin_api_key: &str,
) -> AuthGateway {
    start_auth_gateway(config_toml, postgres_url, admin_api_key)
}

fn parse_port_from_addr(addr: &str) -> Option<u16> {
    addr.trim().rsplit(':').next().and_then(|p| {
        // Strip any trailing non-digit characters that might come from log
        // timestamps or color codes.
        p.chars()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>()
            .parse()
            .ok()
    })
}

/// A single inbound request captured by [`start_capturing_genai_mock`].
///
/// `headers` is a `HashMap<String, String>` (not `HeaderMap`) so tests can
/// assert with plain string equality. Header names are lowercased to match
/// the HTTP convention. When a header appears more than once the values
/// are comma-joined per HTTP semantics.
///
/// `method` and `body` are captured but not currently asserted on by any
/// test — kept on the struct so the mock can grow into them later (e.g.
/// asserting request body shape, or distinguishing GET vs POST when a
/// future test exercises a non-POST route).
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct CapturedRequest {
    pub path: String,
    pub method: String,
    pub headers: HashMap<String, String>,
    pub body: serde_json::Value,
}

impl CapturedRequest {
    /// Returns the header value (already lowercased name lookup).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

/// Shared handle for inspecting requests after a CLI run completes.
pub type CapturedRequests = Arc<Mutex<Vec<CapturedRequest>>>;

/// Starts a mock upstream that returns canned realistic Anthropic Messages
/// and OpenAI Responses bodies, and also captures every inbound request
/// so the test can inspect what reached upstream.
///
/// Designed for the CLI mock tests in `claude_code.rs` and `codex_cli.rs`,
/// which need to verify both that the CLI's request shape (auth headers,
/// companion metadata headers) reaches upstream as expected AND that none
/// of the gateway-private headers (`Proxy-Authorization`, raw `sk-t0-…`
/// bearer in `Authorization`) leak through.
///
/// Routes covered:
///
/// - `POST /v1/messages` — Anthropic Messages, both non-streaming and SSE.
///   The Claude Code CLI uses streaming by default.
/// - `POST /v1/responses` — OpenAI Responses API (non-streaming and SSE).
///   The Codex CLI uses this with `stream=true`.
/// - `POST /v1/chat/completions` — fallback for any CLI variant that still
///   uses the Chat Completions wire format.
///
/// Captures the inbound `HeaderMap` + JSON body + path on each request, in
/// arrival order. Returns `(port, captures)` so callers can wait for the
/// CLI to exit, then drain `captures.lock().unwrap()` for assertions.
pub fn start_capturing_genai_mock() -> (u16, CapturedRequests) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind capturing mock");
    let port = listener.local_addr().expect("local addr").port();
    let captures: CapturedRequests = Arc::new(Mutex::new(Vec::new()));

    // Anthropic /v1/messages — either JSON or SSE depending on `stream`.
    let messages_captures = Arc::clone(&captures);
    let messages_handler = post(move |headers: HeaderMap, body: axum::body::Bytes| {
        let captures = Arc::clone(&messages_captures);
        async move {
            let parsed: serde_json::Value =
                serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
            captures.lock().unwrap().push(CapturedRequest {
                path: "/v1/messages".to_owned(),
                method: "POST".to_owned(),
                headers: header_map_to_plain(&headers),
                body: parsed.clone(),
            });

            let model = parsed
                .get("model")
                .and_then(|v| v.as_str())
                .unwrap_or("claude-3-5-sonnet-mock")
                .to_owned();
            let stream_requested = parsed
                .get("stream")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            if !stream_requested {
                return Json(serde_json::json!({
                    "id": "msg_capture-001",
                    "type": "message",
                    "role": "assistant",
                    "model": model,
                    "content": [{"type": "text", "text": "Hello from the capturing mock."}],
                    "stop_reason": "end_turn",
                    "usage": {"input_tokens": 12, "output_tokens": 6},
                }))
                .into_response();
            }

            // Anthropic SSE: full message-block lifecycle. Claude Code in
            // `-p` mode reads this stream and prints the assembled text.
            let chunks: Vec<Result<String, std::io::Error>> = vec![
                Ok(format!(
                    "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_capture-stream\",\"role\":\"assistant\",\"model\":\"{model}\",\"usage\":{{\"input_tokens\":12,\"output_tokens\":0}}}}}}\n\n",
                )),
                Ok("event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n".to_owned()),
                Ok("event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello\"}}\n\n".to_owned()),
                Ok("event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\" from the capturing mock.\"}}\n\n".to_owned()),
                Ok("event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n".to_owned()),
                Ok("event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":6}}\n\n".to_owned()),
                Ok("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_owned()),
            ];
            (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                Body::from_stream(stream::iter(chunks)),
            )
                .into_response()
        }
    });

    // OpenAI /v1/responses — either JSON or SSE depending on `stream`. The
    // Codex CLI streams by default.
    let responses_captures = Arc::clone(&captures);
    let responses_handler = post(move |headers: HeaderMap, body: axum::body::Bytes| {
        let captures = Arc::clone(&responses_captures);
        async move {
            let parsed: serde_json::Value =
                serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
            captures.lock().unwrap().push(CapturedRequest {
                path: "/v1/responses".to_owned(),
                method: "POST".to_owned(),
                headers: header_map_to_plain(&headers),
                body: parsed.clone(),
            });

            let model = parsed
                .get("model")
                .and_then(|v| v.as_str())
                .unwrap_or("gpt-5-mock")
                .to_owned();
            let stream_requested = parsed
                .get("stream")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            if !stream_requested {
                return Json(serde_json::json!({
                    "id": "resp_capture-001",
                    "object": "response",
                    "created_at": 1_700_000_000,
                    "model": model,
                    "status": "completed",
                    "output": [{
                        "type": "message",
                        "id": "msg_capture-001",
                        "role": "assistant",
                        "status": "completed",
                        "content": [{
                            "type": "output_text",
                            "text": "Hello from the capturing mock.",
                            "annotations": [],
                        }],
                    }],
                    "usage": {
                        "input_tokens": 11,
                        "output_tokens": 9,
                        "input_tokens_details": {"cached_tokens": 0},
                        "output_tokens_details": {"reasoning_tokens": 0},
                        "total_tokens": 20,
                    },
                }))
                .into_response();
            }

            // OpenAI Responses streaming: emit a minimal lifecycle that
            // produces an assembled output text. Codex reads the
            // `response.completed` event with the final `response` object.
            let response_body = serde_json::json!({
                "id": "resp_capture-stream",
                "object": "response",
                "created_at": 1_700_000_000,
                "model": model,
                "status": "completed",
                "output": [{
                    "type": "message",
                    "id": "msg_capture-stream",
                    "role": "assistant",
                    "status": "completed",
                    "content": [{
                        "type": "output_text",
                        "text": "Hello from the capturing mock.",
                        "annotations": [],
                    }],
                }],
                "usage": {
                    "input_tokens": 11,
                    "output_tokens": 9,
                    "input_tokens_details": {"cached_tokens": 0},
                    "output_tokens_details": {"reasoning_tokens": 0},
                    "total_tokens": 20,
                },
            });
            let chunks: Vec<Result<String, std::io::Error>> = vec![
                Ok(format!(
                    "event: response.created\ndata: {{\"type\":\"response.created\",\"response\":{response_body}}}\n\n"
                )),
                Ok(format!(
                    "event: response.completed\ndata: {{\"type\":\"response.completed\",\"response\":{response_body}}}\n\n"
                )),
            ];
            (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                Body::from_stream(stream::iter(chunks)),
            )
                .into_response()
        }
    });

    let chat_captures = Arc::clone(&captures);
    let chat_handler = post(move |headers: HeaderMap, body: axum::body::Bytes| {
        let captures = Arc::clone(&chat_captures);
        async move {
            let parsed: serde_json::Value =
                serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
            captures.lock().unwrap().push(CapturedRequest {
                path: "/v1/chat/completions".to_owned(),
                method: "POST".to_owned(),
                headers: header_map_to_plain(&headers),
                body: parsed.clone(),
            });
            let model = parsed
                .get("model")
                .and_then(|v| v.as_str())
                .unwrap_or("gpt-4o-mini-mock")
                .to_owned();
            Json(serde_json::json!({
                "id": "chatcmpl-capture-001",
                "object": "chat.completion",
                "created": 1_700_000_000,
                "model": model,
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": "Hello from the capturing mock."},
                    "finish_reason": "stop",
                }],
                "usage": {"prompt_tokens": 11, "completion_tokens": 7, "total_tokens": 18},
            }))
            .into_response()
        }
    });

    let app = axum::Router::new()
        .route("/v1/messages", messages_handler)
        .route("/v1/responses", responses_handler)
        .route("/v1/chat/completions", chat_handler);

    listener
        .set_nonblocking(true)
        .expect("set_nonblocking on capturing mock");
    std::thread::spawn(move || {
        tokio::runtime::Runtime::new()
            .expect("create runtime")
            .block_on(async {
                let listener = tokio::net::TcpListener::from_std(listener).expect("from_std");
                axum::serve(listener, app).await.expect("serve");
            });
    });

    for _ in 0..50 {
        std::thread::sleep(std::time::Duration::from_millis(50));
        if std::net::TcpStream::connect(format!("127.0.0.1:{port}")).is_ok() {
            return (port, captures);
        }
    }
    panic!("capturing mock did not start");
}

/// Convert an axum `HeaderMap` into a lowercase-keyed `HashMap<String, String>`
/// with multi-value headers joined by `, ` (HTTP semantics).
fn header_map_to_plain(headers: &HeaderMap) -> HashMap<String, String> {
    let mut out: HashMap<String, String> = HashMap::new();
    for (name, value) in headers.iter() {
        let key = name.as_str().to_ascii_lowercase();
        let val = value.to_str().unwrap_or("").to_owned();
        out.entry(key)
            .and_modify(|existing| {
                existing.push_str(", ");
                existing.push_str(&val);
            })
            .or_insert(val);
    }
    out
}
