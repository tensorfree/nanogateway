//! End-to-end demo for the VCR plugin: record a cassette to local
//! file storage, then replay it on the next request.
//!
//! Runs entirely in-process against the mock upstream from
//! [`crate::helpers::start_mock_upstream`]. Requires no Redis, no R2 —
//! just a tempdir under which cassettes are written by the gateway in
//! record mode and read back in replay mode.

use std::time::Duration;

use super::helpers::{http_client, start_gateway, start_mock_upstream, write_config};

#[tokio::test]
async fn vcr_record_then_replay_round_trip() {
    let mock_port = start_mock_upstream();
    let cassette_dir = tempfile::tempdir().expect("tempdir");
    let cassette_root = cassette_dir.path().to_string_lossy().into_owned();

    let toml_src = format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false

        [plugins.vcr]
        on_replay_miss = "error_502"

        [plugins.vcr.store]
        type = "file_system"
        root = "{cassette_root}"
        "#
    );
    let cfg = write_config(&toml_src);
    // Local-dev style: enable recording on this gateway. CI gateways
    // omit this env var and any record-mode request gets 403.
    let gw = start_gateway(
        Some(cfg.path()),
        vec![("NANOGATEWAY_VCR_ALLOW_RECORD", "true")],
    );
    let client = http_client();

    // ---- Step 1: RECORD ----
    // The mock /mock/echo handler echoes query args back as JSON.
    // First request runs in record mode: gateway forwards upstream and
    // writes a cassette to disk.
    let record_url = gw.url("/mock/echo?greeting=hello");
    let record_resp = client
        .get(&record_url)
        .header("X-Nanogateway-VCR-Run-Id", "vcr_demo/1")
        .header("X-Nanogateway-VCR-Cassette", "welcome")
        .header("X-Nanogateway-VCR-Mode", "record")
        .send()
        .await
        .expect("record request");
    assert_eq!(record_resp.status(), 200, "record path must hit upstream");
    let recorded_body: serde_json::Value = record_resp.json().await.expect("record body json");
    assert_eq!(
        recorded_body["args"]["greeting"], "hello",
        "mock should echo the query arg"
    );

    // Cassette write happens on a spawned `on_response_end` task; give
    // it a beat to flush to disk before we try to replay.
    for _ in 0..40 {
        let expected_path = cassette_dir.path().join("default/vcr_demo/1/welcome.json");
        if expected_path.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let expected_path = cassette_dir.path().join("default/vcr_demo/1/welcome.json");
    assert!(
        expected_path.exists(),
        "cassette file must be written to {expected_path:?}"
    );

    // ---- Step 2: REPLAY ----
    // Second request hits the same path with mode=replay; the gateway
    // looks up the cassette and synthesises a response without
    // contacting the mock. We verify the response body matches what was
    // recorded.
    let replay_resp = client
        .get(&record_url)
        .header("X-Nanogateway-VCR-Run-Id", "vcr_demo/1")
        .header("X-Nanogateway-VCR-Cassette", "welcome")
        .header("X-Nanogateway-VCR-Mode", "replay")
        .send()
        .await
        .expect("replay request");

    assert_eq!(
        replay_resp.status(),
        200,
        "replay must return the recorded 200"
    );
    let vcr_status = replay_resp
        .headers()
        .get("x-nanogateway-vcr-status")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    assert_eq!(
        vcr_status, "hit",
        "replay must surface a `hit` VCR-status header"
    );
    let replay_body: serde_json::Value = replay_resp.json().await.expect("replay body json");
    assert_eq!(
        replay_body, recorded_body,
        "replayed body must match what was recorded"
    );
}

