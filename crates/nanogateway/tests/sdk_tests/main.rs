//! Custom [`libtest-mimic`] harness for the SDK matrix (#248).
//!
//! Each SDK-matrix cell is a `(client_module, provider, auth_mode, stream)`
//! tuple driven by [`sdk_matrix::run_sdk_cell`]. Rather than hand-writing one
//! `#[tokio::test]` per permutation, this binary builds one
//! [`libtest_mimic::Trial`] per permutation from a per-provider table, so
//! adding a provider × lane × stream combination is a row, not a copy-pasted
//! test wrapper.
//!
//! The shared gateway/runner machinery (`helpers.rs`, `sdk_matrix.rs`) lives in
//! the default-harness `e2e` test binary; a second test binary can't see the
//! first's modules, so we compile the same *source* into this binary via
//! `#[path]`. They must sit at the crate root so `sdk_matrix.rs`'s
//! `crate::helpers::…` paths resolve.
//!
//! `harness = false` means we own `fn main`, so it must link in every cfg —
//! including a plain `cargo test` with the `e2e_tests` feature off. The stub
//! `main` at the bottom covers that case.
//!
//! [`libtest-mimic`]: https://docs.rs/libtest-mimic

// The shared `helpers.rs` / `sdk_matrix.rs` lean on `expect()` / `panic!` to
// surface gateway + runner diagnostics, and rely on their host binary's crate
// root to allow them (the `e2e` binary does the same). Gate on the feature so
// the lints aren't expected (and thus reported unfulfilled) in the
// feature-off build, where only the stub `main` compiles.
#![cfg_attr(
    feature = "e2e_tests",
    expect(
        clippy::expect_used,
        clippy::panic,
        reason = "shared e2e helpers panic with labelled diagnostics on failure"
    )
)]

#[cfg(feature = "e2e_tests")]
#[path = "../e2e/helpers.rs"]
#[expect(
    dead_code,
    reason = "sdk_tests uses only a subset of the shared e2e helpers"
)]
mod helpers;

#[cfg(feature = "e2e_tests")]
#[path = "../e2e/sdk_matrix.rs"]
mod sdk_matrix;

#[cfg(feature = "e2e_tests")]
mod providers;

#[cfg(feature = "e2e_tests")]
fn main() -> std::process::ExitCode {
    let args = libtest_mimic::Arguments::from_args();
    libtest_mimic::run(&args, providers::all_trials()).exit_code()
}

#[cfg(not(feature = "e2e_tests"))]
fn main() {}
