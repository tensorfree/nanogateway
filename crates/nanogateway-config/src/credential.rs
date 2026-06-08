use crate::env::EnvSource;
use http::HeaderMap;
use http::header::HeaderName;
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use std::fmt;
use std::path::PathBuf;

/// How the gateway authenticates with an upstream provider.
///
/// Each `Credential` carries a primary [`CredentialKind`] plus an optional
/// `fallback` credential. At startup, if the primary fails to resolve (e.g. an
/// `env::` source is unset), the fallback chain is tried in order until one
/// resolves. The chain is collapsed to a single working credential at startup;
/// the per-request runtime layer does not retry across the chain.
#[derive(Debug, Default, Deserialize)]
pub struct Credential {
    #[serde(flatten)]
    pub kind: CredentialKind,
    #[serde(default)]
    pub fallback: Option<Box<Credential>>,
}

/// A set of credentials applied together to a provider (or special route).
///
/// Deserializes from a TOML array (`credentials = [ { .. }, { .. } ]`). All
/// header-injecting entries (`bearer` / `header`) are applied to every request;
/// multiple may be combined. The two "SDK" kinds — `aws` (SigV4 signing) and
/// `gcp` (ADC) — take over request authentication wholesale, so if either
/// appears it must be the *only* entry (enforced by [`Credentials::validate`]).
///
/// An empty array (or an omitted field) means "no upstream credential".
#[derive(Debug, Default, Deserialize)]
#[serde(transparent)]
pub struct Credentials(pub Vec<Credential>);

/// The variant of a [`Credential`] — i.e. its authentication mechanism.
///
/// Each non-empty variant is a newtype wrapping a per-variant struct with
/// `#[serde(deny_unknown_fields)]`. That gives us strict field validation
/// without manually implementing `Deserialize` on `Credential`, since serde
/// rejects the combination of `#[serde(flatten)]` and
/// `#[serde(deny_unknown_fields)]` on the outer type.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CredentialKind {
    None(NoneCred),
    Aws(AwsCred),
    Bearer(BearerCred),
    Header(HeaderCred),
    Gcp(GcpCredential),
}

impl Default for CredentialKind {
    fn default() -> Self {
        CredentialKind::None(NoneCred {})
    }
}

/// Marker for `type = "none"` (no upstream credential). Carries no fields;
/// the empty struct exists so `deny_unknown_fields` rejects extras at this
/// level too.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoneCred {}

/// AWS SigV4 credential configuration.
///
/// The region is **not** configured here. It is sourced per-request from either
/// the inbound `Authorization` SigV4 header or the `region` named capture in
/// the matching `special_route` regex (when `capture_region` is enabled) —
/// whichever is
/// present. When both produce a region they must agree; otherwise the request
/// is rejected. This keeps the gateway region-agnostic and lets clients target
/// multiple regions through a single provider.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AwsCred {
    #[serde(default)]
    pub access_key_id: Option<CredentialSource>,
    #[serde(default)]
    pub secret_access_key: Option<CredentialSource>,
    #[serde(default)]
    pub session_token: Option<CredentialSource>,
    /// The SigV4 signing service name (e.g. `bedrock`).
    pub service_name: String,
    /// The hostname subdomain prefix (e.g. `bedrock-runtime`).
    /// Used for hostname derivation: `{service_subdomain}.{region}.{hostname}`,
    /// where `region` comes from the inbound request's SigV4 `Authorization`.
    pub service_subdomain: String,
}

/// `type = "bearer"`: injects `Authorization: Bearer <token>`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BearerCred {
    pub source: CredentialSource,
}

/// `type = "header"`: injects an arbitrary `<header>: <value>` pair.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeaderCred {
    pub source: CredentialSource,
    pub header: String,
}

/// Google Cloud credential configuration. Uses the `google-cloud-auth` crate's
/// Application Default Credentials (ADC) chain. The call surface is tiny: one
/// cached `Credentials` handle per provider, whose `.headers()` method returns
/// a ready-to-merge `HeaderMap` (including `Authorization: Bearer …` and an
/// optional `x-goog-user-project`).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GcpCredential {
    /// Optional. Path to an ADC-compatible credentials JSON file, equivalent
    /// to setting `GOOGLE_APPLICATION_CREDENTIALS` but scoped to this provider.
    /// Accepts any of the four ADC JSON types — the SDK dispatches on the
    /// `type` field inside the file:
    ///   - `"service_account"`              — service account key
    ///   - `"authorized_user"`              — `gcloud auth application-default login`
    ///   - `"impersonated_service_account"` — impersonation config
    ///   - `"external_account"`             — Workload Identity Federation
    ///
    /// If unset, the SDK's ADC chain runs (env var → well-known file → MDS).
    #[serde(default)]
    pub credentials_file: Option<PathBuf>,

    /// Optional. Defaults to `["https://www.googleapis.com/auth/cloud-platform"]`
    /// when unset.
    #[serde(default)]
    pub scopes: Option<Vec<String>>,

    /// Optional. Sets `x-goog-user-project` for billing/quota attribution.
    /// Can be overridden at runtime by `GOOGLE_CLOUD_QUOTA_PROJECT` (SDK behavior).
    #[serde(default)]
    pub quota_project: Option<LiteralOrCredentialSource>,
}

/// A resolved simple credential: the secret value has been loaded from its
/// source and is ready for header injection.
///
/// `Header` and `None` carry their final state — they're either ready to
/// inject or known-no-op. `Dynamic` is a *deferred* marker: the actual
/// secret lives in the inbound request's `nanogateway-dynamic-<name>`
/// header and is fetched per-request. The gateway treats `Dynamic` as
/// "successfully resolved at startup" (the operator's config is valid;
/// only the runtime extraction can fail), so providers with dynamic-only
/// credentials register normally even when no env / file source is set.
#[derive(Debug)]
pub enum ResolvedCredentialKind {
    None,
    Header {
        value: SecretString,
        header: String,
    },
    Dynamic {
        /// Full pre-formatted inbound header name the gateway looks for
        /// at request time — `nanogateway-dynamic-<name>`. Computed once
        /// at startup so the request-time path avoids re-`format!`ing on
        /// every request, and avoids the off-by-one bounds reasoning a
        /// hand-rolled prefix check would need.
        inbound_header_name: String,
        /// Upstream header name to inject into when the dynamic value is
        /// present — `"Authorization"` for `BearerCred`, the operator-set
        /// header for `HeaderCred`.
        outbound_header: String,
        /// String to prepend to the inbound value before injection.
        /// `"Bearer "` for `BearerCred`; empty for `HeaderCred`.
        value_prefix: String,
    },
}

/// Outcome of resolving a [`ResolvedCredentialKind`] against an inbound
/// request. Distinct from `Option<(name, value)>` because dynamic
/// credentials have two failure modes that callers must distinguish:
/// the header is absent (401), or the header is present but its value
/// isn't a valid HTTP-visible ASCII string (400). Collapsing either into
/// "no credential injected" would yield silent passthrough.
#[derive(Debug)]
pub enum CredentialResolution {
    /// Inject this `(header_name, header_value)` into the upstream request.
    Inject(String, String),
    /// No credential to inject (provider configured with `type = "none"`).
    None,
    /// Dynamic credential configured but the client didn't send the
    /// expected `nanogateway-dynamic-<name>` header. Treat as 401.
    MissingDynamic { header_name: String },
    /// Dynamic credential configured and the inbound header is present,
    /// but its value is not valid HTTP-visible ASCII (control bytes /
    /// non-ASCII). Treat as 400 — the client did send a header, it's
    /// just unusable. Differentiated from `MissingDynamic` so the
    /// 401-vs-400 response can name the actual problem.
    InvalidDynamic { header_name: String },
}

