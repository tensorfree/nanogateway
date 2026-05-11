use http::header::HeaderName;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::PathBuf;

/// How the gateway authenticates with an upstream provider.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Credential {
    #[default]
    None,
    Aws {
        #[serde(default)]
        access_key_id: Option<CredentialSource>,
        #[serde(default)]
        secret_access_key: Option<CredentialSource>,
        #[serde(default)]
        session_token: Option<CredentialSource>,
        /// AWS region source. Supports:
        /// - `"env::AWS_REGION"` — read from env var (default)
        /// - `"sdk"` — auto-detect from `~/.aws/config`, IMDS, etc.
        /// - `"us-east-1"` — use literal region
        #[serde(default = "default_aws_region")]
        region: LiteralOrCredentialSource,
        /// The SigV4 signing service name (e.g. `bedrock`).
        service_name: String,
        /// The hostname subdomain prefix (e.g. `bedrock-runtime`).
        /// Used for hostname derivation: `{service_subdomain}.{region}.{hostname}`.
        service_subdomain: String,
    },
    Bearer {
        source: CredentialSource,
    },
    Header {
        source: CredentialSource,
        header: String,
    },
    Gcp(GcpCredential),
}

/// Google Cloud credential configuration. Uses the `google-cloud-auth` crate's
/// Application Default Credentials (ADC) chain. The call surface is tiny: one
/// cached `Credentials` handle per provider, whose `.headers()` method returns
/// a ready-to-merge `HeaderMap` (including `Authorization: Bearer …` and an
/// optional `x-goog-user-project`).
#[derive(Debug, Default, Deserialize, Serialize)]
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

/// A credential resolved at startup. The secret value has been loaded from its source.
#[derive(Debug)]
pub enum ResolvedCredential {
    None,
    Header { value: SecretString, header: String },
}

impl Credential {
    /// Returns `true` if this is an `Aws` credential.
    pub fn is_aws(&self) -> bool {
        matches!(self, Credential::Aws { .. })
    }

    /// Returns `true` if this is a `Gcp` credential.
    pub fn is_gcp(&self) -> bool {
        matches!(self, Credential::Gcp(_))
    }

