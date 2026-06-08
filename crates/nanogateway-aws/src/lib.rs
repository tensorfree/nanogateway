use aws_credential_types::Credentials;
use aws_credential_types::provider::ProvideCredentials;
use aws_sigv4::http_request::{SignableBody, SignableRequest, SigningSettings, sign};
use aws_sigv4::sign::v4;
use aws_smithy_runtime_api::client::identity::Identity;
use http::HeaderMap;
use moka::Expiry;
use moka::future::Cache;
use nanogateway_config::{
    AwsCred, CredentialError, CredentialSource, DYNAMIC_HEADER_PREFIX, EnvSource,
};
use secrecy::{ExposeSecret, SecretString};
use sha2::{Digest, Sha256};
use std::fmt::Write;
use std::time::{Duration, Instant, SystemTime};

/// AWS credentials resolved from operator config, ready (after an
/// optional per-request materialization step) for SigV4 signing.
///
/// The region is **not** stored here — it is parsed per-request from the
/// inbound SigV4 `Authorization` header (see [`region_from_sigv4_auth_header`])
/// and passed into [`sign_request`].
pub enum ResolvedAwsCredential {
    /// Credentials supplied directly in config: each of `access_key_id`,
    /// `secret_access_key`, and (optionally) `session_token` is sourced
    /// independently as `env::` / `file::` (pre-resolved at startup,
    /// stored as [`DeferredAwsField::Static`]) or `dynamic::` (read
    /// per-request from inbound `nanogateway-dynamic-<name>` headers via
    /// [`ResolvedAwsCredential::materialize_dynamic`], stored as
    /// [`DeferredAwsField::Dynamic`]).
    ///
    /// All-static and all-dynamic configurations are the same variant;
    /// mixed env+dynamic per field is supported. This matches the legacy
    /// TensorZero convention:
    ///
    /// ```toml
    /// access_key_id     = "dynamic::aws_access_key_id"
    /// secret_access_key = "dynamic::aws_secret_access_key"
    /// ```
    Explicit {
        access_key_id: DeferredAwsField,
        secret_access_key: DeferredAwsField,
        session_token: Option<DeferredAwsField>,
        service_name: String,
        service_subdomain: String,
    },
    /// Credentials fetched from the AWS SDK credential chain. The
    /// `SdkConfig` is not built here — it's constructed lazily in
    /// `resolve_credentials_uncached` on a cache miss.
    Sdk {
        service_name: String,
        service_subdomain: String,
    },
}

/// Per-field state for a [`ResolvedAwsCredential::Explicit`] credential.
/// Env/file sources resolve once at startup and live here as
/// `Static(SecretString)`; dynamic sources defer to per-request lookup
/// from the inbound `HeaderMap`. `access_key_id` goes through
/// `SecretString` as well even though it isn't strictly a secret —
/// keeping the per-field shape uniform is worth more than the
/// non-secret-half optimization, and `SecretString` zeroizes on drop
/// regardless of whether the wrapped value is sensitive.
pub enum DeferredAwsField {
    /// Pre-resolved value from `env::` or `file::` source.
    Static(SecretString),
    /// Read at request time from the inbound `nanogateway-dynamic-<name>`
    /// header. The full pre-formatted header name is captured here so the
    /// request-time path doesn't re-`format!` on every call and so the
    /// 401/400 error body can echo the expected header name verbatim.
    Dynamic { inbound_header_name: String },
}

/// Error from materializing dynamic fields of a
/// [`ResolvedAwsCredential::Explicit`] at request time. Distinguishes
/// "header absent" (401) from "header present but malformed value"
/// (400) so the caller can produce the right HTTP status.
#[derive(Debug)]
pub enum MaterializeError {
    MissingHeader { header_name: String },
    InvalidHeaderValue { header_name: String },
}

impl ResolvedAwsCredential {
    pub fn service_name(&self) -> &str {
        match self {
            ResolvedAwsCredential::Explicit { service_name, .. }
            | ResolvedAwsCredential::Sdk { service_name, .. } => service_name,
        }
    }

