use aws_config::Region;
use aws_credential_types::Credentials;
use aws_credential_types::provider::ProvideCredentials;
use aws_sigv4::http_request::{SignableBody, SignableRequest, SigningSettings, sign};
use aws_sigv4::sign::v4;
use aws_smithy_runtime_api::client::identity::Identity;
use aws_types::SdkConfig;
use nanogateway_config::{AwsCred, CredentialError, LiteralOrCredentialSource};
use secrecy::{ExposeSecret, SecretString};
use sha2::{Digest, Sha256};
use std::fmt::Write;
use std::time::SystemTime;

/// AWS credentials resolved at startup, ready for per-request signing.
pub enum ResolvedAwsCredential {
    /// Credentials loaded from environment variables at startup.
    Static {
        access_key_id: String,
        secret_access_key: SecretString,
        session_token: Option<SecretString>,
        region: String,
        service_name: String,
        service_subdomain: String,
    },
    /// Credentials fetched from the AWS SDK credential chain per-request.
    Sdk {
        sdk_config: Box<SdkConfig>,
        region: String,
        service_name: String,
        service_subdomain: String,
    },
}

impl ResolvedAwsCredential {
    pub fn region(&self) -> &str {
        match self {
            ResolvedAwsCredential::Static { region, .. }
            | ResolvedAwsCredential::Sdk { region, .. } => region,
        }
    }

    pub fn service_name(&self) -> &str {
        match self {
            ResolvedAwsCredential::Static { service_name, .. }
            | ResolvedAwsCredential::Sdk { service_name, .. } => service_name,
        }
    }

    pub fn service_subdomain(&self) -> &str {
        match self {
            ResolvedAwsCredential::Static {
                service_subdomain, ..
            }
            | ResolvedAwsCredential::Sdk {
                service_subdomain, ..
            } => service_subdomain,
        }
    }
}

/// Resolve an [`AwsCred`] into a [`ResolvedAwsCredential`].
///
/// For env-based credentials (access_key_id + secret_access_key present),
/// reads the env vars immediately. For SDK mode (keys absent), builds
/// an `SdkConfig` using the AWS default credential chain. Chain walking (the
/// `Credential::fallback` field) is handled by the caller.
pub async fn resolve(aws: &AwsCred) -> Result<ResolvedAwsCredential, Vec<CredentialError>> {
    // Exhaustive destructure of `AwsCred` (no `..`): adding a field to the
    // struct will force a compile error here, so this resolver stays in lockstep
    // with the config schema.
    let AwsCred {
        access_key_id,
        secret_access_key,
        session_token,
        region,
        service_name,
        service_subdomain,
    } = aws;

    // Resolve the region: env var, literal, or SDK auto-detect.
    let use_sdk_region = matches!(region, LiteralOrCredentialSource::Literal(v) if v == "sdk");
    let region_value = match region {
        LiteralOrCredentialSource::Env(var_name) => {
            Some(std::env::var(var_name).map_err(|_| {
                vec![CredentialError::EnvVarNotFound {
                    var_name: var_name.clone(),
                }]
            })?)
        }
        LiteralOrCredentialSource::Literal(val) if val == "sdk" => None, // resolved below
        LiteralOrCredentialSource::Literal(val) => Some(val.clone()),
    };

    match (access_key_id, secret_access_key) {
        (Some(ak_source), Some(sk_source)) => {
            let region_value = region_value.ok_or_else(|| {
                vec![CredentialError::AwsResolve(
                    "`region = \"sdk\"` cannot be used with explicit `access_key_id` and `secret_access_key`; set a literal region or use `\"env::VAR\"`"
                        .to_owned(),
                )]
            })?;
            let ak = resolve_source(ak_source)?;
            let sk = resolve_source(sk_source)?;
            let st = session_token.as_ref().map(resolve_source).transpose()?;
            Ok(ResolvedAwsCredential::Static {
                access_key_id: ak,
                secret_access_key: SecretString::from(sk),
                session_token: st.map(SecretString::from),
                region: region_value,
                service_name: service_name.clone(),
                service_subdomain: service_subdomain.clone(),
            })
        }
        (None, None) => {
            // Build SDK config. If region is known, pass it; otherwise let SDK auto-detect.
            let mut config_loader = aws_config::defaults(aws_config::BehaviorVersion::latest());
            if let Some(ref r) = region_value {
                config_loader = config_loader.region(Region::new(r.clone()));
            }
            let sdk_config = config_loader.load().await;

            // For SDK auto-detect, read region from the loaded config.
            let region_value = if use_sdk_region {
                sdk_config.region().map(|r| r.to_string()).ok_or_else(|| {
                    vec![CredentialError::AwsResolve(
                        "AWS region could not be determined via SDK. Set `region` to a literal value, use `env::AWS_REGION`, or configure a region in ~/.aws/config"
                            .to_owned(),
                    )]
                })?
            } else {
                // region_value is guaranteed Some for non-SDK cases
                region_value.ok_or_else(|| {
                    vec![CredentialError::AwsResolve(
                        "AWS region could not be determined".to_owned(),
                    )]
                })?
            };

            Ok(ResolvedAwsCredential::Sdk {
                sdk_config: Box::new(sdk_config),
                region: region_value,
                service_name: service_name.clone(),
                service_subdomain: service_subdomain.clone(),
            })
        }
        // Validation should have caught this, but handle defensively.
        _ => Err(vec![CredentialError::AwsResolve(
            "access_key_id and secret_access_key must both be present or both absent".to_owned(),
        )]),
    }
}

