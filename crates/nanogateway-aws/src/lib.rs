use aws_credential_types::Credentials;
use aws_credential_types::provider::ProvideCredentials;
use aws_sigv4::http_request::{SignableBody, SignableRequest, SigningSettings, sign};
use aws_sigv4::sign::v4;
use aws_smithy_runtime_api::client::identity::Identity;
use aws_types::SdkConfig;
use nanogateway_config::{AwsCred, CredentialError};
use secrecy::{ExposeSecret, SecretString};
use sha2::{Digest, Sha256};
use std::fmt::Write;
use std::time::SystemTime;

/// AWS credentials resolved at startup, ready for per-request signing.
///
/// The region is **not** stored here — it is parsed per-request from the
/// inbound SigV4 `Authorization` header (see [`region_from_sigv4_auth_header`])
/// and passed into [`sign_request`].
pub enum ResolvedAwsCredential {
    /// Credentials loaded from environment variables at startup.
    Static {
        access_key_id: String,
        secret_access_key: SecretString,
        session_token: Option<SecretString>,
        service_name: String,
        service_subdomain: String,
    },
    /// Credentials fetched from the AWS SDK credential chain per-request.
    Sdk {
        sdk_config: Box<SdkConfig>,
        service_name: String,
        service_subdomain: String,
    },
}