/// Resolve a [`ResolvedCredentialKind`] against the inbound request's
/// headers, producing the final outcome the proxy should act on.
///
/// Static kinds (`None`, `Header`) resolve trivially — they don't
/// consult the inbound headers at all. `Dynamic` walks the inbound
/// `HeaderMap` for its pre-formatted `inbound_header_name`:
/// - header absent → [`CredentialResolution::MissingDynamic`]
/// - header present, value is visible ASCII → [`CredentialResolution::Inject`]
/// - header present, value is not visible ASCII → [`CredentialResolution::InvalidDynamic`]
///
/// Lives next to [`ResolvedCredentialKind`] (rather than in the proxy)
/// so new credential kinds added here pick up resolution in the same
/// commit.
pub fn credential_header(
    kind: &ResolvedCredentialKind,
    inbound_headers: &HeaderMap,
) -> CredentialResolution {
    match kind {
        ResolvedCredentialKind::None => CredentialResolution::None,
        ResolvedCredentialKind::Header { value, header } => {
            CredentialResolution::Inject(header.clone(), value.expose_secret().to_string())
        }
        ResolvedCredentialKind::Dynamic {
            inbound_header_name,
            outbound_header,
            value_prefix,
        } => match inbound_headers.get(inbound_header_name) {
            None => CredentialResolution::MissingDynamic {
                header_name: inbound_header_name.clone(),
            },
            Some(raw) => match raw.to_str() {
                Ok(secret) => CredentialResolution::Inject(
                    outbound_header.clone(),
                    format!("{value_prefix}{secret}"),
                ),
                // Header is present but the bytes aren't visible ASCII.
                // `HeaderValue::to_str` rejects exactly the bytes that
                // would be invalid in the outbound header anyway, so
                // passing this through to `HeaderValue::parse` later
                // would fail with a less useful 500 error.
                Err(_) => CredentialResolution::InvalidDynamic {
                    header_name: inbound_header_name.clone(),
                },
            },
        },
    }
}

impl Credential {
    /// Returns `true` if the *primary* kind is an `Aws` credential. Does not
    /// inspect the fallback chain — chain walking is the caller's job.
    pub fn is_aws(&self) -> bool {
        matches!(self.kind, CredentialKind::Aws(_))
    }

    /// Returns `true` if the *primary* kind is a `Gcp` credential. Does not
    /// inspect the fallback chain — chain walking is the caller's job.
    pub fn is_gcp(&self) -> bool {
        matches!(self.kind, CredentialKind::Gcp(_))
    }

    /// Returns `true` if this credential takes over request authentication
    /// wholesale and therefore cannot be combined with any other credential
    /// (see [`Credentials::validate`]).
    ///
    /// Walks the **entire fallback chain**: an entry counts as exclusive if its
    /// primary kind *or any fallback level* is an exclusive kind. This is
    /// stricter than inspecting the primary alone — a non-exclusive primary
    /// with an `aws`/`gcp` fallback could resolve to that exclusive credential
    /// at startup and then be applied alongside other entries, which is exactly
    /// what the exclusivity rule must forbid.
    pub fn is_exclusive(&self) -> bool {
        let mut current = Some(self);
        while let Some(level) = current {
            if level.kind.is_exclusive() {
                return true;
            }
            current = level.fallback.as_deref();
        }
        false
    }

    /// Validates every level of the credential chain.
    ///
    /// For AWS credentials, checks that access_key_id and secret_access_key
    /// are either both present or both absent, and that session_token is not
    /// specified without the key pair.
    pub fn validate(&self) -> Result<(), CredentialError> {
        self.kind.validate()?;
        if let Some(fb) = &self.fallback {
            fb.validate()?;
        }
        Ok(())
    }
}

impl Credentials {
    /// Validates every entry's chain, then enforces SDK-exclusivity: an `aws`
    /// or `gcp` credential takes over request authentication wholesale, so if
    /// one is present it must be the only entry. Exclusivity is checked across
    /// each entry's **entire fallback chain** (via [`Credential::is_exclusive`]),
    /// so a non-exclusive primary with an `aws`/`gcp` fallback still counts —
    /// otherwise such a fallback could resolve at startup and be applied
    /// alongside other entries. Any number of header-injecting (`bearer` /
    /// `header`) entries may otherwise be combined.
    pub fn validate(&self) -> Result<(), CredentialError> {
        for credential in &self.0 {
            credential.validate()?;
        }
        let has_exclusive = self.0.iter().any(Credential::is_exclusive);
        if has_exclusive && self.0.len() > 1 {
            return Err(CredentialError::SdkCredentialNotExclusive);
        }
        Ok(())
    }
}

impl CredentialKind {
    /// Returns `true` if this kind takes over request authentication wholesale
    /// (`aws` SigV4 signing / `gcp` ADC) and so cannot be combined with other
    /// credentials. The header-injecting (`bearer` / `header`) and `none` kinds
    /// are stackable.
    ///
    /// The exhaustive match means adding a new [`CredentialKind`] forces an
    /// explicit decision here rather than silently defaulting to stackable.
    /// See [`Credential::is_exclusive`] for chain-aware checking.
    pub fn is_exclusive(&self) -> bool {
        match self {
            CredentialKind::Aws(_) | CredentialKind::Gcp(_) => true,
            CredentialKind::None(_) | CredentialKind::Bearer(_) | CredentialKind::Header(_) => {
                false
            }
        }
    }

    /// Validates this single credential kind. See [`Credential::validate`] for
    /// chain-aware validation.
    pub fn validate(&self) -> Result<(), CredentialError> {
        match self {
            CredentialKind::Aws(aws) => match (&aws.access_key_id, &aws.secret_access_key) {
                (Some(_), None) => Err(CredentialError::AwsPartialKeys(
                    "`access_key_id` requires `secret_access_key`".to_owned(),
                )),
                (None, Some(_)) => Err(CredentialError::AwsPartialKeys(
                    "`secret_access_key` requires `access_key_id`".to_owned(),
                )),
                (None, None) if aws.session_token.is_some() => {
                    Err(CredentialError::AwsPartialKeys(
                        "`session_token` requires `access_key_id` and `secret_access_key`"
                            .to_owned(),
                    ))
                }
                _ => Ok(()),
            },
            CredentialKind::None(_)
            | CredentialKind::Bearer(_)
            | CredentialKind::Header(_)
            | CredentialKind::Gcp(_) => Ok(()),
        }
    }
}

impl NoneCred {
    /// Resolves to [`ResolvedCredentialKind::None`]. Infallible.
    pub fn resolve(&self) -> ResolvedCredentialKind {
        ResolvedCredentialKind::None
    }
}

impl BearerCred {
    /// Reads the bearer token from the configured source and assembles the
    /// `Authorization: Bearer <token>` header.
    ///
    /// For a `dynamic::<name>` source, returns a [`ResolvedCredentialKind::Dynamic`]
    /// marker instead — the actual token is fetched from the request's
    /// `nanogateway-dynamic-<name>` header at proxy time.
    pub fn resolve(&self, env: &impl EnvSource) -> Result<ResolvedCredentialKind, CredentialError> {
        if let CredentialSource::Dynamic(name) = &self.source {
            return Ok(ResolvedCredentialKind::Dynamic {
                inbound_header_name: format!("{DYNAMIC_HEADER_PREFIX}{name}"),
                outbound_header: "Authorization".to_owned(),
                value_prefix: "Bearer ".to_owned(),
            });
        }
        let token = resolve_source(&self.source, env)?;
        Ok(ResolvedCredentialKind::Header {
            value: SecretString::from(format!("Bearer {token}")),
            header: "Authorization".to_owned(),
        })
    }
}

