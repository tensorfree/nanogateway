//! Centralized access to process environment variables.
//!
//! Three responsibilities:
//!
//! 1. **[`EnvKey`]** — a wrapper around `&'static str` whose constructor is
//!    private to this module. The only way to obtain an `EnvKey` from outside
//!    this module is via one of the per-domain constants below ([`auth`],
//!    [`valkey`], [`otel`], [`gcp`]). This gives compile-time enforcement
//!    that fixed env-var reads come from the registry — there is no way for
//!    a caller to pass an ad-hoc string to [`EnvSource::get`].
//!
//! 2. **[`EnvSource`]** — a dependency-injection seam over `std::env::var`.
//!    Two methods:
//!    - [`EnvSource::get`] takes an [`EnvKey`] (registry only). This is what
//!      every static call site uses.
//!    - [`EnvSource::get_dynamic`] takes a `&str` and is the explicit escape
//!      hatch for user-TOML-supplied names (e.g. `credential = "env::OPENAI_API_KEY"`).
//!      `grep get_dynamic` returns the complete dynamic-read surface: today
//!      that's credential resolution and OTLP-header `env::` indirection.
//!
//!    Production code uses [`StdEnvSource`]; tests pass a deterministic
//!    implementation backed by a `HashMap` so they don't race on
//!    process-global state.
//!
//! 3. **Name registry** — every fixed env-var name read by the gateway is
//!    declared here, grouped into a submodule by the domain that reads it.
//!    Submodules keep the surface greppable (`env::auth::*` is the auth env
//!    footprint in one query) and prevent collisions (both `auth` and
//!    `valkey` have a `POOL_SIZE`).
//!
//! Outside of [`StdEnvSource`] no code in the workspace may call
//! `std::env::var` directly; this is enforced by the workspace Clippy
//! `disallowed_methods` lint configured in `crates/clippy.toml`.

// =============================================================================
// EnvKey — compile-time-checked registry handle
// =============================================================================

/// A handle for a fixed env-var name declared in this module's registry. The
/// inner field is private, so the only way to construct one from outside
/// `env.rs` is to use one of the published constants (e.g.
/// [`auth::POSTGRES_URL`]). [`EnvSource::get`] consumes `EnvKey` rather than
/// `&str`, so static call sites cannot accidentally bypass the registry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct EnvKey(&'static str);

impl EnvKey {
    /// The underlying env-var name as a `&'static str`.
    pub const fn as_str(&self) -> &'static str {
        self.0
    }
}

impl std::fmt::Display for EnvKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl AsRef<str> for EnvKey {
    fn as_ref(&self) -> &str {
        self.0
    }
}

// =============================================================================
// Env-var name registry
// =============================================================================

/// `[auth]` env vars — Postgres pool + admin REST API.
pub mod auth {
    use super::EnvKey;
    pub const POSTGRES_URL: EnvKey = EnvKey("NANOGATEWAY_POSTGRES_URL");
    pub const POSTGRES_MIGRATIONS_URL: EnvKey = EnvKey("NANOGATEWAY_POSTGRES_MIGRATIONS_URL");
    pub const POOL_SIZE: EnvKey = EnvKey("NANOGATEWAY_POSTGRES_CONNECTION_POOL_SIZE");
    pub const ADMIN_API_KEY: EnvKey = EnvKey("NANOGATEWAY_ADMIN_API_KEY");
}

/// `[rate_limiting]` env vars — Valkey backend.
pub mod valkey {
    use super::EnvKey;
    pub const URL: EnvKey = EnvKey("NANOGATEWAY_VALKEY_URL");
    pub const POOL_SIZE: EnvKey = EnvKey("NANOGATEWAY_VALKEY_CONNECTION_POOL_SIZE");
    pub const COMMAND_TIMEOUT_MS: EnvKey = EnvKey("NANOGATEWAY_VALKEY_COMMAND_TIMEOUT_MS");
}

/// `[observability]` env vars — OTel SDK fallbacks for the OTLP exporter.
pub mod otel {
    use super::EnvKey;
    pub const ENDPOINT: EnvKey = EnvKey("OTEL_EXPORTER_OTLP_ENDPOINT");
    pub const TRACES_ENDPOINT: EnvKey = EnvKey("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT");
    pub const PROTOCOL: EnvKey = EnvKey("OTEL_EXPORTER_OTLP_PROTOCOL");
    pub const TRACES_PROTOCOL: EnvKey = EnvKey("OTEL_EXPORTER_OTLP_TRACES_PROTOCOL");
    pub const SERVICE_NAME: EnvKey = EnvKey("OTEL_SERVICE_NAME");
    pub const HEADERS: EnvKey = EnvKey("OTEL_EXPORTER_OTLP_HEADERS");
    pub const CAPTURE_CONTENT: EnvKey =
        EnvKey("OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT");
}

/// GCP env vars read directly (i.e. not via a TOML `env::VAR` indirection).
pub mod gcp {
    use super::EnvKey;
    /// SDK precedence: when set, this overrides any TOML `quota_project`
    /// value for `x-goog-user-project` attribution.
    pub const QUOTA_PROJECT: EnvKey = EnvKey("GOOGLE_CLOUD_QUOTA_PROJECT");
}

// =============================================================================
// Trait + production impl
// =============================================================================

/// Dependency-injection seam over `std::env::var`. Tests pass a deterministic
/// implementation; production code uses [`StdEnvSource`].
///
/// The split between [`get`](Self::get) and [`get_dynamic`](Self::get_dynamic)
/// is the compile-time enforcement seam: [`get`](Self::get) takes an
/// [`EnvKey`] (registry only) and is the default; [`get_dynamic`](Self::get_dynamic)
/// is the named escape hatch for user-TOML-supplied names (e.g.
/// `credential = "env::OPENAI_API_KEY"`).
pub trait EnvSource {
    /// Read a registry-declared env var. The `EnvKey` constructor is private
    /// to `env.rs`, so the only call sites are those passing one of the
    /// per-domain constants ([`auth::POSTGRES_URL`], etc.).
    fn get(&self, key: EnvKey) -> Option<String>;

    /// Read an env var whose name was not known at compile time — i.e. it
    /// was supplied by the user's config file via the `env::VAR` indirection
    /// syntax. Static call sites must use [`get`](Self::get); this method
    /// is the *only* path for dynamic names, so `grep get_dynamic` returns
    /// the complete dynamic-read surface for review.
    fn get_dynamic(&self, var: &str) -> Option<String>;
}

/// `EnvSource` backed by the process environment. This is the **only**
/// production call site to `std::env::var` in the entire workspace —
/// `crates/clippy.toml` denies the call elsewhere.
pub struct StdEnvSource;

impl EnvSource for StdEnvSource {
    fn get(&self, key: EnvKey) -> Option<String> {
        self.get_dynamic(key.as_str())
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "this is the single authorized call site for `std::env::var` in the workspace; see crates/clippy.toml"
    )]
    fn get_dynamic(&self, var: &str) -> Option<String> {
        std::env::var(var).ok()
    }
}