    pub fn service_subdomain(&self) -> &str {
        match self {
            ResolvedAwsCredential::Explicit {
                service_subdomain, ..
            }
            | ResolvedAwsCredential::Sdk {
                service_subdomain, ..
            } => service_subdomain,
        }
    }

    /// If `self` is [`ResolvedAwsCredential::Explicit`] *and* at least
    /// one field is [`DeferredAwsField::Dynamic`], read the dynamic
    /// fields from `inbound_headers` and return a fresh `Explicit` with
    /// every field reduced to [`DeferredAwsField::Static`]. For `Sdk`,
    /// or for `Explicit` already fully `Static`, returns `None` — the
    /// caller already holds a credential `sign_request` can consume
    /// directly and should keep using the borrowed reference.
    pub fn materialize_dynamic(
        &self,
        inbound_headers: &HeaderMap,
    ) -> Result<Option<ResolvedAwsCredential>, MaterializeError> {
        let ResolvedAwsCredential::Explicit {
            access_key_id,
            secret_access_key,
            session_token,
            service_name,
            service_subdomain,
        } = self
        else {
            return Ok(None);
        };

        // Skip the allocation when there's nothing to materialize. Most
        // request-path hits in env-only deployments take this short-circuit.
        let has_dynamic = matches!(access_key_id, DeferredAwsField::Dynamic { .. })
            || matches!(secret_access_key, DeferredAwsField::Dynamic { .. })
            || session_token
                .as_ref()
                .is_some_and(|f| matches!(f, DeferredAwsField::Dynamic { .. }));
        if !has_dynamic {
            return Ok(None);
        }

        let ak = read_deferred(access_key_id, inbound_headers)?;
        let sk = read_deferred(secret_access_key, inbound_headers)?;
        let st = session_token
            .as_ref()
            .map(|f| read_deferred(f, inbound_headers))
            .transpose()?;

        Ok(Some(ResolvedAwsCredential::Explicit {
            access_key_id: DeferredAwsField::Static(ak),
            secret_access_key: DeferredAwsField::Static(sk),
            session_token: st.map(DeferredAwsField::Static),
            service_name: service_name.clone(),
            service_subdomain: service_subdomain.clone(),
        }))
    }
}

fn read_deferred(
    field: &DeferredAwsField,
    inbound_headers: &HeaderMap,
) -> Result<SecretString, MaterializeError> {
    match field {
        DeferredAwsField::Static(s) => Ok(SecretString::from(s.expose_secret().to_owned())),
        DeferredAwsField::Dynamic {
            inbound_header_name,
        } => match inbound_headers.get(inbound_header_name.as_str()) {
            None => Err(MaterializeError::MissingHeader {
                header_name: inbound_header_name.clone(),
            }),
            Some(raw) => match raw.to_str() {
                Ok(secret) => Ok(SecretString::from(secret.to_owned())),
                Err(_) => Err(MaterializeError::InvalidHeaderValue {
                    header_name: inbound_header_name.clone(),
                }),
            },
        },
    }
}

