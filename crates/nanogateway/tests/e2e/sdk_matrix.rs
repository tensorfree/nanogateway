#![expect(
    clippy::disallowed_methods,
    reason = "e2e test reads per-provider API keys (OPENAI_API_KEY, GOOGLE_APPLICATION_CREDENTIALS, etc.) to forward to the gateway subprocess"
)]
//! Shared driver for the F1 SDK matrix (#248).
//!
//! Each F1 cell is a tuple of `(client_module, provider, auth_mode,
//! stream)`. [`run_sdk_cell`] picks the right per-cell config from
//! `tests/e2e/configs/proxy-*.toml`, provisions any cell-specific
//! credentials (a gateway-issued workspace key for the gateway-auth
//! cell, or the per-cell `dynamic_credential_env` value for the dynamic
//! cell), then spawns the language-specific runner
//! (`python -m _harness.runner` or `npx tsx _harness/runner.ts`) with
//! the env contract the runner expects. The captured stdout is asserted
//! to contain the per-test substring (typically "Tokyo"); a non-zero
//! exit dumps both the runner streams and the gateway logs so the
//! failure mode is visible.
//!
//! `otel_exact_match.rs` keeps its own runner-spawn machinery for now
//! (its OTLP collector + canonical span tree logic is unique to that
//! suite). A follow-up can migrate it onto this helper if there's
//! appetite — the runner contract is the same.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use http::StatusCode;
use serde_json::json;

use crate::helpers::{
    AuthGateway, GatewayProcess, http_client, postgres_url, start_auth_gateway_with_env,
    start_gateway, start_gateway_with_env_removes,
};

/// Which credential lane the cell exercises. Mirrors the runner's
/// `NANOGATEWAY_AUTH_MODE` contract.
#[derive(Clone, Copy, Debug)]
pub enum AuthMode {
    /// Gateway resolves credentials from its own env (`OPENAI_API_KEY`,
    /// ADC, etc.); client sends a placeholder bearer the gateway ignores.
    Builtin,
    /// Per-request secrets via the `dynamic::` credential source. The
    /// client supplies the real provider key on every request via the
    /// `nanogateway-dynamic-<name>` header; the matrix helper feeds it
    /// into the runner subprocess as `NANOGATEWAY_API_KEY`, sourced
    /// from each cell's [`SdkCell::dynamic_credential_env`].
    Dynamic,
    /// `auth.required = true`; client sends a gateway-issued bearer
    /// provisioned via `POST /v1/api_keys`.
    GatewayAuth,
}

impl AuthMode {
    /// String form the runner reads from `NANOGATEWAY_AUTH_MODE`.
    fn as_env(self) -> &'static str {
        match self {
            AuthMode::Builtin => "builtin",
            AuthMode::Dynamic => "dynamic",
            AuthMode::GatewayAuth => "gateway-auth",
        }
    }

    /// Snake-case label for building test/trial names — distinct from
    /// [`as_env`](Self::as_env)'s hyphenated `NANOGATEWAY_AUTH_MODE` wire form.
    // Only the `sdk_tests` binary names cells, so this is dead in the `e2e`
    // binary that also compiles this source. `#[expect]` can't express "dead in
    // one binary, live in another" (unfulfilled in `sdk_tests`), so `#[allow]`.
    #[allow(dead_code)]
    pub fn name(self) -> &'static str {
        match self {
            AuthMode::Builtin => "builtin",
            AuthMode::GatewayAuth => "gateway_auth",
            AuthMode::Dynamic => "dynamic",
        }
    }
}

/// Which runtime owns the client module — picks the runner binary
/// (`python3 -m _harness.runner` vs. `npx tsx _harness/runner.ts`) and
/// the child's cwd (`tests/e2e/python/` vs. `tests/e2e/typescript/`).
#[derive(Clone, Copy, Debug)]
pub enum Language {
    Python,
    // The TypeScript runner is currently constructed only by the SDK-matrix
    // cells in the `sdk_tests` binary, which shares this source via `#[path]`.
    // The `e2e` binary that also compiles this file constructs only `Python`
    // (its remaining matrix providers are Python-only), so the variant reads
    // as dead there. `#[expect(dead_code)]` can't express "dead in one binary,
    // live in another" — it would be reported unfulfilled in `sdk_tests` —
    // so `#[allow]` is the correct lever.
    #[allow(dead_code)]
    TypeScript,
}

impl Language {
    fn cwd(self) -> PathBuf {
        let e2e = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("e2e");
        match self {
            Language::Python => e2e.join("python"),
            Language::TypeScript => e2e.join("typescript"),
        }
    }