fn resolve_source(
    source: &nanogateway_config::CredentialSource,
) -> Result<String, Vec<CredentialError>> {
    match source {
        nanogateway_config::CredentialSource::Env(var_name) => {
            std::env::var(var_name).map_err(|_| {
                vec![CredentialError::EnvVarNotFound {
                    var_name: var_name.clone(),
                }]
            })
        }
        nanogateway_config::CredentialSource::File(_) => {
            Err(vec![CredentialError::FileSourceUnsupported {
                service: "AWS",
            }])
        }
    }
}

/// The result of signing a request: a list of headers to add.
pub struct SignedHeaders {
    pub headers: Vec<(String, String)>,
}

/// Sign a request using AWS SigV4.
///
/// The body is hashed with SHA256 and included in the signature.
/// This is required by most AWS services (including Bedrock).
///
/// Returns the headers that must be added to the upstream request
/// (Authorization, X-Amz-Date, X-Amz-Content-Sha256, and optionally
/// X-Amz-Security-Token).
pub async fn sign_request(
    credential: &ResolvedAwsCredential,
    method: &str,
    uri: &str,
    headers: &[(impl AsRef<str>, impl AsRef<str>)],
    body: &[u8],
) -> Result<SignedHeaders, AwsSigningError> {
    let credentials = resolve_credentials(credential).await?;
    let identity: Identity = credentials.into();

    let signing_params = v4::SigningParams::builder()
        .identity(&identity)
        .region(credential.region())
        .name(credential.service_name())
        .time(SystemTime::now())
        .settings(SigningSettings::default())
        .build()
        .map_err(|e| AwsSigningError(format!("failed to build signing params: {e}")))?;

    let body_hash = sha256_hex(body);

    // Include x-amz-content-sha256 in the headers before signing so it's
    // part of the canonical signed headers.
    let mut header_pairs: Vec<(&str, &str)> = headers
        .iter()
        .map(|(k, v)| (k.as_ref(), v.as_ref()))
        .collect();
    header_pairs.push(("x-amz-content-sha256", &body_hash));

    let signable_request = SignableRequest::new(
        method,
        uri,
        header_pairs.into_iter(),
        SignableBody::Bytes(body),
    )
    .map_err(|e| AwsSigningError(format!("failed to create signable request: {e}")))?;

    let (signing_instructions, _signature) = sign(signable_request, &signing_params.into())
        .map_err(|e| AwsSigningError(format!("failed to sign request: {e}")))?
        .into_parts();

    let mut signed_headers: Vec<(String, String)> = signing_instructions
        .headers()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
    signed_headers.push(("x-amz-content-sha256".to_owned(), body_hash));

    Ok(SignedHeaders {
        headers: signed_headers,
    })
}

