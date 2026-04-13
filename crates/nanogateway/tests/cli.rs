use std::io::Write;
use std::process::Command;

fn nanogateway_bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_nanogateway"))
}

#[test]
fn test_no_config() {
    let output = nanogateway_bin().output().expect("failed to run binary");
    assert!(output.status.success(), "expected success with no config");
}

#[test]
fn test_valid_config() {
    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    tmp.write_all(
        br#"
        [providers.openai]
        model_denylist = ["gpt-6"]

        [providers.custom]
        hostname = "api.example.com"
        "#,
    )
    .expect("write temp file");

    let output = nanogateway_bin()
        .args(["--config", tmp.path().to_str().expect("valid path")])
        .output()
        .expect("failed to run binary");
    assert!(
        output.status.success(),
        "expected success with valid config: {}",
        String::from_utf8_lossy(&output.stderr)
    );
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