    fn runner_command(self, client_module: &str) -> Command {
        match self {
            Language::Python => {
                let mut cmd = Command::new("python3");
                cmd.arg("-m").arg("_harness.runner").arg(client_module);
                cmd
            }
            // `--no-install` makes a missing `tsx` (or its devDep) fail
            // fast with a clear error instead of triggering an online
            // install during the test. The Dockerfile preinstalls
            // `node_modules/` against the lockfile; local devs run
            // `npm install` once in `tests/e2e/typescript/`.
            Language::TypeScript => {
                let mut cmd = Command::new("npx");
                cmd.arg("--no-install")
                    .arg("tsx")
                    .arg("_harness/runner.ts")
                    .arg(client_module);
                cmd
            }
        }
    }

    /// Snake-case label naming the runtime; used for runner diagnostics and
    /// for building test/trial names.
    pub fn name(self) -> &'static str {
        match self {
            Language::Python => "python",
            Language::TypeScript => "typescript",
        }
    }
}

/// One SDK-matrix cell. Bundles the provider-specific knobs (which env
/// vars to forward, which subpath of the gateway to hand the SDK, any
/// child-side env the script reads to parameterize one shared module
/// across cases) so [`run_sdk_cell`] stays generic.
pub struct SdkCell<'a> {
    /// Which language runner drives this cell.
    pub language: Language,
    /// Module name passed to the runner entrypoint (e.g.
    /// `"openai_chat_simple"` for Python, `"clients.gcp_vertex"` for a
    /// `clients/`-namespaced Python module, `"openai_chat_langchain"`
    /// for TypeScript).
    pub client_module: &'a str,
    /// Path appended to the gateway base URL to form the SDK base URL
    /// (e.g. `/v1/proxy/openai/v1`, `/v1/proxy/anthropic`).
    pub gateway_subpath: &'a str,
    /// Which credential lane to drive.
    pub auth_mode: AuthMode,
    /// `true` calls `send_streaming` / `sendStreaming`; `false` calls
    /// `send_request` / `sendRequest`. The runner reads
    /// `NANOGATEWAY_STREAM` to dispatch.
    pub stream: bool,
    /// Env vars whose values are forwarded to the gateway subprocess
    /// and whose absence panics the test up front. Use for per-provider
    /// API keys (e.g. `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`).
    pub required_env_vars: &'a [&'a str],
    /// Env vars whose values are forwarded if set, silently skipped
    /// otherwise. Use for credential schemes that fall through to
    /// alternative sources — e.g. AWS, where the gateway resolves
    /// `AWS_ACCESS_KEY_ID`/`AWS_SECRET_ACCESS_KEY` (+ optional
    /// `AWS_SESSION_TOKEN`) but can also pull from `AWS_PROFILE` /
    /// `~/.aws/credentials` / IMDS.
    pub optional_env_vars: &'a [&'a str],
    /// Extra env passed to the client subprocess only (not to the
    /// gateway). Use for test-side knobs the SDK reads to parameterize
    /// one shared client across multiple cells (e.g. `GCP_VERTEX_REGION`).
    pub client_extra_env: &'a [(&'a str, &'a str)],
    /// Env var holding the real per-tenant provider key the client
    /// should self-supply in the `dynamic` cell via the
    /// `nanogateway-dynamic-<name>` header. When `Some`, the matrix
    /// helper sets `NANOGATEWAY_API_KEY` to its value so `cfg.api_key`
    /// in the runner reflects what the client must send, and strips
    /// the env from the gateway's environment so a config-merge
    /// regression can't fall back to the builtin `env::<NAME>` source.
    /// Leave `None` for providers whose smoke computes its own
    /// per-request credential client-side (e.g. Vertex fetches an
    /// OAuth2 token from ADC). Ignored for `AuthMode::Builtin` and
    /// `AuthMode::GatewayAuth`.
    pub dynamic_credential_env: Option<&'a str>,
    /// Additional env vars to strip from the gateway subprocess in
    /// the `dynamic` cell, beyond `dynamic_credential_env`. Use for
    /// providers whose builtin credential type has its own ADC-style
    /// fallback chain (e.g. Vertex's `type = "gcp"` resolves
    /// `GOOGLE_APPLICATION_CREDENTIALS` / `HOME`'s well-known ADC
    /// file): without stripping these, a regression that drops the
    /// dynamic override would let the gateway silently fall back to
    /// the builtin credential and the test would pass without
    /// exercising the per-request dynamic path. Ignored for
    /// `AuthMode::Builtin` and `AuthMode::GatewayAuth`.
    pub dynamic_filter_envs: &'a [&'a str],
    /// Substring the captured runner stdout must contain. Typically
    /// `"Tokyo"` since the smoke prompts all ask for the capital of
    /// Japan; comparison is ASCII-case-insensitive.
    pub assert_substring: &'a str,
}

