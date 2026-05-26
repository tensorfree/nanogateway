//! Stress tests for large request bodies and long-context payloads.
//!
//! Tracks issue #304. Verifies the gateway forwards >1 MiB request bodies
//! to the upstream without truncation.
//!
//! Uses an in-process axum mock that accepts raw bytes (no JSON parsing)
//! and reports the received byte count back to the client. This keeps
//! tests off real provider APIs and avoids JSON-extractor body-size caps
//! on the mock side, so any truncation observed is the gateway's.

use std::io::Write;
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Json;
use axum::body::Bytes;
use axum::extract::DefaultBodyLimit;
use axum::routing::post;
use serde_json::json;

use crate::helpers::{http_client, start_gateway};

/// Starts a mock upstream whose `/v1/chat/completions` accepts a request body
/// of any size, records the byte count, and replies with a tiny JSON body
/// echoing the count. `DefaultBodyLimit::disable()` removes axum's 2 MiB
/// extractor cap so we never reject the gateway's forward.
///
/// Returns `(port, received_bytes_counter)`. The counter is set to the byte
/// count of the most recent request so tests can assert end-to-end size
/// fidelity.
fn start_size_echo_upstream() -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind size-echo mock");
    let port = listener.local_addr().expect("local addr").port();
    let received = Arc::new(AtomicUsize::new(0));

    let received_for_handler = Arc::clone(&received);
    let app = axum::Router::new()
        .route(
            "/v1/chat/completions",
            post(move |body: Bytes| {
                let counter = Arc::clone(&received_for_handler);
                async move {
                    let size = body.len();
                    counter.store(size, Ordering::SeqCst);
                    Json(json!({
                        "id": "chatcmpl-size-echo",
                        "object": "chat.completion",
                        "model": "size-echo",
                        "choices": [{
                            "index": 0,
                            "message": {
                                "role": "assistant",
                                "content": format!("received {size} bytes"),
                            },
                            "finish_reason": "stop",
                        }],
                        "usage": {
                            "prompt_tokens": 0,
                            "completion_tokens": 0,
                            "total_tokens": 0,
                        },
                    }))
                }
            }),
        )
        .layer(DefaultBodyLimit::disable());

    listener
        .set_nonblocking(true)
        .expect("set_nonblocking on size-echo listener");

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
            return (port, received);
        }
    }
    panic!("size-echo upstream did not start");
}

/// Builds a TOML config that points a single provider at `port` over plain
/// HTTP. The proxy route `/v1/proxy/sizemock/v1/chat/completions` forwards
/// directly to the mock without any routing-entry indirection.
fn write_sizemock_config(port: u16) -> tempfile::NamedTempFile {
    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        format!(
            r#"
            [providers.sizemock]
            hostname = "127.0.0.1:{port}"
            use_tls = false
            special_routes = [
                {{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }},
            ]
            "#
        )
        .as_bytes(),
    )
    .expect("write temp file");
    tmp
}

/// Builds an OpenAI-shaped chat-completions request whose `messages[0].content`
/// is a single string padded to `target_body_bytes`. Returns `(body_bytes, body_string)`
/// — the byte count is the exact serialized JSON size so the upstream's
/// byte counter can be compared exactly.
fn build_padded_chat_body(target_body_bytes: usize) -> (usize, String) {
    let envelope = json!({
        "model": "size-echo",
        "messages": [{"role": "user", "content": ""}],
    });
    let baseline = serde_json::to_string(&envelope).expect("serialize envelope");
    let pad_len = target_body_bytes.saturating_sub(baseline.len());
    let padded_content = "x".repeat(pad_len);
    let body_value = json!({
        "model": "size-echo",
        "messages": [{"role": "user", "content": padded_content}],
    });
    let body_string = serde_json::to_string(&body_value).expect("serialize padded");
    (body_string.len(), body_string)
}

/// Smallest test that satisfies the issue's >1 MiB requirement: a single 2 MiB
/// request body must reach the upstream byte-for-byte through the gateway.
#[tokio::test]
async fn test_request_body_2mib_passes_through_without_truncation() {
    let (port, received) = start_size_echo_upstream();
    let cfg = write_sizemock_config(port);
    let gw = start_gateway(Some(cfg.path()), vec![]);

    let (expected_len, body) = build_padded_chat_body(2 * 1024 * 1024);
    let resp = http_client()
        .post(gw.url("/v1/proxy/sizemock/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(body)
        .send()
        .await
        .expect("request failed");

    assert_eq!(
        resp.status(),
        200,
        "gateway returned non-200 for 2 MiB body"
    );
    let observed = received.load(Ordering::SeqCst);
    assert_eq!(
        observed, expected_len,
        "upstream received {observed} bytes; expected {expected_len} (truncation in gateway forward)",
    );
}

/// Same shape as the 2 MiB test but at 8 MiB — well above any default
/// hyper/axum chunk size, so a bug in chunked-body forwarding shows up here
/// and not at 2 MiB.
#[tokio::test]
async fn test_request_body_8mib_passes_through_without_truncation() {
    let (port, received) = start_size_echo_upstream();
    let cfg = write_sizemock_config(port);
    let gw = start_gateway(Some(cfg.path()), vec![]);

    let (expected_len, body) = build_padded_chat_body(8 * 1024 * 1024);
    let resp = http_client()
        .post(gw.url("/v1/proxy/sizemock/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(body)
        .send()
        .await
        .expect("request failed");

    assert_eq!(
        resp.status(),
        200,
        "gateway returned non-200 for 8 MiB body"
    );
    let observed = received.load(Ordering::SeqCst);
    assert_eq!(
        observed, expected_len,
        "upstream received {observed} bytes; expected {expected_len} (truncation in gateway forward)",
    );
}

/// Long-context shape: ~150 distinct OpenAI-style messages totaling ~1.5 MiB
/// of text. Approximates a 400k-token conversation at ~4 bytes per token.
/// Verifies the gateway doesn't truncate the messages array or any individual
/// message — both are common failure modes for naive parse-then-reserialize
/// body handling.
#[tokio::test]
async fn test_long_context_messages_pass_through_without_truncation() {
    let (port, received) = start_size_echo_upstream();
    let cfg = write_sizemock_config(port);
    let gw = start_gateway(Some(cfg.path()), vec![]);

    const MESSAGE_COUNT: usize = 150;
    const PER_MESSAGE_BYTES: usize = 10_000;
    let messages: Vec<_> = (0..MESSAGE_COUNT)
        .map(|i| {
            let role = if i % 2 == 0 { "user" } else { "assistant" };
            json!({
                "role": role,
                "content": "y".repeat(PER_MESSAGE_BYTES),
            })
        })
        .collect();
    let body_value = json!({
        "model": "size-echo",
        "messages": messages,
    });
    let body = serde_json::to_string(&body_value).expect("serialize long context");
    let expected_len = body.len();
    assert!(
        expected_len > 1024 * 1024,
        "test scaffold should produce >1 MiB; got {expected_len} bytes",
    );

    let resp = http_client()
        .post(gw.url("/v1/proxy/sizemock/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(body)
        .send()
        .await
        .expect("request failed");

    assert_eq!(
        resp.status(),
        200,
        "gateway returned non-200 for long-context body",
    );
    let observed = received.load(Ordering::SeqCst);
    assert_eq!(
        observed, expected_len,
        "upstream received {observed} bytes; expected {expected_len} (truncation in gateway forward of {MESSAGE_COUNT}-message conversation)",
    );
}
