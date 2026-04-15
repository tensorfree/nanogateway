use http::header::HeaderName;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use std::fmt;

/// How the gateway authenticates with an upstream provider.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Credential {
    #[default]
    None,
    Bearer {
        source: CredentialSource,
    },
    Header {
        source: CredentialSource,
        header: String,
    },
}

/// A credential resolved at startup. The secret value has been loaded from its source.
#[derive(Debug)]
pub enum ResolvedCredential {
    None,
    Bearer(SecretString),
    Header { value: SecretString, header: String },
}

impl Credential {
    /// Resolves the credential by loading the secret from its source.
    /// Should be called once at startup.
    pub fn resolve(&self) -> Result<ResolvedCredential, CredentialError> {
        match self {
            Credential::None => Ok(ResolvedCredential::None),
            Credential::Bearer { source } => {
                let token = resolve_source(source)?;
                Ok(ResolvedCredential::Bearer(SecretString::from(token)))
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
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CredentialError {
    #[error("environment variable `{var_name}` not found")]
    EnvVarNotFound { var_name: String },
    #[error("invalid HTTP header name: `{header}`")]
    InvalidHeaderName { header: String },
}

/// Where a credential value is loaded from.
///
/// Uses a `prefix::value` string format, following the TensorZero convention:
/// - `"env::MY_API_KEY"` → read from the `MY_API_KEY` environment variable
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialSource {
    Env(String),
}

const ENV_PREFIX: &str = "env::";

impl CredentialSource {
    fn parse(s: &str) -> Result<Self, String> {
        if let Some(var_name) = s.strip_prefix(ENV_PREFIX) {
            if var_name.is_empty() {
                return Err("`env::` source requires a variable name".to_owned());
            }
            Ok(CredentialSource::Env(var_name.to_owned()))
        } else {
            Err(format!("unknown credential source: `{s}`"))
        }
    }
}

impl fmt::Display for CredentialSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CredentialSource::Env(var) => write!(f, "{ENV_PREFIX}{var}"),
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
        assert!(CredentialSource::parse("file::key.pem").is_err());
    }

    #[test]
    fn test_parse_no_prefix() {
        assert!(CredentialSource::parse("just_a_string").is_err());
    }

    #[test]
    fn test_display_env() {
        assert_eq!(
            CredentialSource::Env("MY_KEY".into()).to_string(),
            "env::MY_KEY"
        );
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
}