/// Resolve an [`AwsCred`] into a [`ResolvedAwsCredential`].
///
/// When `access_key_id` and `secret_access_key` are both set in config,
/// each field (incl. optional `session_token`) is resolved independently
/// — `env::` / `file::` sources are read at startup, `dynamic::` sources
/// capture the inbound header name for per-request lookup. When both are
/// absent, the AWS SDK credential chain is used. Chain walking (the
/// `Credential::fallback` field) is handled by the caller.
pub fn resolve(
    aws: &AwsCred,
    env: &impl EnvSource,
) -> Result<ResolvedAwsCredential, Vec<CredentialError>> {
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
            let ak = resolve_deferred_field(ak_source, env)?;
            let sk = resolve_deferred_field(sk_source, env)?;
            let st = session_token
                .as_ref()
                .map(|s| resolve_deferred_field(s, env))
                .transpose()?;
            Ok(ResolvedAwsCredential::Explicit {
                access_key_id: ak,
                secret_access_key: sk,
                session_token: st,
                service_name: service_name.clone(),
                service_subdomain: service_subdomain.clone(),
            })
        }
        (None, None) => {
            // The SDK credential chain is used; the `SdkConfig` itself is
            // built lazily in `resolve_credentials_uncached` (on a cache
            // miss), not here.
            Ok(ResolvedAwsCredential::Sdk {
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

/// Resolve a `CredentialSource` into a [`DeferredAwsField`]. Env/file
/// sources are read once here at startup; dynamic sources capture the
/// pre-formatted inbound header name for per-request lookup.
fn resolve_deferred_field(
    source: &CredentialSource,
    env: &impl EnvSource,
) -> Result<DeferredAwsField, Vec<CredentialError>> {
    match source {
        CredentialSource::Env(var_name) => {
            let value = env.get_dynamic(var_name).ok_or_else(|| {
                vec![CredentialError::EnvVarNotFound {
                    var_name: var_name.clone(),
                }]
            })?;
            Ok(DeferredAwsField::Static(SecretString::from(value)))
        }
        CredentialSource::File(_) => Err(vec![CredentialError::FileSourceUnsupported {
            service: "AWS",
        }]),
        CredentialSource::Dynamic(name) => Ok(DeferredAwsField::Dynamic {
            inbound_header_name: format!("{DYNAMIC_HEADER_PREFIX}{name}"),
        }),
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
///
/// `cache` is the caller-owned [`CredentialsCache`]; credential resolution
/// (notably the AWS SDK credential chain) is served from it and refreshed
/// as entries near expiry.
pub async fn sign_request(
    cache: &CredentialsCache,
    credential: &ResolvedAwsCredential,
    region: &str,
    method: &str,
    uri: &str,
    headers: &[(impl AsRef<str>, impl AsRef<str>)],
    body: &[u8],
) -> Result<SignedHeaders, AwsSigningError> {
    let credentials = Box::pin(resolve_credentials(cache, credential)).await?;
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

/// How far before a credential's own `expiry()` the cache entry is
/// evicted. Signing with a credential that expires mid-flight would
/// produce a request AWS rejects, so we refresh slightly early.
const CREDENTIAL_EXPIRY_BUFFER: Duration = Duration::from_secs(60);

/// Cache key for resolved [`Credentials`].
///
/// Only `Sdk` credentials are cached: they otherwise walk the AWS
/// credential chain (IMDS/STS/etc.) on every request. Every `Sdk`
/// credential for a given service draws from the same process credential
/// chain, so keying on the service identity never collides distinct
/// credentials; at worst it stores one entry per service.
///
/// `Explicit` credentials are *not* cached. They're already resolved from
/// config at startup (or read per-request from `dynamic::` headers), so
/// there's nothing expensive to memoize, and caching them would mean
/// holding plaintext secret material in the map keyed by the secrets
/// themselves — not worth it for no gain.
#[derive(Clone, PartialEq, Eq, Hash)]
struct CredentialCacheKey {
    service_name: String,
    service_subdomain: String,
}

/// [`Expiry`] policy that ties a cache entry's lifetime to the resolved
/// credential's own `expiry()`. Credentials with no expiry return `None`,
/// meaning "no time-based eviction".
struct CredentialsExpiry;

impl Expiry<CredentialCacheKey, Credentials> for CredentialsExpiry {
    fn expire_after_create(
        &self,
        _key: &CredentialCacheKey,
        value: &Credentials,
        _created_at: Instant,
    ) -> Option<Duration> {
        let expiry = value.expiry()?;
        // Time remaining until expiry, less a refresh buffer. An already
        // expired (or about-to-expire) credential yields `Duration::ZERO`,
        // so the entry is evicted immediately rather than cached stale.
        Some(
            expiry
                .duration_since(SystemTime::now())
                .unwrap_or(Duration::ZERO)
                .saturating_sub(CREDENTIAL_EXPIRY_BUFFER),
        )
    }
}

/// A cache of resolved AWS credentials, passed into [`sign_request`].
///
/// The `Sdk` path otherwise walks the AWS credential chain (IMDS/STS/etc.)
/// on every request; this reuses temporary credentials until they near
/// expiry. Entries evict per [`CredentialsExpiry`], which keys eviction off
/// each credential's own `expiry()`.
///
/// Construct one at startup with [`CredentialsCache::new`] and share it
/// across requests — it is cheaply cloneable (`Arc`-backed internally).
#[derive(Clone)]
pub struct CredentialsCache {
    inner: Cache<CredentialCacheKey, Credentials>,
}

impl CredentialsCache {
    /// Maximum number of distinct credentials retained. Only `Sdk`
    /// credentials are cached (one entry per service), so real deployments
    /// have a handful; the bound just caps pathological growth.
    const MAX_CAPACITY: u64 = 1024;

    pub fn new() -> Self {
        Self {
            inner: Cache::builder()
                .max_capacity(Self::MAX_CAPACITY)
                .expire_after(CredentialsExpiry)
                .build(),
        }
    }
}

impl Default for CredentialsCache {
    fn default() -> Self {
        Self::new()
    }
}

/// Build the cache key for a credential, or `None` when the credential
/// isn't cached — only `Sdk` credentials are. `Explicit` credentials are
/// already resolved (or read per-request from `dynamic::` headers), so the
/// caller resolves them directly every time.
fn cache_key(credential: &ResolvedAwsCredential) -> Option<CredentialCacheKey> {
    match credential {
        ResolvedAwsCredential::Explicit { .. } => None,
        ResolvedAwsCredential::Sdk {
            service_name,
            service_subdomain,
        } => Some(CredentialCacheKey {
            service_name: service_name.clone(),
            service_subdomain: service_subdomain.clone(),
        }),
    }
}

async fn resolve_credentials(
    cache: &CredentialsCache,
    credential: &ResolvedAwsCredential,
) -> Result<Credentials, AwsSigningError> {
    let Some(key) = cache_key(credential) else {
        // Not cached (an `Explicit` credential): resolve directly.
        return resolve_credentials_uncached(credential).await;
    };
    Box::pin(
        cache
            .inner
            .try_get_with(key, resolve_credentials_uncached(credential)),
    )
    .await
    // `try_get_with` wraps the init error in `Arc`; unwrap it back into
    // a fresh `AwsSigningError` carrying the same message.
    .map_err(|e| AwsSigningError(e.to_string()))
}

async fn resolve_credentials_uncached(
    credential: &ResolvedAwsCredential,
) -> Result<Credentials, AwsSigningError> {
    match credential {
        ResolvedAwsCredential::Explicit {
            access_key_id,
            secret_access_key,
            session_token,
            ..
        } => {
            let ak = expect_static_field(access_key_id, "access_key_id")?;
            let sk = expect_static_field(secret_access_key, "secret_access_key")?;
            let st = session_token
                .as_ref()
                .map(|f| expect_static_field(f, "session_token"))
                .transpose()?;
            Ok(Credentials::new(
                ak.expose_secret().to_owned(),
                sk.expose_secret().to_owned(),
                st.map(|s| s.expose_secret().to_owned()),
                None, // expiration
                "nanogateway",
            ))
        }
        ResolvedAwsCredential::Sdk { .. } => {
            // Build the SDK config using the default credential chain.
            // The region is set to 'us-east-1' just to avoid a slow IMDS
            // lookup; the actual region is always overridden at request
            // time during signing.
            let sdk_config = aws_config::defaults(aws_config::BehaviorVersion::latest())
                .region("us-east-1")
                .load()
                .await;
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

/// Extract the pre-resolved value of a [`DeferredAwsField`]. A `Dynamic`
/// field reaching `sign_request` means the proxy forgot to call
/// [`ResolvedAwsCredential::materialize_dynamic`] before signing —
/// surface a clear error rather than panic so a future caller bug
/// produces a 500 with a useful message instead of a process crash.
fn expect_static_field<'a>(
    field: &'a DeferredAwsField,
    field_name: &'static str,
) -> Result<&'a SecretString, AwsSigningError> {
    match field {
        DeferredAwsField::Static(s) => Ok(s),
        DeferredAwsField::Dynamic {
            inbound_header_name,
        } => Err(AwsSigningError(format!(
            "internal error: sign_request was called with a Dynamic {field_name} \
             ({inbound_header_name}) — caller must materialize_dynamic() first"
        ))),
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
    use http::HeaderValue;
    use nanogateway_config::AwsCred;

    /// Empty `EnvSource` for tests where the resolver shouldn't be
    /// reading process env vars at all (only Dynamic sources, which
    /// resolve from inbound headers per-request).
    struct EmptyEnv;
    impl EnvSource for EmptyEnv {
        fn get(&self, _: nanogateway_config::EnvKey) -> Option<String> {
            None
        }
        fn get_dynamic(&self, _: &str) -> Option<String> {
            None
        }
    }

    /// Build a fully-resolved `Explicit` credential from raw string
    /// values — the post-`materialize_dynamic` shape used as input to
    /// `sign_request` in tests.
    fn explicit_static(
        access_key_id: &str,
        secret_access_key: &str,
        session_token: Option<&str>,
    ) -> ResolvedAwsCredential {
        ResolvedAwsCredential::Explicit {
            access_key_id: DeferredAwsField::Static(SecretString::from(access_key_id.to_owned())),
            secret_access_key: DeferredAwsField::Static(SecretString::from(
                secret_access_key.to_owned(),
            )),
            session_token: session_token
                .map(|s| DeferredAwsField::Static(SecretString::from(s.to_owned()))),
            service_name: "bedrock".to_owned(),
            service_subdomain: "bedrock-runtime".to_owned(),
        }
    }

    /// An arbitrary cache key, for tests that exercise the expiry policy
    /// where the key contents are irrelevant.
    fn dummy_cache_key() -> CredentialCacheKey {
        CredentialCacheKey {
            service_name: "bedrock".to_owned(),
            service_subdomain: "bedrock-runtime".to_owned(),
        }
    }

    // ---------- Explicit / dynamic-field AWS credentials ----------

    #[tokio::test]
    async fn resolve_with_both_dynamic_sources_produces_dynamic_fields() {
        let aws = AwsCred {
            access_key_id: Some(CredentialSource::Dynamic("aws_access_key_id".to_owned())),
            secret_access_key: Some(CredentialSource::Dynamic(
                "aws_secret_access_key".to_owned(),
            )),
            session_token: None,
            service_name: "bedrock".to_owned(),
            service_subdomain: "bedrock-runtime".to_owned(),
        };
        match resolve(&aws, &EmptyEnv).expect("resolve") {
            ResolvedAwsCredential::Explicit {
                access_key_id,
                secret_access_key,
                session_token,
                ..
            } => {
                assert!(
                    matches!(access_key_id, DeferredAwsField::Dynamic { ref inbound_header_name }
                        if inbound_header_name == "nanogateway-dynamic-aws_access_key_id"),
                );
                assert!(matches!(
                    secret_access_key,
                    DeferredAwsField::Dynamic { .. }
                ));
                assert!(session_token.is_none());
            }
            other @ ResolvedAwsCredential::Sdk { .. } => {
                panic!("expected Explicit, got {}", aws_kind(&other))
            }
        }
    }

    // Mixed-mode (env AK + dynamic SK) is supported by the resolver
    // but not unit-tested here — `std::env::set_var` is `unsafe` under
    // the workspace's `-F unsafe-code` lint, and the path is covered
    // by the dispatch logic any-dynamic case anyway. The first test
    // (all-dynamic) exercises the same per-field construction branch.

    fn explicit_dynamic(ak_header: &str, sk_header: &str) -> ResolvedAwsCredential {
        ResolvedAwsCredential::Explicit {
            access_key_id: DeferredAwsField::Dynamic {
                inbound_header_name: ak_header.to_owned(),
            },
            secret_access_key: DeferredAwsField::Dynamic {
                inbound_header_name: sk_header.to_owned(),
            },
            session_token: None,
            service_name: "bedrock".to_owned(),
            service_subdomain: "bedrock-runtime".to_owned(),
        }
    }

    #[test]
    fn materialize_dynamic_with_present_headers_collapses_to_static_fields() {
        let cred = explicit_dynamic(
            "nanogateway-dynamic-aws_access_key_id",
            "nanogateway-dynamic-aws_secret_access_key",
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            "nanogateway-dynamic-aws_access_key_id",
            HeaderValue::from_static("AKIAEXAMPLE"),
        );
        headers.insert(
            "nanogateway-dynamic-aws_secret_access_key",
            HeaderValue::from_static("verySecretKey"),
        );
        let materialized = cred
            .materialize_dynamic(&headers)
            .expect("materialize")
            .expect("Some when at least one field was Dynamic");
        let ResolvedAwsCredential::Explicit {
            access_key_id,
            secret_access_key,
            session_token,
            ..
        } = materialized
        else {
            panic!("materialize_dynamic must produce Explicit");
        };
        match access_key_id {
            DeferredAwsField::Static(s) => assert_eq!(s.expose_secret(), "AKIAEXAMPLE"),
            DeferredAwsField::Dynamic { .. } => {
                panic!("access_key_id must be Static after materialize")
            }
        }
        match secret_access_key {
            DeferredAwsField::Static(s) => assert_eq!(s.expose_secret(), "verySecretKey"),
            DeferredAwsField::Dynamic { .. } => {
                panic!("secret_access_key must be Static after materialize")
            }
        }
        assert!(session_token.is_none());
    }

    #[test]
    fn materialize_dynamic_missing_header_returns_missing_error() {
        let cred = explicit_dynamic("nanogateway-dynamic-ak", "nanogateway-dynamic-sk");
        let headers = HeaderMap::new(); // empty — both AK and SK missing
        let err = match cred.materialize_dynamic(&headers) {
            Err(e) => e,
            Ok(_) => panic!("expected error"),
        };
        // The first missing header (AK) wins — short-circuit semantics.
        match err {
            MaterializeError::MissingHeader { header_name } => {
                assert_eq!(header_name, "nanogateway-dynamic-ak");
            }
            other @ MaterializeError::InvalidHeaderValue { .. } => {
                panic!("expected MissingHeader, got {other:?}")
            }
        }
    }

    #[test]
    fn materialize_dynamic_non_ascii_value_returns_invalid_error() {
        let cred = explicit_dynamic("nanogateway-dynamic-ak", "nanogateway-dynamic-sk");
        let mut headers = HeaderMap::new();
        headers.insert(
            "nanogateway-dynamic-ak",
            HeaderValue::from_bytes(b"AKIA\x80EXAMPLE").unwrap(),
        );
        headers.insert("nanogateway-dynamic-sk", HeaderValue::from_static("sk-ok"));
        let err = match cred.materialize_dynamic(&headers) {
            Err(e) => e,
            Ok(_) => panic!("expected error"),
        };
        match err {
            MaterializeError::InvalidHeaderValue { header_name } => {
                assert_eq!(header_name, "nanogateway-dynamic-ak");
            }
            other @ MaterializeError::MissingHeader { .. } => {
                panic!("expected InvalidHeaderValue, got {other:?}")
            }
        }
    }

    #[test]
    fn materialize_dynamic_returns_none_when_no_field_is_dynamic() {
        // All-Static Explicit and Sdk are already in sign-ready form;
        // calling materialize_dynamic on either is a no-op.
        let static_cred = explicit_static("AKIA", "sk", None);
        let headers = HeaderMap::new();
        assert!(
            static_cred
                .materialize_dynamic(&headers)
                .expect("ok")
                .is_none()
        );
    }

    fn aws_kind(c: &ResolvedAwsCredential) -> &'static str {
        match c {
            ResolvedAwsCredential::Explicit { .. } => "Explicit",
            ResolvedAwsCredential::Sdk { .. } => "Sdk",
        }
    }

    #[test]
    fn sign_request_with_dynamic_field_errors_clearly() {
        // A Dynamic field that wasn't materialized before sign_request
        // is a caller bug; we should surface it as a clear error rather
        // than panic or silently sign with empty credentials.
        let cred = explicit_dynamic("nanogateway-dynamic-ak", "nanogateway-dynamic-sk");
        let cache = CredentialsCache::new();
        let rt = tokio::runtime::Runtime::new().expect("create runtime");
        let err = match rt.block_on(sign_request(
            &cache,
            &cred,
            "us-east-1",
            "POST",
            "/model/invoke",
            &[("Host", "bedrock-runtime.us-east-1.amazonaws.com")],
            b"{}",
        )) {
            Err(e) => e,
            Ok(_) => panic!("must error on un-materialized Dynamic field"),
        };
        let msg = format!("{err}");
        assert!(
            msg.contains("materialize_dynamic"),
            "error should point caller to materialize_dynamic, got: {msg}",
        );
    }

    #[test]
    fn test_sign_request_produces_auth_headers() {
        let credential = explicit_static(
            "AKIAIOSFODNN7EXAMPLE",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            None,
        );

        let headers: Vec<(&str, &str)> = vec![("Host", "bedrock-runtime.us-east-1.amazonaws.com")];

        let body = br#"{"model":"test"}"#;
        let cache = CredentialsCache::new();
        let rt = tokio::runtime::Runtime::new().expect("create runtime");
        let result = rt
            .block_on(sign_request(
                &cache,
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
        let credential = explicit_static(
            "AKIAIOSFODNN7EXAMPLE",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            Some("FwoGZXIvYXdzEBYaDH"),
        );

        let headers: Vec<(&str, &str)> = vec![("Host", "bedrock-runtime.us-east-1.amazonaws.com")];

        let cache = CredentialsCache::new();
        let rt = tokio::runtime::Runtime::new().expect("create runtime");
        let result = rt
            .block_on(sign_request(
                &cache,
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

    // ---------- Credential cache ----------

    #[test]
    fn cache_key_explicit_is_never_cached() {
        // `Explicit` credentials are resolved directly every time — whether
        // their fields are static or dynamic, they get no cache entry.
        assert!(cache_key(&explicit_static("AKIA", "secret", None)).is_none());
        assert!(cache_key(&explicit_static("AKIA", "secret", Some("tok"))).is_none());
        assert!(
            cache_key(&explicit_dynamic(
                "nanogateway-dynamic-ak",
                "nanogateway-dynamic-sk"
            ))
            .is_none()
        );
    }

    #[test]
    fn expiry_policy_none_for_credentials_without_expiry() {
        // Static `Explicit` credentials carry no expiry → no time eviction.
        let creds = Credentials::new("ak", "sk", None, None, "test");
        let key = dummy_cache_key();
        assert_eq!(
            CredentialsExpiry.expire_after_create(&key, &creds, Instant::now()),
            None
        );
    }

    #[test]
    fn expiry_policy_subtracts_refresh_buffer() {
        let expires_at = SystemTime::now() + Duration::from_secs(3600);
        let creds = Credentials::new("ak", "sk", None, Some(expires_at), "test");
        let key = dummy_cache_key();
        let ttl = CredentialsExpiry
            .expire_after_create(&key, &creds, Instant::now())
            .expect("credentials with an expiry must yield a TTL");
        // ~3600s minus the 60s buffer; allow slack for clock movement.
        assert!(
            ttl <= Duration::from_secs(3600) - CREDENTIAL_EXPIRY_BUFFER
                && ttl
                    > Duration::from_secs(3600) - CREDENTIAL_EXPIRY_BUFFER - Duration::from_secs(5),
            "unexpected ttl: {ttl:?}"
        );
    }

    #[test]
    fn expiry_policy_already_expired_evicts_immediately() {
        let expired = SystemTime::now() - Duration::from_secs(10);
        let creds = Credentials::new("ak", "sk", None, Some(expired), "test");
        let key = dummy_cache_key();
        assert_eq!(
            CredentialsExpiry.expire_after_create(&key, &creds, Instant::now()),
            Some(Duration::ZERO)
        );
    }

    #[tokio::test]
    async fn resolve_credentials_explicit_resolves_but_is_not_cached() {
        let cache = CredentialsCache::new();
        let cred = explicit_static("AKIACACHETEST", "cache-secret", None);
        let first = Box::pin(resolve_credentials(&cache, &cred))
            .await
            .expect("resolve");
        let second = Box::pin(resolve_credentials(&cache, &cred))
            .await
            .expect("resolve");
        // Explicit credentials resolve directly each time and produce the
        // configured value; none of it is retained in the cache.
        assert_eq!(first.access_key_id(), "AKIACACHETEST");
        assert_eq!(second.access_key_id(), "AKIACACHETEST");
        assert!(cache_key(&cred).is_none(), "Explicit must not be cached");
        cache.inner.run_pending_tasks().await;
        assert_eq!(cache.inner.entry_count(), 0, "cache must stay empty");
    }
}