    /// Validates the credential configuration.
    ///
    /// For AWS credentials, checks that access_key_id and secret_access_key
    /// are either both present or both absent, and that session_token is not
    /// specified without the key pair.
    pub fn validate(&self) -> Result<(), CredentialError> {
        if let Credential::Aws {
            access_key_id,
            secret_access_key,
            session_token,
            ..
        } = self
        {
            match (access_key_id, secret_access_key) {
                (Some(_), None) => {
                    return Err(CredentialError::AwsPartialKeys(
                        "`access_key_id` requires `secret_access_key`".to_owned(),
                    ));
                }
                (None, Some(_)) => {
                    return Err(CredentialError::AwsPartialKeys(
                        "`secret_access_key` requires `access_key_id`".to_owned(),
                    ));
                }
                (None, None) if session_token.is_some() => {
                    return Err(CredentialError::AwsPartialKeys(
                        "`session_token` requires `access_key_id` and `secret_access_key`"
                            .to_owned(),
                    ));
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Resolves the credential by loading the secret from its source.
    /// Should be called once at startup.
    ///
    /// AWS credentials cannot be resolved with this method (they require async).
    /// Use `nanogateway_aws::resolve_aws_credential` instead.
    pub fn resolve(&self) -> Result<ResolvedCredential, CredentialError> {
        match self {
            Credential::None => Ok(ResolvedCredential::None),
            Credential::Aws { .. } => Err(CredentialError::AwsResolve(
                "AWS credentials must be resolved via `nanogateway_aws::resolve_aws_credential`"
                    .to_owned(),
            )),
            Credential::Gcp(_) => Err(CredentialError::GcpResolve(
                "GCP credentials must be resolved via `nanogateway_gcp::resolve_gcp_credential`"
                    .to_owned(),
            )),
            Credential::Bearer { source } => {
                let token = resolve_source(source)?;
                Ok(ResolvedCredential::Header {
                    value: SecretString::from(format!("Bearer {token}")),
                    header: "Authorization".to_owned(),
                })
            }
            Credential::Header { source, header } => {
                // Validate the header name at startup so invalid names fail fast
                // rather than causing runtime errors on every request.
                let header_name = HeaderName::try_from(header.as_str()).map_err(|_| {
                    CredentialError::InvalidHeaderName {
                        header: header.clone(),
                    }
                })?;
                let value = resolve_source(source)?;
                Ok(ResolvedCredential::Header {
                    value: SecretString::from(value),
                    header: header_name.to_string(),
                })
            }
        }
    }
}

fn resolve_source(source: &CredentialSource) -> Result<String, CredentialError> {
    match source {
        CredentialSource::Env(var_name) => {
            std::env::var(var_name).map_err(|_| CredentialError::EnvVarNotFound {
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

impl Serialize for CredentialSource {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

/// A value that is either a literal string or an env-var reference.
///
/// - `"env::AWS_REGION"` → read from the `AWS_REGION` environment variable
/// - `"us-east-1"` → literal value
/// - `"sdk"` → literal (interpreted by the consumer)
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

impl Serialize for LiteralOrCredentialSource {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

fn default_aws_region() -> LiteralOrCredentialSource {
    LiteralOrCredentialSource::Env("AWS_REGION".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn test_serde_roundtrip_file() {
        #[derive(Debug, Serialize, Deserialize, PartialEq)]
        struct Wrapper {
            source: CredentialSource,
        }

        let w = Wrapper {
            source: CredentialSource::File(PathBuf::from("/etc/secrets/api_key")),
        };
        let serialized = toml::to_string(&w).expect("serialize");
        let deserialized: Wrapper = toml::from_str(&serialized).expect("deserialize");
        assert_eq!(w, deserialized);
    }

    #[test]
    fn test_resolve_file_reads_and_trims() {
        use std::io::Write;
        let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
        tmp.write_all(b"my-secret\n\n").expect("write secret");
        let source = CredentialSource::File(tmp.path().to_path_buf());
        let resolved = resolve_source(&source).expect("resolve");
        assert_eq!(resolved, "my-secret");
    }

    #[test]
    fn test_resolve_file_missing() {
        let missing = PathBuf::from("/nonexistent/path/that/should/not/exist/credential");
        let source = CredentialSource::File(missing.clone());
        let err = resolve_source(&source).expect_err("should fail");
        match err {
            CredentialError::FileReadFailed { path, .. } => {
                assert_eq!(path, missing);
            }
            other => panic!("expected FileReadFailed, got {other:?}"),
        }
    }

    #[test]
    fn test_serde_roundtrip() {
        #[derive(Debug, Serialize, Deserialize, PartialEq)]
        struct Wrapper {
            source: CredentialSource,
        }

        let w = Wrapper {
            source: CredentialSource::Env("API_KEY".into()),
        };
        let serialized = toml::to_string(&w).expect("serialize");
        let deserialized: Wrapper = toml::from_str(&serialized).expect("deserialize");
        assert_eq!(w, deserialized);
    }

    #[test]
    fn test_deserialize_credential_none() {
        let toml_str = r#"type = "none""#;
        let cred: Credential = toml::from_str(toml_str).expect("deserialize");
        assert!(matches!(cred, Credential::None));
    }

    #[test]
    fn test_deserialize_credential_bearer() {
        let toml_str = r#"
            type = "bearer"
            source = "env::MY_API_KEY"
        "#;
        let cred: Credential = toml::from_str(toml_str).expect("deserialize");
        match cred {
            Credential::Bearer { source } => {
                assert_eq!(source, CredentialSource::Env("MY_API_KEY".into()));
            }
            _ => panic!("expected Bearer"),
        }
    }

    #[test]
    fn test_deserialize_credential_header() {
        let toml_str = r#"
            type = "header"
            source = "env::ANTHROPIC_API_KEY"
            header = "X-API-Key"
        "#;
        let cred: Credential = toml::from_str(toml_str).expect("deserialize");
        match cred {
            Credential::Header { source, header } => {
                assert_eq!(source, CredentialSource::Env("ANTHROPIC_API_KEY".into()));
                assert_eq!(header, "X-API-Key");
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
        assert!(matches!(Credential::default(), Credential::None));
    }

    #[test]
    fn test_deserialize_credential_aws_env() {
        let toml_str = r#"
            type = "aws"
            access_key_id = "env::AWS_ACCESS_KEY_ID"
            secret_access_key = "env::AWS_SECRET_ACCESS_KEY"
            region = "env::AWS_REGION"
            service_name = "bedrock"
            service_subdomain = "bedrock-runtime"
        "#;
        let cred: Credential = toml::from_str(toml_str).expect("deserialize");
        match &cred {
            Credential::Aws {
                access_key_id,
                secret_access_key,
                session_token,
                region,
                service_name,
                ..
            } => {
                assert_eq!(
                    *access_key_id,
                    Some(CredentialSource::Env("AWS_ACCESS_KEY_ID".into()))
                );
                assert_eq!(
                    *secret_access_key,
                    Some(CredentialSource::Env("AWS_SECRET_ACCESS_KEY".into()))
                );
                assert!(session_token.is_none());
                assert_eq!(*region, LiteralOrCredentialSource::Env("AWS_REGION".into()));
                assert_eq!(service_name, "bedrock");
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
        match &cred {
            Credential::Aws {
                session_token,
                region,
                ..
            } => {
                assert_eq!(
                    *session_token,
                    Some(CredentialSource::Env("AWS_SESSION_TOKEN".into()))
                );
                // No region set — defaults to env::AWS_REGION.
                assert_eq!(*region, LiteralOrCredentialSource::Env("AWS_REGION".into()));
            }
            other => panic!("expected Aws, got {other:?}"),
        }
        cred.validate().expect("validation should pass");
    }

    #[test]
    fn test_deserialize_credential_aws_sdk() {
        let toml_str = r#"
            type = "aws"
            service_name = "bedrock"
            service_subdomain = "bedrock-runtime"
        "#;
        let cred: Credential = toml::from_str(toml_str).expect("deserialize");
        match &cred {
            Credential::Aws {
                access_key_id,
                secret_access_key,
                session_token,
                service_name,
                ..
            } => {
                assert!(access_key_id.is_none());
                assert!(secret_access_key.is_none());
                assert!(session_token.is_none());
                assert_eq!(service_name, "bedrock");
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
        assert!(!Credential::None.is_aws());
    }

    #[test]
    fn test_deserialize_credential_gcp_zero_config() {
        let toml_str = r#"
            type = "gcp"
        "#;
        let cred: Credential = toml::from_str(toml_str).expect("deserialize");
        match &cred {
            Credential::Gcp(gcp) => {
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
        match &cred {
            Credential::Gcp(gcp) => {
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
        match &cred {
            Credential::Gcp(gcp) => {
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
        assert!(!Credential::None.is_gcp());
    }

    #[test]
    fn test_credential_gcp_resolve_errors() {
        let cred: Credential = toml::from_str(r#"type = "gcp""#).expect("deserialize");
        let err = cred.resolve().unwrap_err();
        assert!(matches!(err, CredentialError::GcpResolve(_)));
    }

    #[test]
    fn test_credential_gcp_roundtrip() {
        let toml_str = r#"
            type = "gcp"
            credentials_file = "/secrets/sa.json"
            quota_project = "env::GCP_QUOTA_PROJECT"
        "#;
        let cred: Credential = toml::from_str(toml_str).expect("deserialize");
        #[derive(Serialize)]
        struct Wrapper<'a> {
            credential: &'a Credential,
        }
        let w = Wrapper { credential: &cred };
        let serialized = toml::to_string(&w).expect("serialize");
        let deserialized: toml::Value = toml::from_str(&serialized).expect("re-deserialize");
        let round = deserialized
            .get("credential")
            .expect("credential present")
            .clone();
        let again: Credential = round.try_into().expect("Credential from value");
        assert!(again.is_gcp());
    }

    #[test]
    fn test_credential_gcp_rejects_unknown_field() {
        let toml_str = r#"
            type = "gcp"
            location = "us-central1"
        "#;
        assert!(
            toml::from_str::<Credential>(toml_str).is_err(),
            "unknown field `location` should fail — regional hostnames go on ProviderConfig.hostname"
        );
    }
}