impl HeaderCred {
    /// Reads the value from the configured source and validates the header
    /// name at startup so invalid names fail fast rather than causing runtime
    /// errors on every request.
    ///
    /// For a `dynamic::<name>` source, returns a [`ResolvedCredentialKind::Dynamic`]
    /// marker instead — the actual value is fetched from the request's
    /// `nanogateway-dynamic-<name>` header at proxy time.
    pub fn resolve(&self, env: &impl EnvSource) -> Result<ResolvedCredentialKind, CredentialError> {
        let header_name = HeaderName::try_from(self.header.as_str()).map_err(|_| {
            CredentialError::InvalidHeaderName {
                header: self.header.clone(),
            }
        })?;
        if let CredentialSource::Dynamic(name) = &self.source {
            return Ok(ResolvedCredentialKind::Dynamic {
                inbound_header_name: format!("{DYNAMIC_HEADER_PREFIX}{name}"),
                outbound_header: header_name.to_string(),
                value_prefix: String::new(),
            });
        }
        let value = resolve_source(&self.source, env)?;
        Ok(ResolvedCredentialKind::Header {
            value: SecretString::from(value),
            header: header_name.to_string(),
        })
    }
}

/// Resolves a *startup-time* credential source (`env::` or `file::`).
/// `dynamic::` sources are intentionally rejected here — they are resolved
/// per-request by the proxy and should never reach this function. Reaching
/// it would mean a `BearerCred` / `HeaderCred` resolver forgot to special-case
/// `CredentialSource::Dynamic` before calling through.
fn resolve_source(
    source: &CredentialSource,
    env: &impl EnvSource,
) -> Result<String, CredentialError> {
    match source {
        CredentialSource::Env(var_name) => {
            env.get_dynamic(var_name)
                .ok_or_else(|| CredentialError::EnvVarNotFound {
                    var_name: var_name.clone(),
                })
        }
        CredentialSource::File(path) => {
            let contents =
                std::fs::read_to_string(path).map_err(|err| CredentialError::FileReadFailed {
                    path: path.clone(),
                    reason: err.to_string(),
                })?;
            Ok(contents.trim_end().to_owned())
        }
        CredentialSource::Dynamic(name) => Err(CredentialError::Other(format!(
            "internal error: dynamic source `{name}` reached resolve_source — \
             dynamic credentials are resolved per-request, not at startup",
        ))),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CredentialError {
    #[error("environment variable `{var_name}` not found")]
    EnvVarNotFound { var_name: String },
    #[error("failed to read credential from `{}`: {reason}", path.display())]
    FileReadFailed { path: PathBuf, reason: String },
    #[error("`file::` credential source is not yet supported for {service}")]
    FileSourceUnsupported { service: &'static str },
    #[error("invalid HTTP header name: `{header}`")]
    InvalidHeaderName { header: String },
    #[error("invalid AWS credential configuration: {0}")]
    AwsPartialKeys(String),
    #[error(
        "an `aws` or `gcp` credential (including one reachable via a fallback chain) must be the only entry in `credentials`"
    )]
    SdkCredentialNotExclusive,
    #[error("AWS credential resolution error: {0}")]
    AwsResolve(String),
    #[error("GCP credential resolution error: {0}")]
    GcpResolve(String),
    #[error("{0}")]
    Other(String),
}

/// Where a credential value is loaded from.
///
/// Uses a `prefix::value` string format:
/// - `"env::MY_API_KEY"` → read from the `MY_API_KEY` environment variable
///   (resolved once at startup)
/// - `"file::/etc/secrets/api_key"` → read the credential from a file on
///   disk (resolved once at startup; trailing whitespace/newline stripped)
/// - `"dynamic::api_key"` → read from the inbound request's
///   `NANOGATEWAY-DYNAMIC-<name>` header (resolved per-request). Lets clients
///   supply their own provider credential on each request — useful for
///   multi-tenant deployments where each tenant's secret stays out of the
///   gateway's startup environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialSource {
    Env(String),
    File(PathBuf),
    Dynamic(String),
}

const ENV_PREFIX: &str = "env::";
const FILE_PREFIX: &str = "file::";
const DYNAMIC_PREFIX: &str = "dynamic::";

/// HTTP header prefix the gateway looks for at request time when a
/// credential's source is `dynamic::<name>`. The full header is
/// `nanogateway-dynamic-<name>` (HTTP case-insensitive); the suffix
/// after the prefix must match the name in the credential config.
pub const DYNAMIC_HEADER_PREFIX: &str = "nanogateway-dynamic-";

impl CredentialSource {
    fn parse(s: &str) -> Result<Self, String> {
        if let Some(var_name) = s.strip_prefix(ENV_PREFIX) {
            if var_name.is_empty() {
                return Err("`env::` source requires a variable name".to_owned());
            }
            Ok(CredentialSource::Env(var_name.to_owned()))
        } else if let Some(path) = s.strip_prefix(FILE_PREFIX) {
            if path.is_empty() {
                return Err("`file::` source requires a path".to_owned());
            }
            Ok(CredentialSource::File(PathBuf::from(path)))
        } else if let Some(name) = s.strip_prefix(DYNAMIC_PREFIX) {
            if name.is_empty() {
                return Err("`dynamic::` source requires a name".to_owned());
            }
            // The name becomes part of the HTTP header suffix
            // `nanogateway-dynamic-<name>`. Reject characters that aren't
            // valid in a header name (per RFC 7230 §3.2.6) so startup
            // surfaces the misconfiguration rather than runtime
            // `HeaderName::from_bytes` failures inside the per-request hot
            // path.
            if !name.bytes().all(is_valid_dynamic_name_byte) {
                return Err(format!(
                    "`dynamic::` name must be ASCII alphanumeric, `_`, or `-`: `{name}`",
                ));
            }
            Ok(CredentialSource::Dynamic(name.to_owned()))
        } else {
            Err(format!("unknown credential source: `{s}`"))
        }
    }
}

/// Per RFC 7230 §3.2.6, header field names are `tchar`s. We use a narrower
/// subset (ASCII alphanumeric + `-` + `_`) because the dynamic name lives
/// inside a header *suffix* that operators eyeball and clients send
/// verbatim — staying inside the common subset avoids any case-folding
/// or normalization weirdness across HTTP stacks.
fn is_valid_dynamic_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

impl fmt::Display for CredentialSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CredentialSource::Env(var) => write!(f, "{ENV_PREFIX}{var}"),
            CredentialSource::File(path) => write!(f, "{FILE_PREFIX}{}", path.display()),
            CredentialSource::Dynamic(name) => write!(f, "{DYNAMIC_PREFIX}{name}"),
        }
    }
}

impl<'de> Deserialize<'de> for CredentialSource {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        CredentialSource::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// A value that is either a literal string or an env-var reference.
///
/// - `"env::SOME_VAR"` → read from the `SOME_VAR` environment variable
/// - `"some-literal"` → literal value (interpreted by the consumer)
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiteralOrCredentialSource {
    Literal(String),
    Env(String),
}

impl LiteralOrCredentialSource {
    fn parse(s: &str) -> Self {
        if let Some(var_name) = s.strip_prefix(ENV_PREFIX) {
            LiteralOrCredentialSource::Env(var_name.to_owned())
        } else {
            LiteralOrCredentialSource::Literal(s.to_owned())
        }
    }
}

impl fmt::Display for LiteralOrCredentialSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LiteralOrCredentialSource::Literal(val) => write!(f, "{val}"),
            LiteralOrCredentialSource::Env(var) => write!(f, "{ENV_PREFIX}{var}"),
        }
    }
}