#[tokio::test]
async fn vcr_replay_miss_in_strict_mode_returns_502() {
    let mock_port = start_mock_upstream();
    let cassette_dir = tempfile::tempdir().expect("tempdir");
    let cassette_root = cassette_dir.path().to_string_lossy().into_owned();

    let toml_src = format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false

        [plugins.vcr]
        on_replay_miss = "error_502"

        [plugins.vcr.store]
        type = "file_system"
        root = "{cassette_root}"
        "#
    );
    let cfg = write_config(&toml_src);
    // No NANOGATEWAY_VCR_ALLOW_RECORD: this is the CI-style gateway.
    let gw = start_gateway(Some(cfg.path()), vec![]);
    let client = http_client();

    let resp = client
        .get(gw.url("/mock/echo"))
        .header("X-Nanogateway-VCR-Run-Id", "missing/1")
        .header("X-Nanogateway-VCR-Cassette", "nope")
        // mode header omitted → defaults to replay since run-id is set
        .send()
        .await
        .expect("replay-miss request");

    assert_eq!(
        resp.status(),
        502,
        "missing cassette in replay-only mode must hard-fail with 502"
    );
    let body = resp.text().await.expect("body");
    assert!(
        body.contains("Cassette") && body.contains("not found"),
        "error body should describe the miss: {body}"
    );
}

#[tokio::test]
async fn vcr_drift_detection_returns_502() {
    let mock_port = start_mock_upstream();
    let cassette_dir = tempfile::tempdir().expect("tempdir");
    let cassette_root = cassette_dir.path().to_string_lossy().into_owned();

    let toml_src = format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false

        [plugins.vcr]

        [plugins.vcr.store]
        type = "file_system"
        root = "{cassette_root}"
        "#
    );
    let cfg = write_config(&toml_src);
    let gw = start_gateway(
        Some(cfg.path()),
        vec![("NANOGATEWAY_VCR_ALLOW_RECORD", "true")],
    );
    let client = http_client();

    // Record with one path/query.
    let _ = client
        .get(gw.url("/mock/echo?seed=alpha"))
        .header("X-Nanogateway-VCR-Run-Id", "drift/1")
        .header("X-Nanogateway-VCR-Cassette", "case")
        .header("X-Nanogateway-VCR-Mode", "record")
        .send()
        .await
        .expect("record request");

    for _ in 0..40 {
        let expected_path = cassette_dir.path().join("default/drift/1/case.json");
        if expected_path.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // Replay with a DIFFERENT path → request hash differs → drift error.
    let resp = client
        .get(gw.url("/mock/echo?seed=BETA"))
        .header("X-Nanogateway-VCR-Run-Id", "drift/1")
        .header("X-Nanogateway-VCR-Cassette", "case")
        .header("X-Nanogateway-VCR-Mode", "replay")
        .send()
        .await
        .expect("drift replay");

    assert_eq!(resp.status(), 502, "drift must hard-fail");
    let status_header = resp
        .headers()
        .get("x-nanogateway-vcr-status")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert_eq!(status_header, "drift", "drift header must surface");
}

#[tokio::test]
async fn vcr_record_without_env_flag_returns_403() {
    // Gateway with NO NANOGATEWAY_VCR_ALLOW_RECORD set. Caller asks
    // for record-mode. Must hard-fail 403 — the "CI never writes"
    // contract is enforced at the gateway, independent of any TOML
    // config or BlobStore credentials.
    let mock_port = start_mock_upstream();
    let cassette_dir = tempfile::tempdir().expect("tempdir");
    let cassette_root = cassette_dir.path().to_string_lossy().into_owned();
    let toml_src = format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false

        [plugins.vcr]
        [plugins.vcr.store]
        type = "file_system"
        root = "{cassette_root}"
        "#
    );
    let cfg = write_config(&toml_src);
    let gw = start_gateway(Some(cfg.path()), vec![]);
    let client = http_client();

    let resp = client
        .get(gw.url("/mock/echo"))
        .header("X-Nanogateway-VCR-Run-Id", "ci/1")
        .header("X-Nanogateway-VCR-Cassette", "any")
        .header("X-Nanogateway-VCR-Mode", "record")
        .send()
        .await
        .expect("record request");
    assert_eq!(resp.status(), 403, "CI gateway must refuse record-mode");
    let body = resp.text().await.expect("body");
    assert!(
        body.contains("NANOGATEWAY_VCR_ALLOW_RECORD"),
        "error must point at the env var: {body}"
    );
}

