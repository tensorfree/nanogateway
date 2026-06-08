//! Anthropic SDK-matrix cells, converted from the per-test `#[tokio::test]`
//! wrappers that used to live in `tests/e2e/providers/anthropic.rs`.
//!
//! Drive the `anthropic_messages_simple` Python and TypeScript smokes through
//! the shared matrix helper, exercising the gateway's proxy path with the
//! native Anthropic SDK on the client side.
//!
//! Both Anthropic SDKs natively authenticate via `x-api-key`; the gateway
//! strips that header and re-signs upstream with its own `ANTHROPIC_API_KEY`.
//! Each smoke also injects an `Authorization: Bearer <api_key>` header so the
//! gateway-auth cell's workspace-bearer check passes — the builtin cell sends
//! the same header and the gateway ignores it when auth is not required. For
//! the `dynamic` cell the smoke additionally injects
//! `nanogateway-dynamic-anthropic_api_key`, which `proxy-dynamic.toml`
//! substitutes into the upstream `x-api-key` header.

use libtest_mimic::{Failed, Trial};

use crate::sdk_matrix::{AuthMode, Language, SdkCell, run_sdk_cell};

fn anthropic_sdk_cell(language: Language, auth_mode: AuthMode, stream: bool) -> SdkCell<'static> {
    SdkCell {
        language,
        client_module: "anthropic_messages_simple",
        gateway_subpath: "/v1/proxy/anthropic",
        auth_mode,
        stream,
        required_env_vars: &["ANTHROPIC_API_KEY"],
        optional_env_vars: &[],
        // Override the smoke's `Hello`-only default prompt so the response
        // contains the `assert_substring` below.
        client_extra_env: &[(
            "NANOGATEWAY_PROMPT",
            "What is the capital of Japan? Reply in one word.",
        )],
        dynamic_credential_env: Some("ANTHROPIC_API_KEY"),
        dynamic_filter_envs: &[],
        assert_substring: "Tokyo",
    }
}

/// Drive one cell on a fresh current-thread runtime. Matches the old
/// `#[tokio::test]` (also current-thread); `enable_all` gives the I/O + time
/// drivers `run_sdk_cell` needs for the gateway-auth admin call. `run_sdk_cell`
/// panics on failure — `libtest-mimic` catches that and reports it as a failed
/// trial, so we only translate the runtime-build error here.
fn run_cell(language: Language, auth_mode: AuthMode, stream: bool) -> Result<(), Failed> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| Failed::from(format!("build tokio runtime: {e}")))?;
    runtime.block_on(run_sdk_cell(anthropic_sdk_cell(
        language, auth_mode, stream,
    )));
    Ok(())
}

/// The Anthropic permutations of [`run_sdk_cell`]: the full cartesian product
/// of language runner × auth mode × streaming. The dynamic credential source
/// is wired into the matrix helper (and `proxy-dynamic.toml`), so the
/// non-streaming `dynamic` cells run alongside the rest. The streaming
/// `dynamic` cells stay ignored: no streaming dynamic smoke has been
/// exercised yet, so we don't claim coverage we haven't run. Flip the
/// `ignored` column to `false` once a streaming dynamic cell is validated.
pub fn trials() -> Vec<Trial> {
    let mut trials = Vec::new();
    for language in [Language::Python, Language::TypeScript] {
        for auth_mode in [AuthMode::Builtin, AuthMode::GatewayAuth, AuthMode::Dynamic] {
            for (stream_suffix, stream) in [("", false), ("_stream", true)] {
                trials.push(
                    Trial::test(
                        format!(
                            "providers::anthropic::{}_{}{stream_suffix}",
                            language.name(),
                            auth_mode.name(),
                        ),
                        move || run_cell(language, auth_mode, stream),
                    )
                    .with_ignored_flag(matches!(auth_mode, AuthMode::Dynamic) && stream),
                );
            }
        }
    }
    trials
}
