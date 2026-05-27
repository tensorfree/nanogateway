//! GCP credential resolution for nanogateway.
//!
//! Thin wrapper over `google-cloud-auth`'s Application Default Credentials
//! chain. For a [`GcpCredential`] config, [`resolve`] builds a cached
//! `Credentials` handle; per request we call [`prepare_headers`] to fetch the
//! authorization headers (cache-hot once the token is warmed).

use google_cloud_auth::credentials::{
    Builder, CacheableResource, Credentials, external_account, impersonated, service_account,
    user_account,
};
use http::{Extensions, HeaderMap};
use nanogateway_config::{
    CredentialError, CredentialSource, EnvSource, GcpCredential, LiteralOrCredentialSource,
    env::gcp::QUOTA_PROJECT,
};
use serde_json::Value;
use std::path::Path;

const DEFAULT_SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";

/// A resolved GCP credential: a cached `Credentials` handle whose `.headers()`
/// returns the auth headers to merge into an outbound request.
#[derive(Clone, Debug)]
pub struct ResolvedGcpCredential {
    credentials: Credentials,
}

/// Resolve a [`GcpCredential`] into a [`ResolvedGcpCredential`].
///
/// Startup validation: after building, this calls `.headers()` once to force
/// the first token fetch. Any failure aborts startup with a clear error rather
/// than deferring it to the first request. Off-GCP metadata-server fallback
/// may block up to ~30 s when ADC is misconfigured; treat this as the "fail
/// loudly at boot" signal.
///
/// Chain walking (the `Credential::fallback` field) is handled by the caller.
pub async fn resolve(
    gcp: &GcpCredential,
    env: &impl EnvSource,
) -> Result<ResolvedGcpCredential, Vec<CredentialError>> {
    let quota_project = resolve_quota_project(
        env.get(QUOTA_PROJECT).as_deref(),
        gcp.quota_project.as_ref(),
        env,
    )?;

    let credentials = build_credentials(gcp, quota_project).map_err(|e| vec![e])?;

    // Startup validation: force token fetch so misconfig fails fast.
    credentials
        .headers(Extensions::new())
        .await
        .map_err(|e| vec![CredentialError::GcpResolve(format!("token fetch: {e}"))])?;

    Ok(ResolvedGcpCredential { credentials })
}

/// Produce the HTTP headers to merge into an outbound request. Cache-hot in
/// steady state; the `google-cloud-auth` crate refreshes tokens in the
/// background before expiry.
///
/// Returns `x-goog-user-project` too when a quota project is configured.
pub async fn prepare_headers(
    cred: &ResolvedGcpCredential,
) -> Result<Vec<(String, String)>, GcpAuthError> {
    let cached = cred
        .credentials
        .headers(Extensions::new())
        .await
        .map_err(|e| GcpAuthError(format!("token fetch: {e}")))?;
    let header_map = match cached {
        CacheableResource::New { data, .. } => data,
        CacheableResource::NotModified => {
            // We passed no EntityTag, so the SDK should always return `New`.
            return Err(GcpAuthError(
                "credentials returned NotModified without an EntityTag".to_owned(),
            ));
        }
    };
    header_map_to_pairs(&header_map)
}

fn header_map_to_pairs(map: &HeaderMap) -> Result<Vec<(String, String)>, GcpAuthError> {
    map.iter()
        .map(|(name, value)| {
            let v = value
                .to_str()
                .map_err(|e| GcpAuthError(format!("non-ascii header value: {e}")))?;
            Ok((name.as_str().to_owned(), v.to_owned()))
        })
        .collect()
}

fn build_credentials(
    gcp: &GcpCredential,
    quota_project: Option<String>,
) -> Result<Credentials, CredentialError> {
    match &gcp.credentials_file {
        Some(path) => build_from_file(path, gcp.scopes.as_deref(), quota_project),
        None => build_from_adc(gcp.scopes.as_deref(), quota_project),
    }
}

fn build_from_adc(
    scopes: Option<&[String]>,
    quota_project: Option<String>,
) -> Result<Credentials, CredentialError> {
    let mut builder = Builder::default();
    if let Some(s) = scopes {
        builder = builder.with_scopes(s.to_vec());
    }
    if let Some(qp) = quota_project {
        builder = builder.with_quota_project_id(qp);
    }
    builder
        .build()
        .map_err(|e| CredentialError::GcpResolve(e.to_string()))
}