#[tokio::test]
async fn vcr_record_without_label_returns_400() {
    // record requires X-Nanogateway-VCR-Cassette to be set explicitly.
    // No label = 400 (auto-naming is disabled to keep cassettes
    // deletable).
    let mock_port = start_mock_upstream();
    let cassette_dir = tempfile::tempdir().expect("tempdir");
    let cassette_root = cassette_dir.path().to_string_lossy().into_owned();
    let toml_src = format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false

        [plugins.vcr]
        [plugins.vcr.store]
        type = "file_system"
        root = "{cassette_root}"
        "#
    );
    let cfg = write_config(&toml_src);
    let gw = start_gateway(
        Some(cfg.path()),
        vec![("NANOGATEWAY_VCR_ALLOW_RECORD", "true")],
    );
    let client = http_client();

    let resp = client
        .get(gw.url("/mock/echo"))
        .header("X-Nanogateway-VCR-Run-Id", "dev/1")
        .header("X-Nanogateway-VCR-Mode", "record")
        // X-Nanogateway-VCR-Cassette deliberately omitted
        .send()
        .await
        .expect("record-no-label request");
    assert_eq!(resp.status(), 400);
    let body = resp.text().await.expect("body");
    assert!(
        body.contains("VCR-Cassette"),
        "error must name the header: {body}"
    );
}

#[tokio::test]
async fn vcr_record_then_record_again_returns_409() {
    // Second record at the same key (without re_record) must fail 409.
    // The dev should either delete the old cassette or use re_record.
    let mock_port = start_mock_upstream();
    let cassette_dir = tempfile::tempdir().expect("tempdir");
    let cassette_root = cassette_dir.path().to_string_lossy().into_owned();
    let toml_src = format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false

        [plugins.vcr]
        [plugins.vcr.store]
        type = "file_system"
        root = "{cassette_root}"
        "#
    );
    let cfg = write_config(&toml_src);
    let gw = start_gateway(
        Some(cfg.path()),
        vec![("NANOGATEWAY_VCR_ALLOW_RECORD", "true")],
    );
    let client = http_client();

    // First record: 200, writes cassette.
    let first = client
        .get(gw.url("/mock/echo"))
        .header("X-Nanogateway-VCR-Run-Id", "dev/1")
        .header("X-Nanogateway-VCR-Cassette", "first")
        .header("X-Nanogateway-VCR-Mode", "record")
        .send()
        .await
        .expect("first record");
    assert_eq!(first.status(), 200);

    // Wait for the write to land (on_response_end is async).
    for _ in 0..40 {
        let p = cassette_dir.path().join("default/dev/1/first.json");
        if p.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }

    // Second record at same key: must 409.
    let second = client
        .get(gw.url("/mock/echo"))
        .header("X-Nanogateway-VCR-Run-Id", "dev/1")
        .header("X-Nanogateway-VCR-Cassette", "first")
        .header("X-Nanogateway-VCR-Mode", "record")
        .send()
        .await
        .expect("second record");
    assert_eq!(second.status(), 409, "duplicate record must conflict");
    let body = second.text().await.expect("body");
    assert!(
        body.contains("re_record") && body.contains("already exists"),
        "conflict body must hint at the resolution: {body}"
    );

    // Same request with mode=re_record: 200, overwrites cassette.
    let overwrite = client
        .get(gw.url("/mock/echo"))
        .header("X-Nanogateway-VCR-Run-Id", "dev/1")
        .header("X-Nanogateway-VCR-Cassette", "first")
        .header("X-Nanogateway-VCR-Mode", "re_record")
        .send()
        .await
        .expect("re_record request");
    assert_eq!(overwrite.status(), 200, "re_record must succeed");
}
