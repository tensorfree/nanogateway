//! End-to-end demo for the dynamic-plugin loader: the gateway loads
//! `libnanogateway_plugin_dyn_example.{dylib,so,dll}` at startup and
//! verifies the loaded plugin injects the expected header into the
//! outbound request.

use std::path::PathBuf;

use super::helpers::{http_client, start_gateway, start_mock_upstream, write_config};

/// Locate the cdylib that's built alongside this test by walking up from
/// the package dir to the workspace's `target/debug/`. Returns `None`
/// when the dylib hasn't been built yet — caller skips the test in that
/// case so `cargo test -p nanogateway --features e2e_tests` works even
/// when `cargo build -p nanogateway-plugin-dyn-example` hasn't run.
fn locate_dyn_plugin() -> Option<PathBuf> {
    let (prefix, extension) = if cfg!(target_os = "windows") {
        ("", "dll")
    } else if cfg!(target_os = "macos") {
        ("lib", "dylib")
    } else {
        ("lib", "so")
    };
    let file = format!("{prefix}nanogateway_plugin_dyn_example.{extension}");

    // Tests run with CWD = crate dir (crates/nanogateway/); target lives
    // at ../target/debug/ relative to that.
    let candidates = [
        PathBuf::from("../target/debug").join(&file),
        PathBuf::from("target/debug").join(&file),
    ];
    candidates.into_iter().find(|p| p.exists())
}

#[tokio::test]
async fn dyn_plugin_injects_header_into_upstream_request() {
    let Some(dylib_path) = locate_dyn_plugin() else {
        tracing::info!(
            "skipping: nanogateway-plugin-dyn-example cdylib not found. \
             run `cargo build -p nanogateway-plugin-dyn-example` first."
        );
        return;
    };
    let dylib_str = dylib_path.to_string_lossy().into_owned();

    let mock_port = start_mock_upstream();
    let toml_src = format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false

        [plugins.dyn]
        path = "{dylib_str}"
        "#
    );
    let cfg = write_config(&toml_src);
    let gw = start_gateway(Some(cfg.path()), vec![]);
    let client = http_client();

    // The mock /mock/headers endpoint reflects every request header
    // back as JSON. If the dynamic plugin worked, the response payload
    // will contain `x-demo-dyn-plugin: hello-from-cdylib`.
    let resp = client
        .get(gw.url("/mock/headers"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200, "request must pass through to upstream");
    let body: serde_json::Value = resp.json().await.expect("json body");

    let injected = body
        .get("x-demo-dyn-plugin")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    assert_eq!(
        injected, "hello-from-cdylib",
        "dynamic plugin should have injected the header (got body: {body:?})"
    );
}