/// Build a `Credentials` from an explicit ADC-compatible JSON file. Dispatches
/// on the JSON's `type` field to the matching `google-cloud-auth` sub-builder.
/// This mirrors (and intentionally narrows to the file-only path) the crate's
/// internal `build_credentials` dispatch, since `Builder::default()` cannot be
/// pointed at a specific file — it always reads `GOOGLE_APPLICATION_CREDENTIALS`
/// or the well-known file.
fn build_from_file(
    path: &Path,
    scopes: Option<&[String]>,
    quota_project: Option<String>,
) -> Result<Credentials, CredentialError> {
    let contents = std::fs::read_to_string(path)
        .map_err(|e| CredentialError::GcpResolve(format!("reading {}: {e}", path.display())))?;
    let json: Value = serde_json::from_str(&contents)
        .map_err(|e| CredentialError::GcpResolve(format!("parsing {}: {e}", path.display())))?;
    let cred_type = json
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            CredentialError::GcpResolve(format!(
                "{}: missing or non-string `type` field",
                path.display()
            ))
        })?
        .to_owned();

    let effective_scopes: Vec<String> = scopes
        .map(|s| s.to_vec())
        .unwrap_or_else(|| vec![DEFAULT_SCOPE.to_owned()]);

    let build = |result: google_cloud_auth::build_errors::Error| {
        CredentialError::GcpResolve(format!("{}: {result}", path.display()))
    };

    match cred_type.as_str() {
        "service_account" => {
            let mut b = service_account::Builder::new(json).with_access_specifier(
                service_account::AccessSpecifier::from_scopes(effective_scopes),
            );
            if let Some(qp) = quota_project {
                b = b.with_quota_project_id(qp);
            }
            b.build().map_err(build)
        }
        "authorized_user" => {
            let mut b = user_account::Builder::new(json).with_scopes(effective_scopes);
            if let Some(qp) = quota_project {
                b = b.with_quota_project_id(qp);
            }
            b.build().map_err(build)
        }
        "impersonated_service_account" => {
            let mut b = impersonated::Builder::new(json).with_scopes(effective_scopes);
            if let Some(qp) = quota_project {
                b = b.with_quota_project_id(qp);
            }
            b.build().map_err(build)
        }
        "external_account" => {
            let mut b = external_account::Builder::new(json).with_scopes(effective_scopes);
            if let Some(qp) = quota_project {
                b = b.with_quota_project_id(qp);
            }
            b.build().map_err(build)
        }
        other => Err(CredentialError::GcpResolve(format!(
            "{}: unsupported credential `type` = `{other}`",
            path.display()
        ))),
    }
}

/// Decide the effective `quota_project`, matching the SDK's precedence:
/// `GOOGLE_CLOUD_QUOTA_PROJECT` env wins over the configured value. This is
/// what `Builder` does internally for the ADC path; we apply it uniformly so
/// the file-based path stays consistent and `x-goog-user-project` attribution
/// doesn't depend on which credential discovery branch we took.
fn resolve_quota_project(
    env_value: Option<&str>,
    config: Option<&LiteralOrCredentialSource>,
    env: &impl EnvSource,
) -> Result<Option<String>, Vec<CredentialError>> {
    if let Some(v) = env_value
        && !v.is_empty()
    {
        return Ok(Some(v.to_owned()));
    }
    match config {
        Some(src) => Ok(Some(resolve_literal_or_env(src, env)?)),
        None => Ok(None),
    }
}

fn resolve_literal_or_env(
    src: &LiteralOrCredentialSource,
    env: &impl EnvSource,
) -> Result<String, Vec<CredentialError>> {
    match src {
        LiteralOrCredentialSource::Literal(v) => Ok(v.clone()),
        LiteralOrCredentialSource::Env(var_name) => {
            resolve_env(&CredentialSource::Env(var_name.clone()), env)
        }
    }
}