fn sha256_hex(data: &[u8]) -> String {
    let hash = Sha256::digest(data);
    let mut hex = String::with_capacity(64);
    for byte in hash {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

async fn resolve_credentials(
    credential: &ResolvedAwsCredential,
) -> Result<Credentials, AwsSigningError> {
    match credential {
        ResolvedAwsCredential::Static {
            access_key_id,
            secret_access_key,
            session_token,
            ..
        } => Ok(Credentials::new(
            access_key_id.clone(),
            secret_access_key.expose_secret().to_string(),
            session_token
                .as_ref()
                .map(|s| s.expose_secret().to_string()),
            None, // expiration
            "nanogateway",
        )),
        ResolvedAwsCredential::Sdk { sdk_config, .. } => {
            let provider = sdk_config.credentials_provider().ok_or_else(|| {
                AwsSigningError("no credentials provider in SDK config".to_owned())
            })?;
            provider
                .provide_credentials()
                .await
                .map_err(|e| AwsSigningError(format!("failed to resolve SDK credentials: {e}")))
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct AwsSigningError(String);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sign_request_produces_auth_headers() {
        let credential = ResolvedAwsCredential::Static {
            access_key_id: "AKIAIOSFODNN7EXAMPLE".to_owned(),
            secret_access_key: SecretString::from("wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"),
            session_token: None,
            region: "us-east-1".to_owned(),
            service_name: "bedrock".to_owned(),
            service_subdomain: "bedrock-runtime".to_owned(),
        };

        let headers: Vec<(&str, &str)> = vec![("Host", "bedrock-runtime.us-east-1.amazonaws.com")];

        let body = br#"{"model":"test"}"#;
        let rt = tokio::runtime::Runtime::new().expect("create runtime");
        let result = rt
            .block_on(sign_request(
                &credential,
                "POST",
                "/model/invoke",
                &headers,
                body,
            ))
            .expect("signing should succeed");

        let header_names: Vec<&str> = result.headers.iter().map(|(k, _)| k.as_str()).collect();
        assert!(
            header_names.contains(&"authorization"),
            "expected authorization header, got: {header_names:?}"
        );
        assert!(
            header_names.contains(&"x-amz-date"),
            "expected x-amz-date header, got: {header_names:?}"
        );
        assert!(
            header_names.contains(&"x-amz-content-sha256"),
            "expected x-amz-content-sha256 header, got: {header_names:?}"
        );

        // Verify actual body hash is used (not UNSIGNED-PAYLOAD)
        let content_sha256 = result
            .headers
            .iter()
            .find(|(k, _)| k == "x-amz-content-sha256")
            .map(|(_, v)| v.as_str())
            .expect("x-amz-content-sha256 should be present");
        assert_eq!(content_sha256, sha256_hex(body));
    }

    #[test]
    fn test_sign_request_with_session_token() {
        let credential = ResolvedAwsCredential::Static {
            access_key_id: "AKIAIOSFODNN7EXAMPLE".to_owned(),
            secret_access_key: SecretString::from("wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"),
            session_token: Some(SecretString::from("FwoGZXIvYXdzEBYaDH")),
            region: "us-east-1".to_owned(),
            service_name: "bedrock".to_owned(),
            service_subdomain: "bedrock-runtime".to_owned(),
        };

        let headers: Vec<(&str, &str)> = vec![("Host", "bedrock-runtime.us-east-1.amazonaws.com")];

        let rt = tokio::runtime::Runtime::new().expect("create runtime");
        let result = rt
            .block_on(sign_request(
                &credential,
                "POST",
                "/model/invoke",
                &headers,
                b"{}",
            ))
            .expect("signing should succeed");

        let header_names: Vec<&str> = result.headers.iter().map(|(k, _)| k.as_str()).collect();
        assert!(
            header_names.contains(&"x-amz-security-token"),
            "expected x-amz-security-token header, got: {header_names:?}"
        );
    }
}
