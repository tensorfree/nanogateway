//! End-to-end demo for the WASM plugin loader: gateway loads a
//! pre-built `.wasm` module that injects a header; mock upstream
//! echoes headers back so the test can verify the injection happened.

use std::path::PathBuf;

use super::helpers::{http_client, start_gateway, start_mock_upstream, write_config};

/// Locate the pre-built WASM module. The example is excluded from the
/// main workspace (it builds for `wasm32-unknown-unknown` only), so the
/// `.wasm` lands in the example crate's own `target/`. Returns `None`
/// when it hasn't been built — the test then skips with instructions.
fn locate_wasm_plugin() -> Option<PathBuf> {
    let file = "nanogateway_plugin_wasm_example.wasm";
    let candidates = [
        PathBuf::from("../nanogateway-plugin-wasm-example/target/wasm32-unknown-unknown/debug")
            .join(file),
        PathBuf::from("nanogateway-plugin-wasm-example/target/wasm32-unknown-unknown/debug")
            .join(file),
    ];
    candidates.into_iter().find(|p| p.exists())
}

#[tokio::test]
async fn wasm_plugin_injects_header_into_upstream_request() {
    let Some(wasm_path) = locate_wasm_plugin() else {
        tracing::info!(
            "skipping: nanogateway-plugin-wasm-example.wasm not found. \
             run `cargo build --target wasm32-unknown-unknown -p nanogateway-plugin-wasm-example` first."
        );
        return;
    };
    let wasm_str = wasm_path.to_string_lossy().into_owned();

    let mock_port = start_mock_upstream();
    let toml_src = format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false

        [plugins.wasm]
        path = "{wasm_str}"
        "#
    );
    let cfg = write_config(&toml_src);
    let gw = start_gateway(Some(cfg.path()), vec![]);
    let client = http_client();

    let resp = client
        .get(gw.url("/mock/headers"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200, "request must pass through to upstream");
    let body: serde_json::Value = resp.json().await.expect("json body");

    let injected = body
        .get("x-demo-wasm-plugin")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    assert_eq!(
        injected, "hello-from-wasm",
        "WASM plugin should have injected the header (got body: {body:?})"
    );
}
