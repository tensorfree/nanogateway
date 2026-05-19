#![expect(
    clippy::disallowed_methods,
    reason = "test runner harness: reads `NEXTEST_BIN_EXE_nanogateway` to locate the binary under test"
)]

use std::io::Write;
use std::process::Command;

/// Returns the path to the nanogateway binary.
///
/// Prefers `NEXTEST_BIN_EXE_nanogateway` (set at runtime by `cargo nextest run
/// --archive-file` after extracting a relocated archive) and falls back to the
/// compile-time `CARGO_BIN_EXE_nanogateway` for regular `cargo test` / non-archive
/// nextest runs.
fn nanogateway_bin() -> Command {
    let path = std::env::var("NEXTEST_BIN_EXE_nanogateway")
        .unwrap_or_else(|_| env!("CARGO_BIN_EXE_nanogateway").to_owned());
    Command::new(path)
}

#[test]
fn test_invalid_config_bad_toml() {
    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(b"this is not [valid toml")
        .expect("write temp file");

    let output = nanogateway_bin()
        .args(["--config", tmp.path().to_str().expect("valid path")])
        .output()
        .expect("failed to run binary");
    assert!(!output.status.success());
}

#[test]
fn test_invalid_config_unknown_field() {
    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        br#"
        [providers.openai]
        not_a_real_field = "surprise"
        "#,
    )
    .expect("write temp file");

    let output = nanogateway_bin()
        .args(["--config", tmp.path().to_str().expect("valid path")])
        .output()
        .expect("failed to run binary");
    assert!(!output.status.success());
}

#[test]
fn test_nonexistent_config_file() {
    let output = nanogateway_bin()
        .args(["--config", "/tmp/nonexistent_nanogateway_test.toml"])
        .output()
        .expect("failed to run binary");
    assert!(!output.status.success());
}