const SDK_MATRIX_ADMIN_KEY: &str = "admin-sdk-matrix-key";
const WORKSPACE_PREFIX: &str = "sdk-matrix";

/// Build a unique workspace name so concurrent `cargo nextest` runs
/// don't collide on key inserts. Mirrors the `auth.rs` pattern: atomic
/// counter + nanosecond clock.
fn unique_workspace() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{WORKSPACE_PREFIX}-{nanos}-{n}")
}

/// Resolve the absolute path of one of the per-cell proxy configs in
/// `tests/e2e/configs/`. Compile-time `CARGO_MANIFEST_DIR` keeps the
/// lookup independent of cargo nextest's cwd.
fn config_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("e2e")
        .join("configs")
        .join(name)
}

/// Collect the required + optional provider env vars the gateway needs
/// to authenticate on the upstream hop. Required vars panic fast on
/// absence (clearer error than the SDK's downstream auth failure);
/// optional vars are skipped if unset (some credential schemes fall
/// through to alternative sources — AWS profile / IMDS, gcloud ADC's
/// well-known file).
fn collect_provider_env(case: &SdkCell<'_>) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for &name in case.required_env_vars {
        let val =
            std::env::var(name).unwrap_or_else(|_| panic!("{name} must be set for the SDK matrix"));
        out.push((name.to_owned(), val));
    }
    for &name in case.optional_env_vars {
        if let Ok(val) = std::env::var(name) {
            out.push((name.to_owned(), val));
        }
    }
    out
}

/// Container for the three gateway flavors the helper produces.
/// `Builtin` and `Dynamic` reuse the plain [`GatewayProcess`] (they
/// only differ in which `proxy-*.toml` is loaded); `GatewayAuth` carries
/// the [`AuthGateway`] plus the provisioned workspace bearer the runner
/// sends. `Dynamic` optionally carries the real per-tenant provider key
/// the runner forwards as `cfg.api_key`; that's `None` for providers
/// whose smoke fetches the credential client-side (e.g. Vertex pulls
/// an OAuth2 token from ADC) and uses the runner's placeholder.
#[expect(
    clippy::enum_variant_names,
    reason = "`GatewayAuth` names the credential lane (`AuthMode::GatewayAuth`); renaming it would drift from the AuthMode label and the runner's `NANOGATEWAY_AUTH_MODE` value"
)]
enum Gateway {
    Builtin(GatewayProcess),
    Dynamic {
        gw: GatewayProcess,
        api_key: Option<String>,
    },
    GatewayAuth {
        gw: AuthGateway,
        bearer: String,
    },
}

impl Gateway {
    fn url(&self, path: &str) -> String {
        match self {
            Gateway::Builtin(gw) | Gateway::Dynamic { gw, .. } => gw.url(path),
            Gateway::GatewayAuth { gw, .. } => gw.proxy_url(path),
        }
    }

    /// Bearer the runner should put into `NANOGATEWAY_API_KEY`.
    /// `builtin` returns `None` so the runner falls back to its own
    /// placeholder; `dynamic` returns the real provider key when the
    /// cell named one in `dynamic_credential_env`, otherwise `None`
    /// (smoke supplies the credential itself); `gateway-auth` returns
    /// the provisioned workspace key.
    fn runner_api_key(&self) -> Option<&str> {
        match self {
            Gateway::Builtin(_) => None,
            Gateway::Dynamic { api_key, .. } => api_key.as_deref(),
            Gateway::GatewayAuth { bearer, .. } => Some(bearer),
        }
    }

    fn captured_output(&self) -> (Vec<String>, Vec<String>) {
        match self {
            Gateway::Builtin(gw) | Gateway::Dynamic { gw, .. } => gw.captured_output(),
            Gateway::GatewayAuth { gw, .. } => gw.captured_output(),
        }
    }
}

