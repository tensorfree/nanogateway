//! End-to-end test for the committed `crates/examples/custom-provider` config.
//!
//! Boots a trivial OpenAI-compatible upstream on the fixed port the example
//! config points at (`localhost:5000`), starts the gateway with that exact
//! config file (so the shipped example is what's exercised, not a copy), and
//! verifies a chat completion round-trips through both dispatch surfaces.

use std::net::TcpListener;
use std::path::PathBuf;

use axum::Json;
use axum::routing::post;

use crate::helpers::start_gateway;

/// Fixed upstream port the example config hardcodes (`localhost:5000`).
const UPSTREAM_PORT: u16 = 5000;

/// Absolute path to the committed example config. Anchored at
/// `CARGO_MANIFEST_DIR` (`crates/nanogateway`) and walked up one level to the
/// workspace root (`crates/`), so the test drives the real file under
/// `crates/examples/` and fails if the example is moved or deleted. Keeping the
/// example inside the workspace also means it ships in the test container,
/// whose Docker build context is `crates/`.
fn example_config_path() -> PathBuf {
    PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../examples/custom-provider/config.toml"
    ))
}

/// Starts the trivial OpenAI-compatible upstream the example config points at.
///
/// Unlike the OS-assigned mock servers in `helpers.rs`, this binds the fixed
/// `localhost:5000` baked into the example config, so only one instance can
/// exist at a time — the single test below owns it. The server answers
/// `POST /v1/chat/completions` with a canned OpenAI chat-completion body.
fn start_example_upstream() {
    let listener = TcpListener::bind(("127.0.0.1", UPSTREAM_PORT)).expect(
        "bind 127.0.0.1:5000 for the example upstream \
         (is another process already using port 5000?)",
    );

    let chat_handler = post(|Json(body): Json<serde_json::Value>| async move {
        let model = body
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or("example-model")
            .to_owned();
        // Mirror the OpenAI Chat Completions shape closely enough that the
        // gateway's response parser populates model / finish reason / usage.
        Json(serde_json::json!({
            "id": "chatcmpl-example-001",
            "object": "chat.completion",
            "created": 1_700_000_000,
            "model": model,
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "Hi from the example upstream."},
                "finish_reason": "stop",
            }],
            "usage": {"prompt_tokens": 9, "completion_tokens": 7, "total_tokens": 16},
        }))
    });

    let app = axum::Router::new().route("/v1/chat/completions", chat_handler);

    listener
        .set_nonblocking(true)
        .expect("set_nonblocking on example upstream");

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
        if std::net::TcpStream::connect(("127.0.0.1", UPSTREAM_PORT)).is_ok() {
            return;
        }
    }
    panic!("example upstream did not start on port {UPSTREAM_PORT}");
}

/// Runs the `crates/examples/custom-provider` config against a trivial upstream and
/// confirms the custom provider's OpenAI chat-completions special route is
/// reachable through both the proxy surface (`/v1/proxy/local/...`) and the
/// gateway surface (`/v1/gateway/openai/...`).
#[tokio::test]
async fn test_custom_provider_example_routes_chat_completions() {
    start_example_upstream();
    let config = example_config_path();
    let gw = start_gateway(Some(&config), vec![]);

    // Gateway surface: the provider is selected by the `local::` model prefix,
    // and the gateway rewrites the body's model to `example-model` before
    // forwarding to the provider's configured `openai_v1_chat_completions`
    // route at `localhost:5000/v1/chat/completions`.
    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/gateway/openai/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "local::example-model",
            "messages": [{"role": "user", "content": "hi"}],
        }))
        .send()
        .await
        .expect("gateway-surface request failed");
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse gateway-surface body");
    assert_eq!(
        body["choices"][0]["message"]["content"], "Hi from the example upstream.",
        "gateway surface did not reach the example upstream: {body}",
    );

    // Proxy surface: the provider is chosen by the URL and the request is
    // passed through unchanged to the same upstream route.
    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/proxy/local/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "example-model",
            "messages": [{"role": "user", "content": "hi"}],
        }))
        .send()
        .await
        .expect("proxy-surface request failed");
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse proxy-surface body");
    assert_eq!(
        body["choices"][0]["message"]["content"], "Hi from the example upstream.",
        "proxy surface did not reach the example upstream: {body}",
    );
}
