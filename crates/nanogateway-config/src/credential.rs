use crate::env::EnvSource;
use http::header::HeaderName;
use secrecy::SecretString;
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
    File(FileCred),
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
/// the inbound `Authorization` SigV4 header or a `region_capture_group` named
/// capture in the matching `special_route` regex (if configured) — whichever is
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

/// `type = "file"`: reads a bearer token from a file on disk and injects
/// `Authorization: Bearer <contents>`. Equivalent in wire behavior to
/// `type = "bearer", source = "file::<path>"`, but more ergonomic for the
/// common case of a key file. Trailing whitespace/newline is stripped.
///
/// For non-`Authorization` headers backed by a file, use
/// `type = "header", source = "file::<path>", header = "..."` instead.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileCred {
    pub path: PathBuf,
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
#[derive(Debug)]
pub enum ResolvedCredentialKind {
    None,
    Header { value: SecretString, header: String },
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

impl CredentialKind {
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
            | CredentialKind::File(_)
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
    pub fn resolve(&self, env: &impl EnvSource) -> Result<ResolvedCredentialKind, CredentialError> {
        let token = resolve_source(&self.source, env)?;
        Ok(ResolvedCredentialKind::Header {
            value: SecretString::from(format!("Bearer {token}")),
            header: "Authorization".to_owned(),
        })
    }
}

impl FileCred {
    /// Reads the file at `path`, strips trailing whitespace, and assembles
    /// the `Authorization: Bearer <contents>` header. Shorthand for the common
    /// case of `type = "bearer", source = "file::<path>"`.
    pub fn resolve(&self) -> Result<ResolvedCredentialKind, CredentialError> {
        let contents =
            std::fs::read_to_string(&self.path).map_err(|err| CredentialError::FileReadFailed {
                path: self.path.clone(),
                reason: err.to_string(),
            })?;
        Ok(ResolvedCredentialKind::Header {
            value: SecretString::from(format!("Bearer {}", contents.trim_end())),
            header: "Authorization".to_owned(),
        })
    }
}

impl HeaderCred {
    /// Reads the value from the configured source and validates the header
    /// name at startup so invalid names fail fast rather than causing runtime
    /// errors on every request.
    pub fn resolve(&self, env: &impl EnvSource) -> Result<ResolvedCredentialKind, CredentialError> {
        let header_name = HeaderName::try_from(self.header.as_str()).map_err(|_| {
            CredentialError::InvalidHeaderName {
                header: self.header.clone(),
            }
        })?;
        let value = resolve_source(&self.source, env)?;
        Ok(ResolvedCredentialKind::Header {
            value: SecretString::from(value),
            header: header_name.to_string(),
        })
    }
}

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
/// - `"file::/etc/secrets/api_key"` → read the credential from a file on disk
///   (trailing whitespace/newline is stripped)
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialSource {
    Env(String),
    File(PathBuf),
}

const ENV_PREFIX: &str = "env::";
const FILE_PREFIX: &str = "file::";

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
        } else {
            Err(format!("unknown credential source: `{s}`"))
        }
    }
}

impl fmt::Display for CredentialSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CredentialSource::Env(var) => write!(f, "{ENV_PREFIX}{var}"),
            CredentialSource::File(path) => write!(f, "{FILE_PREFIX}{}", path.display()),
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

    /// Stand-in [`EnvSource`] for tests that exercise the file-source path:
    /// every lookup returns `None`, so any accidental env read surfaces as a
    /// `EnvVarNotFound` instead of silently picking up a real env var.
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
    fn test_deserialize_credential_file() {
        let toml_str = r#"
            type = "file"
            path = "/etc/secrets/openai_key"
        "#;
        let cred: Credential = toml::from_str(toml_str).expect("deserialize");
        match cred.kind {
            CredentialKind::File(f) => {
                assert_eq!(f.path, PathBuf::from("/etc/secrets/openai_key"));
            }
            other => panic!("expected File, got {other:?}"),
        }
        assert!(cred.fallback.is_none());
    }

    #[test]
    fn test_deserialize_credential_file_missing_path() {
        let toml_str = r#"type = "file""#;
        assert!(toml::from_str::<Credential>(toml_str).is_err());
    }

    #[test]
    fn test_credential_file_rejects_unknown_field() {
        let toml_str = r#"type = "file"
path = "/etc/secrets/key"
header = "X-API-Key"
"#;
        let err = toml::from_str::<Credential>(toml_str).unwrap_err();
        assert!(
            err.to_string().contains("unknown field `header`"),
            "expected unknown-field error on `header`, got: {err}"
        );
    }

    #[test]
    fn test_file_cred_resolves_and_trims() {
        use std::io::Write;
        let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
        tmp.write_all(b"sk-test-key\n").expect("write secret");
        let cred = FileCred {
            path: tmp.path().to_path_buf(),
        };
        let resolved = cred.resolve().expect("resolve");
        match resolved {
            ResolvedCredentialKind::Header { value, header } => {
                assert_eq!(header, "Authorization");
                assert_eq!(
                    secrecy::ExposeSecret::expose_secret(&value),
                    "Bearer sk-test-key"
                );
            }
            other => panic!("expected Header, got {other:?}"),
        }
    }

    #[test]
    fn test_file_cred_missing_file_errors() {
        let missing = PathBuf::from("/nonexistent/path/that/should/not/exist/credential");
        let cred = FileCred {
            path: missing.clone(),
        };
        let err = cred.resolve().expect_err("should fail");
        match err {
            CredentialError::FileReadFailed { path, .. } => {
                assert_eq!(path, missing);
            }
            other => panic!("expected FileReadFailed, got {other:?}"),
        }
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
}