fn resolve_env(
    source: &CredentialSource,
    env: &impl EnvSource,
) -> Result<String, Vec<CredentialError>> {
    match source {
        CredentialSource::Env(var_name) => env.get_dynamic(var_name).ok_or_else(|| {
            vec![CredentialError::EnvVarNotFound {
                var_name: var_name.clone(),
            }]
        }),
        CredentialSource::File(_) => Err(vec![CredentialError::FileSourceUnsupported {
            service: "GCP",
        }]),
        // GCP auth uses ADC-managed Bearer tokens with periodic refresh and
        // optional `x-goog-user-project` for billing; a single per-request
        // header can't replace that flow. Reject at startup rather than
        // pretend to support it.
        CredentialSource::Dynamic(_) => Err(vec![CredentialError::Other(
            "`dynamic::` credential source is not supported for GCP — \
             ADC-managed Bearer tokens refresh on a schedule and can't be \
             replaced by a single inbound header. Use `env::` for the quota \
             project, or leave GCP credentials to the ADC chain."
                .to_owned(),
        )]),
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct GcpAuthError(String);

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tempfile::NamedTempFile;

    /// `EnvSource` whose lookups always return `None`. The `_resolve_quota_project_*`
    /// tests want behavior identical to a process with the relevant vars unset;
    /// `_test_resolve_quota_project_env_missing` wants the `Env(_)` source to fail
    /// because the var is unset (rather than depending on the surrounding shell).
    struct EmptyEnv;

    impl EnvSource for EmptyEnv {
        fn get(&self, _: nanogateway_config::EnvKey) -> Option<String> {
            None
        }
        fn get_dynamic(&self, _: &str) -> Option<String> {
            None
        }
    }

    #[tokio::test]
    async fn test_resolve_missing_credentials_file() {
        let gcp = GcpCredential {
            credentials_file: Some(PathBuf::from("/nonexistent/path/to/gcp.json")),
            scopes: None,
            quota_project: None,
        };
        let err = resolve(&gcp, &EmptyEnv).await.unwrap_err();
        match err.as_slice() {
            [CredentialError::GcpResolve(msg)] => {
                assert!(msg.contains("/nonexistent"), "unexpected msg: {msg}");
            }
            other => panic!("expected single GcpResolve, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_resolve_malformed_json() {
        let mut f = NamedTempFile::new().expect("tempfile");
        std::io::Write::write_all(&mut f, b"{ not json").expect("write");
        let gcp = GcpCredential {
            credentials_file: Some(f.path().to_path_buf()),
            scopes: None,
            quota_project: None,
        };
        let err = resolve(&gcp, &EmptyEnv).await.unwrap_err();
        match err.as_slice() {
            [CredentialError::GcpResolve(msg)] => {
                assert!(msg.contains("parsing"), "unexpected msg: {msg}");
            }
            other => panic!("expected parsing error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_resolve_missing_type_field() {
        let mut f = NamedTempFile::new().expect("tempfile");
        std::io::Write::write_all(&mut f, b"{\"foo\": \"bar\"}").expect("write");
        let gcp = GcpCredential {
            credentials_file: Some(f.path().to_path_buf()),
            scopes: None,
            quota_project: None,
        };
        let err = resolve(&gcp, &EmptyEnv).await.unwrap_err();
        match err.as_slice() {
            [CredentialError::GcpResolve(msg)] => {
                assert!(msg.contains("`type`"), "unexpected msg: {msg}");
            }
            other => panic!("expected type-field error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_resolve_unknown_type_field() {
        let mut f = NamedTempFile::new().expect("tempfile");
        std::io::Write::write_all(&mut f, b"{\"type\": \"api_key\"}").expect("write");
        let gcp = GcpCredential {
            credentials_file: Some(f.path().to_path_buf()),
            scopes: None,
            quota_project: None,
        };
        let err = resolve(&gcp, &EmptyEnv).await.unwrap_err();
        match err.as_slice() {
            [CredentialError::GcpResolve(msg)] => {
                assert!(
                    msg.contains("unsupported") && msg.contains("api_key"),
                    "unexpected msg: {msg}"
                );
            }
            other => panic!("expected unsupported-type error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_resolve_quota_project_env_missing() {
        let gcp = GcpCredential {
            credentials_file: None,
            scopes: None,
            quota_project: Some(LiteralOrCredentialSource::Env(
                "_NANOGATEWAY_GCP_TEST_UNSET_VAR_zxq".to_owned(),
            )),
        };
        let err = resolve(&gcp, &EmptyEnv).await.unwrap_err();
        match err.as_slice() {
            [CredentialError::EnvVarNotFound { var_name }] => {
                assert_eq!(var_name, "_NANOGATEWAY_GCP_TEST_UNSET_VAR_zxq");
            }
            other => panic!("expected EnvVarNotFound, got {other:?}"),
        }
    }

    #[test]
    fn test_quota_project_env_wins_over_config() {
        let config = LiteralOrCredentialSource::Literal("from-config".to_owned());
        let resolved =
            resolve_quota_project(Some("from-env"), Some(&config), &EmptyEnv).expect("resolve");
        assert_eq!(resolved.as_deref(), Some("from-env"));
    }

    #[test]
    fn test_quota_project_falls_back_to_config_when_env_unset() {
        let config = LiteralOrCredentialSource::Literal("from-config".to_owned());
        let resolved = resolve_quota_project(None, Some(&config), &EmptyEnv).expect("resolve");
        assert_eq!(resolved.as_deref(), Some("from-config"));
    }

    #[test]
    fn test_quota_project_falls_back_to_config_when_env_empty() {
        // Empty env is treated as unset, matching shell semantics where an
        // exported-but-empty var should not silently nuke a configured value.
        let config = LiteralOrCredentialSource::Literal("from-config".to_owned());
        let resolved = resolve_quota_project(Some(""), Some(&config), &EmptyEnv).expect("resolve");
        assert_eq!(resolved.as_deref(), Some("from-config"));
    }

    #[test]
    fn test_quota_project_none_when_neither_set() {
        let resolved = resolve_quota_project(None, None, &EmptyEnv).expect("resolve");
        assert!(resolved.is_none());
    }

    #[test]
    fn test_quota_project_uses_env_when_no_config() {
        let resolved = resolve_quota_project(Some("from-env"), None, &EmptyEnv).expect("resolve");
        assert_eq!(resolved.as_deref(), Some("from-env"));
    }
}