impl<'de> Deserialize<'de> for LiteralOrCredentialSource {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Ok(LiteralOrCredentialSource::parse(&s))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stand-in [`EnvSource`] for tests: every lookup returns `None`, so any
    /// accidental env read surfaces as `EnvVarNotFound` instead of silently
    /// picking up a real process env var.
    struct EmptyEnv;

    impl EnvSource for EmptyEnv {
        fn get(&self, _: crate::env::EnvKey) -> Option<String> {
            None
        }
        fn get_dynamic(&self, _: &str) -> Option<String> {
            None
        }
    }

    #[test]
    fn test_parse_env_source() {
        let source = CredentialSource::parse("env::MY_API_KEY").expect("valid");
        assert_eq!(source, CredentialSource::Env("MY_API_KEY".into()));
    }

    #[test]
    fn test_parse_env_source_empty_var() {
        assert!(CredentialSource::parse("env::").is_err());
    }

    #[test]
    fn test_parse_unknown_prefix() {
        assert!(CredentialSource::parse("http::foo").is_err());
    }

    #[test]
    fn test_parse_no_prefix() {
        assert!(CredentialSource::parse("just_a_string").is_err());
    }

    #[test]
    fn test_parse_file_source() {
        let source = CredentialSource::parse("file::/etc/secrets/api_key").expect("valid");
        assert_eq!(
            source,
            CredentialSource::File(PathBuf::from("/etc/secrets/api_key"))
        );
    }

    #[test]
    fn test_parse_dynamic_source() {
        let source = CredentialSource::parse("dynamic::api_key").expect("valid");
        assert_eq!(source, CredentialSource::Dynamic("api_key".to_owned()));
    }

    #[test]
    fn test_parse_dynamic_source_empty_name() {
        let err = CredentialSource::parse("dynamic::").expect_err("should reject empty name");
        assert!(err.contains("requires a name"), "got: {err}");
    }

    #[test]
    fn test_parse_dynamic_source_rejects_invalid_chars() {
        // The name forms an HTTP header suffix. Reject characters that
        // would cause runtime `HeaderName::from_bytes` failures or
        // ambiguous case-folding (spaces, slashes, dots, etc.).
        for bad in &[
            "dynamic::has space",
            "dynamic::has/slash",
            "dynamic::has.dot",
            "dynamic::has:colon",
            "dynamic::ünicode",
        ] {
            assert!(
                CredentialSource::parse(bad).is_err(),
                "expected `{bad}` to be rejected",
            );
        }
    }

    #[test]
    fn test_parse_dynamic_source_accepts_alphanumeric_dash_underscore() {
        for good in &[
            "dynamic::api_key",
            "dynamic::API-KEY-V2",
            "dynamic::a",
            "dynamic::tenant_42_secret",
        ] {
            CredentialSource::parse(good)
                .unwrap_or_else(|e| panic!("expected `{good}` to parse, got: {e}"));
        }
    }

    #[test]
    fn test_display_dynamic() {
        assert_eq!(
            CredentialSource::Dynamic("api_key".into()).to_string(),
            "dynamic::api_key",
        );
    }

    #[test]
    fn test_parse_file_source_empty_path() {
        assert!(CredentialSource::parse("file::").is_err());
    }

    #[test]
    fn test_display_env() {
        assert_eq!(
            CredentialSource::Env("MY_KEY".into()).to_string(),
            "env::MY_KEY"
        );
    }

    #[test]
    fn test_display_file() {
        assert_eq!(
            CredentialSource::File(PathBuf::from("/etc/secrets/api_key")).to_string(),
            "file::/etc/secrets/api_key"
        );
    }

    #[test]
    fn test_resolve_file_reads_and_trims() {
        use std::io::Write;
        let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
        tmp.write_all(b"my-secret\n\n").expect("write secret");
        let source = CredentialSource::File(tmp.path().to_path_buf());
        let resolved = resolve_source(&source, &EmptyEnv).expect("resolve");
        assert_eq!(resolved, "my-secret");
    }

    #[test]
    fn test_resolve_file_missing() {
        let missing = PathBuf::from("/nonexistent/path/that/should/not/exist/credential");
        let source = CredentialSource::File(missing.clone());
        let err = resolve_source(&source, &EmptyEnv).expect_err("should fail");
        match err {
            CredentialError::FileReadFailed { path, .. } => {
                assert_eq!(path, missing);
            }
            other => panic!("expected FileReadFailed, got {other:?}"),
        }
    }

    #[test]
    fn test_deserialize_credential_none() {
        let toml_str = r#"type = "none""#;
        let cred: Credential = toml::from_str(toml_str).expect("deserialize");
        assert!(matches!(cred.kind, CredentialKind::None(_)));
        assert!(cred.fallback.is_none());
    }

    #[test]
    fn test_deserialize_credential_bearer() {
        let toml_str = r#"
            type = "bearer"
            source = "env::MY_API_KEY"
        "#;
        let cred: Credential = toml::from_str(toml_str).expect("deserialize");
        match cred.kind {
            CredentialKind::Bearer(b) => {
                assert_eq!(b.source, CredentialSource::Env("MY_API_KEY".into()));
            }
            _ => panic!("expected Bearer"),
        }
        assert!(cred.fallback.is_none());
    }

    #[test]
    fn test_deserialize_credential_header() {
        let toml_str = r#"
            type = "header"
            source = "env::ANTHROPIC_API_KEY"
            header = "X-API-Key"
        "#;
        let cred: Credential = toml::from_str(toml_str).expect("deserialize");
        match cred.kind {
            CredentialKind::Header(h) => {
                assert_eq!(h.source, CredentialSource::Env("ANTHROPIC_API_KEY".into()));
                assert_eq!(h.header, "X-API-Key");
            }
            _ => panic!("expected Header"),
        }
    }

    #[test]
    fn test_bearer_resolve_dynamic_produces_dynamic_marker() {
        // A `dynamic::` source can't be eagerly resolved at startup;
        // BearerCred should return a `Dynamic` marker the proxy walks at
        // request time.
        let cred = BearerCred {
            source: CredentialSource::Dynamic("openai_key".to_owned()),
        };
        match cred.resolve(&EmptyEnv).expect("resolve") {
            ResolvedCredentialKind::Dynamic {
                inbound_header_name,
                outbound_header,
                value_prefix,
            } => {
                // Inbound name is pre-formatted at startup so the
                // request-time path doesn't allocate the lookup key.
                assert_eq!(inbound_header_name, "nanogateway-dynamic-openai_key");
                // BearerCred always injects into Authorization.
                assert_eq!(outbound_header, "Authorization");
                // The "Bearer " framing prepends the inbound secret.
                assert_eq!(value_prefix, "Bearer ");
            }
            other => panic!("expected Dynamic, got {other:?}"),
        }
    }

    #[test]
    fn test_header_resolve_dynamic_produces_dynamic_marker() {
        // HeaderCred passes the operator-set outbound header verbatim,
        // with an empty `value_prefix` (the inbound value is injected as-is).
        let cred = HeaderCred {
            source: CredentialSource::Dynamic("tenant_key".to_owned()),
            header: "X-API-Key".to_owned(),
        };
        match cred.resolve(&EmptyEnv).expect("resolve") {
            ResolvedCredentialKind::Dynamic {
                inbound_header_name,
                outbound_header,
                value_prefix,
            } => {
                assert_eq!(inbound_header_name, "nanogateway-dynamic-tenant_key");
                assert_eq!(outbound_header, "x-api-key");
                assert_eq!(value_prefix, "");
            }
            other => panic!("expected Dynamic, got {other:?}"),
        }
    }