impl ResolvedAwsCredential {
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
        service_name,
        service_subdomain,
    } = aws;

    match (access_key_id, secret_access_key) {
        (Some(ak_source), Some(sk_source)) => {
            let ak = resolve_source(ak_source)?;
            let sk = resolve_source(sk_source)?;
            let st = session_token.as_ref().map(resolve_source).transpose()?;
            Ok(ResolvedAwsCredential::Static {
                access_key_id: ak,
                secret_access_key: SecretString::from(sk),
                session_token: st.map(SecretString::from),
                service_name: service_name.clone(),
                service_subdomain: service_subdomain.clone(),
            })
        }
        (None, None) => {
            // Build SDK config using the default credential chain.
            // The region is explicitly set to `None` here - it will be set
            // explicitly at request time, based on the incoming SigV4 `Authorization` header.
            // Overriding to to `None` when the constructing the config prevents the SDK from
            // trying to look it up from things like IMDS, which would pointlessly slow down the gateway startup.
            let sdk_config = aws_config::defaults(aws_config::BehaviorVersion::latest())
                .region(None)
                .load()
                .await;
            Ok(ResolvedAwsCredential::Sdk {
                sdk_config: Box::new(sdk_config),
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
/// `region` is supplied per-request (typically parsed from the inbound
/// SigV4 `Authorization` header via [`region_from_sigv4_auth_header`]).
///
/// Returns the headers that must be added to the upstream request
/// (Authorization, X-Amz-Date, X-Amz-Content-Sha256, and optionally
/// X-Amz-Security-Token).
pub async fn sign_request(
    credential: &ResolvedAwsCredential,
    region: &str,
    method: &str,
    uri: &str,
    headers: &[(impl AsRef<str>, impl AsRef<str>)],
    body: &[u8],
) -> Result<SignedHeaders, AwsSigningError> {
    let credentials = resolve_credentials(credential).await?;
    let identity: Identity = credentials.into();

    let signing_params = v4::SigningParams::builder()
        .identity(&identity)
        .region(region)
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

/// SigV4 authorization-header algorithm prefix. Both the literal value sent by
/// AWS SDKs and the prefix we match against.
const SIGV4_ALGORITHM: &str = "AWS4-HMAC-SHA256";

/// Errors returned by [`region_from_sigv4_auth_header`].
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SigV4ParseError {
    #[error("expected `AWS4-HMAC-SHA256` algorithm prefix")]
    WrongAlgorithm,
    #[error("missing `Credential=...` component in Authorization header")]
    MissingCredential,
    #[error(
        "malformed `Credential` scope: expected `<access-key>/<date>/<region>/<service>/aws4_request`"
    )]
    MalformedCredentialScope,
}

/// Parse the AWS region from a SigV4 `Authorization` header value.
///
/// Expected format:
/// ```text
/// AWS4-HMAC-SHA256 Credential=<ak>/<date>/<region>/<service>/aws4_request, SignedHeaders=..., Signature=...
/// ```
///
/// The region is the third `/`-separated component of the credential scope.
/// `value` is the raw header value (without the `Authorization:` prefix).
pub fn region_from_sigv4_auth_header(value: &str) -> Result<String, SigV4ParseError> {
    let rest = value
        .trim()
        .strip_prefix(SIGV4_ALGORITHM)
        .ok_or(SigV4ParseError::WrongAlgorithm)?
        .trim_start();

    // The remainder is a comma-separated list of `Key=Value` segments.
    let credential = rest
        .split(',')
        .map(str::trim)
        .find_map(|seg| seg.strip_prefix("Credential="))
        .ok_or(SigV4ParseError::MissingCredential)?;

    // Scope: <access-key>/<date>/<region>/<service>/aws4_request
    let parts: [&str; 5] = credential
        .split('/')
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|_| SigV4ParseError::MalformedCredentialScope)?;
    match parts {
        [_, _, region, _, "aws4_request"] if !region.is_empty() => Ok(region.to_owned()),
        _ => Err(SigV4ParseError::MalformedCredentialScope),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sign_request_produces_auth_headers() {
        let credential = ResolvedAwsCredential::Static {
            access_key_id: "AKIAIOSFODNN7EXAMPLE".to_owned(),
            secret_access_key: SecretString::from("wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"),
            session_token: None,
            service_name: "bedrock".to_owned(),
            service_subdomain: "bedrock-runtime".to_owned(),
        };

        let headers: Vec<(&str, &str)> = vec![("Host", "bedrock-runtime.us-east-1.amazonaws.com")];

        let body = br#"{"model":"test"}"#;
        let rt = tokio::runtime::Runtime::new().expect("create runtime");
        let result = rt
            .block_on(sign_request(
                &credential,
                "us-east-1",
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
            service_name: "bedrock".to_owned(),
            service_subdomain: "bedrock-runtime".to_owned(),
        };

        let headers: Vec<(&str, &str)> = vec![("Host", "bedrock-runtime.us-east-1.amazonaws.com")];

        let rt = tokio::runtime::Runtime::new().expect("create runtime");
        let result = rt
            .block_on(sign_request(
                &credential,
                "us-east-1",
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

    #[test]
    fn test_region_from_sigv4_auth_header_typical() {
        let header = "AWS4-HMAC-SHA256 \
            Credential=AKIAIOSFODNN7EXAMPLE/20150830/us-east-1/iam/aws4_request, \
            SignedHeaders=content-type;host;x-amz-date, \
            Signature=5d672d79c15b13162d9279b0855cfba6789a8edb4c82c400e06b5924a6f2b5d7";
        assert_eq!(
            region_from_sigv4_auth_header(header).expect("parse"),
            "us-east-1"
        );
    }

    #[test]
    fn test_region_from_sigv4_auth_header_bedrock_us_west_2() {
        let header = "AWS4-HMAC-SHA256 \
            Credential=AKIAFAKE/20251231/us-west-2/bedrock/aws4_request, \
            SignedHeaders=host, Signature=abc";
        assert_eq!(
            region_from_sigv4_auth_header(header).expect("parse"),
            "us-west-2"
        );
    }

    #[test]
    fn test_region_from_sigv4_auth_header_with_surrounding_whitespace() {
        let header = "   AWS4-HMAC-SHA256 \
            Credential=AKIAFAKE/20251231/eu-central-1/bedrock/aws4_request, \
            SignedHeaders=host, Signature=abc   ";
        assert_eq!(
            region_from_sigv4_auth_header(header).expect("parse"),
            "eu-central-1"
        );
    }

    #[test]
    fn test_region_from_sigv4_auth_header_credential_after_other_fields() {
        // Order of comma-separated fields is not guaranteed by the spec.
        let header = "AWS4-HMAC-SHA256 \
            SignedHeaders=host, \
            Credential=AKIAFAKE/20251231/ap-northeast-1/bedrock/aws4_request, \
            Signature=abc";
        assert_eq!(
            region_from_sigv4_auth_header(header).expect("parse"),
            "ap-northeast-1"
        );
    }

    #[test]
    fn test_region_from_sigv4_auth_header_rejects_bearer() {
        let header = "Bearer sk-some-token";
        assert_eq!(
            region_from_sigv4_auth_header(header),
            Err(SigV4ParseError::WrongAlgorithm)
        );
    }

    #[test]
    fn test_region_from_sigv4_auth_header_rejects_missing_credential() {
        let header = "AWS4-HMAC-SHA256 SignedHeaders=host, Signature=abc";
        assert_eq!(
            region_from_sigv4_auth_header(header),
            Err(SigV4ParseError::MissingCredential)
        );
    }

    #[test]
    fn test_region_from_sigv4_auth_header_rejects_short_scope() {
        // Missing the trailing `/aws4_request` segment.
        let header = "AWS4-HMAC-SHA256 Credential=AKIA/20251231/us-east-1/bedrock, \
            SignedHeaders=host, Signature=abc";
        assert_eq!(
            region_from_sigv4_auth_header(header),
            Err(SigV4ParseError::MalformedCredentialScope)
        );
    }

    #[test]
    fn test_region_from_sigv4_auth_header_rejects_wrong_terminator() {
        let header = "AWS4-HMAC-SHA256 Credential=AKIA/20251231/us-east-1/bedrock/something_else, \
            SignedHeaders=host, Signature=abc";
        assert_eq!(
            region_from_sigv4_auth_header(header),
            Err(SigV4ParseError::MalformedCredentialScope)
        );
    }

    #[test]
    fn test_region_from_sigv4_auth_header_rejects_empty_region() {
        let header = "AWS4-HMAC-SHA256 Credential=AKIA/20251231//bedrock/aws4_request, \
            SignedHeaders=host, Signature=abc";
        assert_eq!(
            region_from_sigv4_auth_header(header),
            Err(SigV4ParseError::MalformedCredentialScope)
        );
    }
}