/// Start the gateway in the configuration the cell calls for, returning
/// the [`Gateway`] handle (plus a bearer when one was provisioned).
async fn start_gateway_for_cell(case: &SdkCell<'_>, provider_env: &[(String, String)]) -> Gateway {
    let env_refs: Vec<(&str, &str)> = provider_env
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();

    match case.auth_mode {
        AuthMode::Builtin => {
            let path = config_path("proxy-builtin.toml");
            Gateway::Builtin(start_gateway(Some(&path), env_refs))
        }
        AuthMode::Dynamic => {
            let api_key = case.dynamic_credential_env.map(|env_name| {
                std::env::var(env_name).unwrap_or_else(|_| {
                    panic!("{env_name} must be set for the dynamic SDK matrix cell")
                })
            });
            // Strip *every* env the gateway could use to short-circuit
            // dynamic resolution into a silent builtin fallback. That
            // covers `dynamic_credential_env` (the named per-request
            // key) plus `dynamic_filter_envs` (per-provider extras like
            // Vertex's ADC chain). With these gone, a config-merge
            // regression that drops the `dynamic::` override would
            // surface as a startup failure instead of a passing test.
            //
            // The filter has to apply to *both* (a) the explicit
            // `env_refs` we hand to the child and (b) the parent
            // process env it would otherwise inherit — `Command` only
            // unsets inherited env via `env_remove`, so we pass the
            // same list as `env_removes` below.
            let filtered: Vec<&str> = case
                .dynamic_credential_env
                .iter()
                .copied()
                .chain(case.dynamic_filter_envs.iter().copied())
                .collect();
            let dynamic_env_refs: Vec<(&str, &str)> = env_refs
                .iter()
                .filter(|(name, _)| !filtered.contains(name))
                .copied()
                .collect();
            let path = config_path("proxy-dynamic.toml");
            Gateway::Dynamic {
                gw: start_gateway_with_env_removes(Some(&path), dynamic_env_refs, &filtered),
                api_key,
            }
        }
        AuthMode::GatewayAuth => {
            let path = config_path("proxy-auth-required.toml");
            let toml = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
            let postgres = postgres_url();
            let gw = start_auth_gateway_with_env(&toml, &postgres, SDK_MATRIX_ADMIN_KEY, &env_refs);
            let bearer = provision_api_key(&gw).await;
            Gateway::GatewayAuth { gw, bearer }
        }
    }
}

/// `POST /v1/api_keys` against the admin port using the admin bearer,
/// extracting the freshly-issued workspace key. Panics with the
/// response body on any non-2xx so the failure points at the gateway,
/// not the assertion.
async fn provision_api_key(gw: &AuthGateway) -> String {
    let workspace = unique_workspace();
    let resp = http_client()
        .post(gw.admin_url("/v1/api_keys"))
        .bearer_auth(gw.admin_api_key())
        .json(&json!({"workspace": workspace}))
        // Bound the request so a hung admin endpoint surfaces a clear
        // timeout panic rather than leaning on the outer test
        // framework's overall timeout (which is much longer).
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .expect("admin POST /v1/api_keys");
    let status = resp.status();
    let body: serde_json::Value = resp.json().await.expect("parse api_keys body");
    assert_eq!(
        status,
        StatusCode::OK,
        "admin /v1/api_keys returned {status}, body: {body}",
    );
    body.get("api_key")
        .and_then(|v| v.as_str())
        .unwrap_or_else(|| panic!("admin /v1/api_keys missing `api_key` field: {body}"))
        .to_owned()
}

/// Drive one SDK matrix cell. See [`SdkCell`] for the inputs. Panics
/// with a labelled diagnostic dump (runner stdout/stderr + gateway
/// stdout/stderr) on any failure so the surfaced error points at the
/// real culprit.
pub async fn run_sdk_cell(case: SdkCell<'_>) {
    let provider_env = collect_provider_env(&case);
    let gateway = start_gateway_for_cell(&case, &provider_env).await;
    let base_url = gateway.url(case.gateway_subpath);

    let client_module = case.client_module.to_owned();
    let label = case.language.name();
    let cwd = case.language.cwd();
    let mut cmd = case.language.runner_command(&client_module);
    cmd.current_dir(&cwd)
        .env("NANOGATEWAY_BASE_URL", &base_url)
        .env("NANOGATEWAY_AUTH_MODE", case.auth_mode.as_env())
        .env("NANOGATEWAY_STREAM", if case.stream { "1" } else { "0" });

    if let Some(bearer) = gateway.runner_api_key() {
        cmd.env("NANOGATEWAY_API_KEY", bearer);
    }
    // Mirror the forwarded provider env onto the runner subprocess too
    // — some client SDKs need the same creds (e.g. `google-genai`
    // signing its own client-side bearer from ADC) separately from the
    // gateway's resolution.
    for (key, value) in &provider_env {
        cmd.env(key, value);
    }
    for (key, value) in case.client_extra_env {
        cmd.env(key, value);
    }

    let output = tokio::task::spawn_blocking(move || cmd.output().expect("spawn runner"))
        .await
        .expect("runner task panicked");

    if !output.status.success() {
        let (gw_stdout, gw_stderr) = gateway.captured_output();
        panic!(
            "{label} runner failed (status {:?})\n\
             --- {label} stdout ---\n{}\n\
             --- {label} stderr ---\n{}\n\
             --- gateway stdout ---\n{}\n\
             --- gateway stderr ---\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
            gw_stdout.join("\n"),
            gw_stderr.join("\n"),
        );
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout
            .to_ascii_lowercase()
            .contains(&case.assert_substring.to_ascii_lowercase()),
        "{label} response did not contain {:?}: {stdout}",
        case.assert_substring,
    );
}