    #[test]
    fn test_header_resolve_dynamic_validates_outbound_header_name() {
        // Even with a dynamic source, the *outbound* header name must
        // be valid — the operator misconfigured the upstream header,
        // not the inbound credential, so we want this to fail fast.
        let cred = HeaderCred {
            source: CredentialSource::Dynamic("api_key".to_owned()),
            header: "bad header name with spaces".to_owned(),
        };
        let err = cred
            .resolve(&EmptyEnv)
            .expect_err("invalid outbound header");
        assert!(
            matches!(err, CredentialError::InvalidHeaderName { .. }),
            "got: {err:?}",
        );
    }

    #[test]
    fn test_deserialize_credential_bearer_dynamic_via_toml() {
        // End-to-end through the TOML deserializer: operator writes
        // `source = "dynamic::api_key"` and gets a Dynamic-sourced
        // BearerCred that resolves cleanly with no env / file
        // dependency.
        let toml_str = r#"
            type = "bearer"
            source = "dynamic::api_key"
        "#;
        let cred: Credential = toml::from_str(toml_str).expect("deserialize");
        match &cred.kind {
            CredentialKind::Bearer(b) => {
                assert_eq!(b.source, CredentialSource::Dynamic("api_key".to_owned()));
            }
            other => panic!("expected Bearer, got {other:?}"),
        }
        let CredentialKind::Bearer(b) = cred.kind else {
            panic!("expected Bearer after TOML round-trip");
        };
        assert!(matches!(
            b.resolve(&EmptyEnv),
            Ok(ResolvedCredentialKind::Dynamic { .. })
        ));
    }

    #[test]
    fn test_resolve_source_rejects_dynamic_at_startup() {
        // `resolve_source` is the startup-time path. A `Dynamic` source
        // reaching it is a bug in the caller (BearerCred/HeaderCred should
        // intercept first). Surface as an Other error so the misuse is
        // visible.
        let source = CredentialSource::Dynamic("api_key".to_owned());
        let err = resolve_source(&source, &EmptyEnv).expect_err("dynamic at startup");
        assert!(
            matches!(err, CredentialError::Other(ref msg) if msg.contains("dynamic")),
            "got: {err:?}",
        );
    }

    // ---------- credential_header() per-request resolution ----------

    fn dynamic_bearer_marker() -> ResolvedCredentialKind {
        // The shape `BearerCred { source: dynamic::api_key }` resolves
        // to at startup. Hand-built here to avoid the indirection
        // through `resolve()` in the resolver tests.
        ResolvedCredentialKind::Dynamic {
            inbound_header_name: "nanogateway-dynamic-api_key".to_owned(),
            outbound_header: "Authorization".to_owned(),
            value_prefix: "Bearer ".to_owned(),
        }
    }

    #[test]
    fn test_credential_header_dynamic_injects_with_prefix_framing() {
        let marker = dynamic_bearer_marker();
        let mut headers = HeaderMap::new();
        headers.insert("nanogateway-dynamic-api_key", "sk-secret".parse().unwrap());
        match credential_header(&marker, &headers) {
            CredentialResolution::Inject(name, value) => {
                assert_eq!(name, "Authorization");
                assert_eq!(value, "Bearer sk-secret");
            }
            other => panic!("expected Inject, got {other:?}"),
        }
    }

    #[test]
    fn test_credential_header_dynamic_missing_header_returns_missing() {
        let marker = dynamic_bearer_marker();
        let headers = HeaderMap::new();
        match credential_header(&marker, &headers) {
            CredentialResolution::MissingDynamic { header_name } => {
                assert_eq!(header_name, "nanogateway-dynamic-api_key");
            }
            other => panic!("expected MissingDynamic, got {other:?}"),
        }
    }

    #[test]
    fn test_credential_header_dynamic_non_ascii_value_returns_invalid_not_missing() {
        // The bug this test pins: header present, but value contains
        // bytes `HeaderValue::to_str` rejects (non-visible-ASCII). A
        // previous version of `credential_header` collapsed this into
        // `MissingDynamic`, so the client got a 401 saying "missing"
        // for a header they *did* send. The fix surfaces it as
        // `InvalidDynamic` so the caller can return 400 instead.
        let marker = dynamic_bearer_marker();
        let mut headers = HeaderMap::new();
        // 0x80 is outside HTTP-visible ASCII; HeaderValue allows it
        // (per RFC 7230 §3.2.6 obsolete-text rule) but `to_str` doesn't.
        let raw = http::HeaderValue::from_bytes(b"sk-\x80-secret").unwrap();
        headers.insert("nanogateway-dynamic-api_key", raw);
        match credential_header(&marker, &headers) {
            CredentialResolution::InvalidDynamic { header_name } => {
                assert_eq!(header_name, "nanogateway-dynamic-api_key");
            }
            other => panic!("expected InvalidDynamic, got {other:?}"),
        }
    }

    #[test]
    fn test_credential_header_static_header_passthrough() {
        // Static `Header` kind ignores inbound headers entirely.
        let marker = ResolvedCredentialKind::Header {
            value: SecretString::from("Bearer my-static-key".to_owned()),
            header: "Authorization".to_owned(),
        };
        let headers = HeaderMap::new();
        match credential_header(&marker, &headers) {
            CredentialResolution::Inject(name, value) => {
                assert_eq!(name, "Authorization");
                assert_eq!(value, "Bearer my-static-key");
            }
            other => panic!("expected Inject, got {other:?}"),
        }
    }

    #[test]
    fn test_credential_header_none_returns_none() {
        let marker = ResolvedCredentialKind::None;
        let headers = HeaderMap::new();
        assert!(matches!(
            credential_header(&marker, &headers),
            CredentialResolution::None
        ));
    }

    #[test]
    fn test_deserialize_credential_header_missing_header() {
        let toml_str = r#"
            type = "header"
            source = "env::ANTHROPIC_API_KEY"
        "#;
        assert!(toml::from_str::<Credential>(toml_str).is_err());
    }

    #[test]
    fn test_deserialize_credential_header_missing_source() {
        let toml_str = r#"
            type = "header"
            header = "X-API-Key"
        "#;
        assert!(toml::from_str::<Credential>(toml_str).is_err());
    }

    #[test]
    fn test_deserialize_credential_bearer_missing_source() {
        let toml_str = r#"type = "bearer""#;
        assert!(toml::from_str::<Credential>(toml_str).is_err());
    }

    #[test]
    fn test_deserialize_credential_unknown_type() {
        let toml_str = r#"type = "api_key""#;
        assert!(toml::from_str::<Credential>(toml_str).is_err());
    }

    #[test]
    fn test_credential_default_is_none() {
        let cred = Credential::default();
        assert!(matches!(cred.kind, CredentialKind::None(_)));
        assert!(cred.fallback.is_none());
    }

    #[test]
    fn test_deserialize_credential_aws_env() {
        let toml_str = r#"
            type = "aws"
            access_key_id = "env::AWS_ACCESS_KEY_ID"
            secret_access_key = "env::AWS_SECRET_ACCESS_KEY"
            service_name = "bedrock"
            service_subdomain = "bedrock-runtime"
        "#;
        let cred: Credential = toml::from_str(toml_str).expect("deserialize");
        match &cred.kind {
            CredentialKind::Aws(aws) => {
                assert_eq!(
                    aws.access_key_id,
                    Some(CredentialSource::Env("AWS_ACCESS_KEY_ID".into()))
                );
                assert_eq!(
                    aws.secret_access_key,
                    Some(CredentialSource::Env("AWS_SECRET_ACCESS_KEY".into()))
                );
                assert!(aws.session_token.is_none());
                assert_eq!(aws.service_name, "bedrock");
            }
            other => panic!("expected Aws, got {other:?}"),
        }
        cred.validate().expect("validation should pass");
    }

    #[test]
    fn test_deserialize_credential_aws_env_with_session_token() {
        let toml_str = r#"
            type = "aws"
            access_key_id = "env::AWS_ACCESS_KEY_ID"
            secret_access_key = "env::AWS_SECRET_ACCESS_KEY"
            session_token = "env::AWS_SESSION_TOKEN"
            service_name = "bedrock"
            service_subdomain = "bedrock-runtime"
        "#;
        let cred: Credential = toml::from_str(toml_str).expect("deserialize");
        match &cred.kind {
            CredentialKind::Aws(aws) => {
                assert_eq!(
                    aws.session_token,
                    Some(CredentialSource::Env("AWS_SESSION_TOKEN".into()))
                );
            }
            other => panic!("expected Aws, got {other:?}"),
        }
        cred.validate().expect("validation should pass");
    }

    #[test]
    fn test_deserialize_credential_aws_rejects_region_field() {
        // `region` was removed; the field now triggers `deny_unknown_fields`.
        let toml_str = r#"
            type = "aws"
            access_key_id = "env::AWS_ACCESS_KEY_ID"
            secret_access_key = "env::AWS_SECRET_ACCESS_KEY"
            region = "us-east-1"
            service_name = "bedrock"
            service_subdomain = "bedrock-runtime"
        "#;
        let err = toml::from_str::<Credential>(toml_str).unwrap_err();
        assert!(
            err.to_string().contains("unknown field `region`"),
            "expected unknown-field error on `region`, got: {err}"
        );
    }

    #[test]
    fn test_deserialize_credential_aws_sdk() {
        let toml_str = r#"
            type = "aws"
            service_name = "bedrock"
            service_subdomain = "bedrock-runtime"
        "#;
        let cred: Credential = toml::from_str(toml_str).expect("deserialize");
        match &cred.kind {
            CredentialKind::Aws(aws) => {
                assert!(aws.access_key_id.is_none());
                assert!(aws.secret_access_key.is_none());
                assert!(aws.session_token.is_none());
                assert_eq!(aws.service_name, "bedrock");
            }
            other => panic!("expected Aws, got {other:?}"),
        }
        cred.validate().expect("validation should pass");
    }

    #[test]
    fn test_credential_aws_validate_partial_access_key_only() {
        let toml_str = r#"
            type = "aws"
            access_key_id = "env::AWS_ACCESS_KEY_ID"
            service_name = "bedrock"
            service_subdomain = "bedrock-runtime"
        "#;
        let cred: Credential = toml::from_str(toml_str).expect("deserialize");
        let err = cred.validate().unwrap_err();
        assert!(
            err.to_string().contains("secret_access_key"),
            "expected error about secret_access_key, got: {err}"
        );
    }

    #[test]
    fn test_credential_aws_validate_partial_secret_key_only() {
        let toml_str = r#"
            type = "aws"
            secret_access_key = "env::AWS_SECRET_ACCESS_KEY"
            service_name = "bedrock"
            service_subdomain = "bedrock-runtime"
        "#;
        let cred: Credential = toml::from_str(toml_str).expect("deserialize");
        let err = cred.validate().unwrap_err();
        assert!(
            err.to_string().contains("access_key_id"),
            "expected error about access_key_id, got: {err}"
        );
    }

    #[test]
    fn test_credential_aws_validate_session_token_without_keys() {
        let toml_str = r#"
            type = "aws"
            session_token = "env::AWS_SESSION_TOKEN"
            service_name = "bedrock"
            service_subdomain = "bedrock-runtime"
        "#;
        let cred: Credential = toml::from_str(toml_str).expect("deserialize");
        let err = cred.validate().unwrap_err();
        assert!(
            err.to_string().contains("session_token"),
            "expected error about session_token, got: {err}"
        );
    }

    #[test]
    fn test_credential_aws_missing_service() {
        let toml_str = r#"
            type = "aws"
        "#;
        assert!(toml::from_str::<Credential>(toml_str).is_err());
    }

    #[test]
    fn test_credential_aws_is_aws() {
        let toml_str = r#"
            type = "aws"
            service_name = "bedrock"
            service_subdomain = "bedrock-runtime"
        "#;
        let cred: Credential = toml::from_str(toml_str).expect("deserialize");
        assert!(cred.is_aws());
        assert!(!Credential::default().is_aws());
    }

    #[test]
    fn test_deserialize_credential_gcp_zero_config() {
        let toml_str = r#"
            type = "gcp"
        "#;
        let cred: Credential = toml::from_str(toml_str).expect("deserialize");
        match &cred.kind {
            CredentialKind::Gcp(gcp) => {
                assert!(gcp.credentials_file.is_none());
                assert!(gcp.scopes.is_none());
                assert!(gcp.quota_project.is_none());
            }
            other => panic!("expected Gcp, got {other:?}"),
        }
        cred.validate().expect("validation should pass");
    }

    #[test]
    fn test_deserialize_credential_gcp_full() {
        let toml_str = r#"
            type = "gcp"
            credentials_file = "/secrets/sa.json"
            scopes = ["https://www.googleapis.com/auth/cloud-platform"]
            quota_project = "my-billing-project"
        "#;
        let cred: Credential = toml::from_str(toml_str).expect("deserialize");
        match &cred.kind {
            CredentialKind::Gcp(gcp) => {
                assert_eq!(
                    gcp.credentials_file.as_deref(),
                    Some(std::path::Path::new("/secrets/sa.json"))
                );
                assert_eq!(
                    gcp.scopes.as_deref(),
                    Some(&["https://www.googleapis.com/auth/cloud-platform".to_owned()][..])
                );
                assert_eq!(
                    gcp.quota_project,
                    Some(LiteralOrCredentialSource::Literal(
                        "my-billing-project".to_owned()
                    ))
                );
            }
            other => panic!("expected Gcp, got {other:?}"),
        }
    }

    #[test]
    fn test_deserialize_credential_gcp_quota_project_from_env() {
        let toml_str = r#"
            type = "gcp"
            quota_project = "env::GCP_QUOTA_PROJECT"
        "#;
        let cred: Credential = toml::from_str(toml_str).expect("deserialize");
        match &cred.kind {
            CredentialKind::Gcp(gcp) => {
                assert_eq!(
                    gcp.quota_project,
                    Some(LiteralOrCredentialSource::Env(
                        "GCP_QUOTA_PROJECT".to_owned()
                    ))
                );
            }
            other => panic!("expected Gcp, got {other:?}"),
        }
    }

    #[test]
    fn test_credential_gcp_is_gcp() {
        let cred: Credential = toml::from_str(r#"type = "gcp""#).expect("deserialize");
        assert!(cred.is_gcp());
        assert!(!cred.is_aws());
        assert!(!Credential::default().is_gcp());
    }

    #[test]
    fn test_credential_gcp_rejects_unknown_field() {
        let toml_str = r#"type = "gcp"
location = "us-central1"
"#;
        let err = toml::from_str::<Credential>(toml_str).unwrap_err();
        assert_eq!(
            err.to_string(),
            "TOML parse error at line 1, column 1\n  \
             |\n\
             1 | type = \"gcp\"\n  \
             | ^\n\
             unknown field `location`, expected one of `credentials_file`, `scopes`, `quota_project`\n",
        );
    }

    #[test]
    fn test_credential_bearer_rejects_unknown_field() {
        let toml_str = r#"type = "bearer"
source = "env::API_KEY"
header = "Authorization"
"#;
        let err = toml::from_str::<Credential>(toml_str).unwrap_err();
        assert_eq!(
            err.to_string(),
            "TOML parse error at line 1, column 1\n  \
             |\n\
             1 | type = \"bearer\"\n  \
             | ^\n\
             unknown field `header`, expected `source`\n",
        );
    }

    #[test]
    fn test_credential_header_rejects_unknown_field() {
        let toml_str = r#"type = "header"
source = "env::API_KEY"
header = "X-API-Key"
extra = "nope"
"#;
        let err = toml::from_str::<Credential>(toml_str).unwrap_err();
        assert_eq!(
            err.to_string(),
            "TOML parse error at line 1, column 1\n  \
             |\n\
             1 | type = \"header\"\n  \
             | ^\n\
             unknown field `extra`, expected `source` or `header`\n",
        );
    }

    #[test]
    fn test_credential_none_rejects_unknown_field() {
        let toml_str = r#"type = "none"
source = "env::API_KEY"
"#;
        let err = toml::from_str::<Credential>(toml_str).unwrap_err();
        assert_eq!(
            err.to_string(),
            "TOML parse error at line 1, column 1\n  \
             |\n\
             1 | type = \"none\"\n  \
             | ^\n\
             unknown field `source`, there are no fields\n",
        );
    }

    #[test]
    fn test_credential_aws_rejects_unknown_field() {
        let toml_str = r#"type = "aws"
service_name = "bedrock"
service_subdomain = "bedrock-runtime"
unexpected = true
"#;
        let err = toml::from_str::<Credential>(toml_str).unwrap_err();
        assert_eq!(
            err.to_string(),
            "TOML parse error at line 1, column 1\n  \
             |\n\
             1 | type = \"aws\"\n  \
             | ^\n\
             unknown field `unexpected`, expected one of `access_key_id`, `secret_access_key`, `session_token`, `service_name`, `service_subdomain`\n",
        );
    }

    #[test]
    fn test_credential_fallback_propagates_unknown_field_error() {
        // The fallback level itself is a `Credential` and gets the same
        // strict validation.
        let toml_str = r#"type = "bearer"
source = "env::PRIMARY"

[fallback]
type = "bearer"
source = "env::FALLBACK"
mystery = "boom"
"#;
        let err = toml::from_str::<Credential>(toml_str).unwrap_err();
        assert_eq!(
            err.to_string(),
            "TOML parse error at line 4, column 1\n  \
             |\n\
             4 | [fallback]\n  \
             | ^^^^^^^^^^\n\
             unknown field `mystery`, expected `source`\n",
        );
    }

    #[test]
    fn test_credential_deeply_nested_fallback_rejects_unknown_field() {
        // Unknown field two levels deep — the recursion through `Box<Credential>`
        // means every level of the chain inherits the same strict validation.
        let toml_str = r#"type = "bearer"
source = "env::PRIMARY"

[fallback]
type = "bearer"
source = "env::SECOND"

[fallback.fallback]
type = "header"
source = "env::THIRD"
header = "X-API-Key"
stowaway = "rejected"
"#;
        let err = toml::from_str::<Credential>(toml_str).unwrap_err();
        assert_eq!(
            err.to_string(),
            "TOML parse error at line 8, column 1\n  \
             |\n\
             8 | [fallback.fallback]\n  \
             | ^^^^^^^^^^^^^^^^^^^\n\
             unknown field `stowaway`, expected `source` or `header`\n",
        );
    }

    #[test]
    fn test_credential_deeply_nested_fallback_rejects_unknown_field_in_aws() {
        // Same as above but the offending level is an `aws` variant deeper in
        // the chain, to cover a different inner-struct's `deny_unknown_fields`.
        let toml_str = r#"type = "none"

[fallback]
type = "bearer"
source = "env::TOKEN"

[fallback.fallback]
type = "aws"
service_name = "bedrock"
service_subdomain = "bedrock-runtime"
bogus_aws_field = true
"#;
        let err = toml::from_str::<Credential>(toml_str).unwrap_err();
        assert_eq!(
            err.to_string(),
            "TOML parse error at line 7, column 1\n  \
             |\n\
             7 | [fallback.fallback]\n  \
             | ^^^^^^^^^^^^^^^^^^^\n\
             unknown field `bogus_aws_field`, expected one of `access_key_id`, `secret_access_key`, `session_token`, `service_name`, `service_subdomain`\n",
        );
    }

    #[test]
    fn test_credential_rejects_unknown_field_at_outer_alongside_fallback() {
        // Top level has both a valid variant + fallback, plus an unknown
        // sibling. The unknown is at the outer Credential level, not inside
        // any variant or the fallback — should still be rejected because it
        // flatten-routes into the variant's deny_unknown_fields.
        let toml_str = r#"type = "bearer"
source = "env::PRIMARY"
sibling_garbage = "x"

[fallback]
type = "bearer"
source = "env::FALLBACK"
"#;
        let err = toml::from_str::<Credential>(toml_str).unwrap_err();
        assert_eq!(
            err.to_string(),
            "TOML parse error at line 1, column 1\n  \
             |\n\
             1 | type = \"bearer\"\n  \
             | ^\n\
             unknown field `sibling_garbage`, expected `source`\n",
        );
    }

    #[test]
    fn test_deserialize_credential_with_fallback() {
        let toml_str = r#"
            type = "bearer"
            source = "env::PRIMARY_KEY"

            [fallback]
            type = "bearer"
            source = "env::FALLBACK_KEY"
        "#;
        let cred: Credential = toml::from_str(toml_str).expect("deserialize");
        match cred.kind {
            CredentialKind::Bearer(b) => {
                assert_eq!(b.source, CredentialSource::Env("PRIMARY_KEY".into()));
            }
            other => panic!("expected Bearer, got {other:?}"),
        }
        let fb = cred.fallback.expect("fallback present");
        match fb.kind {
            CredentialKind::Bearer(b) => {
                assert_eq!(b.source, CredentialSource::Env("FALLBACK_KEY".into()));
            }
            other => panic!("expected fallback Bearer, got {other:?}"),
        }
        assert!(fb.fallback.is_none());
    }

    #[test]
    fn test_deserialize_credential_nested_fallback_chain() {
        let toml_str = r#"
            type = "bearer"
            source = "env::A"

            [fallback]
            type = "header"
            source = "env::B"
            header = "X-API-Key"

            [fallback.fallback]
            type = "none"
        "#;
        let cred: Credential = toml::from_str(toml_str).expect("deserialize");
        assert!(matches!(cred.kind, CredentialKind::Bearer(_)));
        let fb1 = cred.fallback.expect("first fallback");
        assert!(matches!(fb1.kind, CredentialKind::Header(_)));
        let fb2 = fb1.fallback.expect("second fallback");
        assert!(matches!(fb2.kind, CredentialKind::None(_)));
        assert!(fb2.fallback.is_none());
    }

    #[test]
    fn test_validate_recurses_into_fallback() {
        // Primary is a valid Bearer; fallback is an invalid AWS (partial keys).
        let cred = Credential {
            kind: CredentialKind::Bearer(BearerCred {
                source: CredentialSource::Env("ANY".to_owned()),
            }),
            fallback: Some(Box::new(Credential {
                kind: CredentialKind::Aws(AwsCred {
                    access_key_id: Some(CredentialSource::Env("AK".to_owned())),
                    secret_access_key: None,
                    session_token: None,
                    service_name: "bedrock".to_owned(),
                    service_subdomain: "bedrock-runtime".to_owned(),
                }),
                fallback: None,
            })),
        };
        let err = cred
            .validate()
            .expect_err("fallback validation should fail");
        assert!(matches!(err, CredentialError::AwsPartialKeys(_)));
    }

    /// Parse a single `Credential` from TOML, for assembling `Credentials`
    /// arrays in the tests below.
    fn one(toml_str: &str) -> Credential {
        toml::from_str(toml_str).expect("deserialize credential")
    }

    const AWS_CRED: &str = r#"type = "aws"
service_name = "bedrock"
service_subdomain = "bedrock-runtime""#;

    #[test]
    fn test_credential_is_exclusive() {
        assert!(one(AWS_CRED).is_exclusive());
        assert!(one(r#"type = "gcp""#).is_exclusive());
        assert!(!one("type = \"bearer\"\nsource = \"env::A\"").is_exclusive());
        assert!(!one("type = \"header\"\nsource = \"env::A\"\nheader = \"X-A\"").is_exclusive());
        assert!(!Credential::default().is_exclusive());
    }

    #[test]
    fn test_credential_is_exclusive_walks_fallback_chain() {
        // Non-exclusive primary, but an exclusive kind reachable via fallback:
        // counts as exclusive because it could resolve to AWS at startup.
        let bearer_then_aws = Credential {
            kind: CredentialKind::Bearer(BearerCred {
                source: CredentialSource::Env("A".to_owned()),
            }),
            fallback: Some(Box::new(one(AWS_CRED))),
        };
        assert!(bearer_then_aws.is_exclusive());

        // An all-header chain stays non-exclusive at every level.
        let header_then_bearer = Credential {
            kind: CredentialKind::Header(HeaderCred {
                source: CredentialSource::Env("A".to_owned()),
                header: "X-A".to_owned(),
            }),
            fallback: Some(Box::new(one("type = \"bearer\"\nsource = \"env::B\""))),
        };
        assert!(!header_then_bearer.is_exclusive());
    }

    #[test]
    fn test_credentials_deserialize_array() {
        #[derive(Deserialize)]
        struct Wrap {
            credentials: Credentials,
        }
        let toml_str = r#"
            credentials = [
                { type = "header", source = "env::A", header = "X-A" },
                { type = "bearer", source = "env::B" },
            ]
        "#;
        let wrap: Wrap = toml::from_str(toml_str).expect("deserialize");
        assert_eq!(wrap.credentials.0.len(), 2);
        wrap.credentials.validate().expect("two headers stack");
    }

    #[test]
    fn test_credentials_empty_is_valid() {
        let credentials = Credentials::default();
        assert!(credentials.0.is_empty());
        credentials.validate().expect("empty is valid (no auth)");
    }

    #[test]
    fn test_credentials_multiple_headers_stack() {
        let credentials = Credentials(vec![
            one("type = \"header\"\nsource = \"env::A\"\nheader = \"X-A\""),
            one("type = \"header\"\nsource = \"env::B\"\nheader = \"X-B\""),
            one("type = \"bearer\"\nsource = \"env::C\""),
        ]);
        credentials.validate().expect("header/bearer entries stack");
    }

    #[test]
    fn test_credentials_single_aws_ok() {
        Credentials(vec![one(AWS_CRED)])
            .validate()
            .expect("solo aws is valid");
    }

    #[test]
    fn test_credentials_single_gcp_ok() {
        Credentials(vec![one(r#"type = "gcp""#)])
            .validate()
            .expect("solo gcp is valid");
    }

    #[test]
    fn test_credentials_aws_with_header_rejected() {
        let credentials = Credentials(vec![
            one(AWS_CRED),
            one("type = \"header\"\nsource = \"env::A\"\nheader = \"X-A\""),
        ]);
        assert!(matches!(
            credentials.validate(),
            Err(CredentialError::SdkCredentialNotExclusive)
        ));
    }

    #[test]
    fn test_credentials_exclusive_via_fallback_with_header_rejected() {
        // First entry's primary is a (non-exclusive) bearer, but its fallback
        // is AWS — so it could resolve to an exclusive credential at startup.
        // Combined with a second header entry, the array must be rejected.
        let bearer_then_aws = Credential {
            kind: CredentialKind::Bearer(BearerCred {
                source: CredentialSource::Env("MAYBE_UNSET".to_owned()),
            }),
            fallback: Some(Box::new(one(AWS_CRED))),
        };
        let credentials = Credentials(vec![
            bearer_then_aws,
            one("type = \"header\"\nsource = \"env::K\"\nheader = \"X-API-Key\""),
        ]);
        assert!(matches!(
            credentials.validate(),
            Err(CredentialError::SdkCredentialNotExclusive)
        ));
    }

    #[test]
    fn test_credentials_exclusive_via_fallback_solo_is_ok() {
        // The same bearer→AWS entry is fine on its own (it's the only entry).
        let bearer_then_aws = Credential {
            kind: CredentialKind::Bearer(BearerCred {
                source: CredentialSource::Env("MAYBE_UNSET".to_owned()),
            }),
            fallback: Some(Box::new(one(AWS_CRED))),
        };
        Credentials(vec![bearer_then_aws])
            .validate()
            .expect("a solo entry is valid regardless of its fallback chain");
    }

    #[test]
    fn test_credentials_gcp_with_bearer_rejected() {
        let credentials = Credentials(vec![
            one(r#"type = "gcp""#),
            one("type = \"bearer\"\nsource = \"env::A\""),
        ]);
        assert!(matches!(
            credentials.validate(),
            Err(CredentialError::SdkCredentialNotExclusive)
        ));
    }

    #[test]
    fn test_credentials_two_aws_rejected() {
        let credentials = Credentials(vec![one(AWS_CRED), one(AWS_CRED)]);
        assert!(matches!(
            credentials.validate(),
            Err(CredentialError::SdkCredentialNotExclusive)
        ));
    }

    #[test]
    fn test_credentials_validate_recurses_into_entry_chain() {
        // An entry whose AWS fallback has partial keys fails array validation,
        // confirming per-entry chain validation still runs.
        let credentials = Credentials(vec![Credential {
            kind: CredentialKind::Bearer(BearerCred {
                source: CredentialSource::Env("ANY".to_owned()),
            }),
            fallback: Some(Box::new(Credential {
                kind: CredentialKind::Aws(AwsCred {
                    access_key_id: Some(CredentialSource::Env("AK".to_owned())),
                    secret_access_key: None,
                    session_token: None,
                    service_name: "bedrock".to_owned(),
                    service_subdomain: "bedrock-runtime".to_owned(),
                }),
                fallback: None,
            })),
        }]);
        assert!(matches!(
            credentials.validate(),
            Err(CredentialError::AwsPartialKeys(_))
        ));
    }

    #[test]
    fn test_credentials_dynamic_header_stacks() {
        // A `dynamic::` header entry is just another non-exclusive
        // header-injecting credential, so it stacks with a static bearer.
        let credentials = Credentials(vec![
            one("type = \"header\"\nsource = \"dynamic::tenant_key\"\nheader = \"X-Tenant-Key\""),
            one("type = \"bearer\"\nsource = \"env::SERVICE_TOKEN\""),
        ]);
        credentials
            .validate()
            .expect("dynamic header stacks with bearer");
    }
}
