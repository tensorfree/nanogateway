//! Admin-key bearer-auth plugin.
//!
//! Single job: validate `Authorization: Bearer <token>` against a
//! pre-shared admin API key supplied by the operator at startup
//! (typically via `NANOGATEWAY_ADMIN_API_KEY`). No Postgres, no cache —
//! the comparison is a constant-time hash check.
//!
//! Designed for the **admin port plugin chain** so administrative
//! endpoints (`/v1/api_keys/...`, `/v1/cassettes/...`, future
//! configuration routes) can authenticate without dragging in
//! Postgres-backed identity. This separation also makes the admin port
//! testable without an auth-DB running.

use async_trait::async_trait;
use bytes::Bytes;
use http::StatusCode;
use nanogateway_plugin::{Decision, Phase, Plugin, RequestCtx, ResponseBody};
use secrecy::{ExposeSecret, SecretString};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use thiserror::Error;

const PHASES: &[Phase] = &[Phase::PostAuth];

#[derive(Debug, Error)]
pub enum AdminKeyConfigError {
    #[error("admin api key must not be empty")]
    Empty,
}

pub struct AdminKeyAuthPlugin {
    id: String,
    expected_hash: [u8; 32],
}

impl AdminKeyAuthPlugin {
    /// Build a plugin from an already-loaded secret. Hashes the key
    /// once at startup so the per-request path runs a fixed-time SHA-256
    /// of the incoming token + a constant-time eq — no length leak.
    pub fn new(
        id: impl Into<String>,
        admin_api_key: &SecretString,
    ) -> Result<Self, AdminKeyConfigError> {
        let raw = admin_api_key.expose_secret();
        if raw.is_empty() {
            return Err(AdminKeyConfigError::Empty);
        }
        Ok(Self {
            id: id.into(),
            expected_hash: Sha256::digest(raw.as_bytes()).into(),
        })
    }
}

#[async_trait]
impl Plugin for AdminKeyAuthPlugin {
    fn id(&self) -> &str {
        &self.id
    }

    fn phases(&self) -> &[Phase] {
        PHASES
    }

    async fn on_request(&self, ctx: &mut RequestCtx, _phase: Phase) -> Decision {
        let provided = ctx
            .request
            .headers
            .get(http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.strip_prefix("Bearer "));

        let ok = match provided {
            Some(token) => {
                let provided_hash: [u8; 32] = Sha256::digest(token.as_bytes()).into();
                bool::from(provided_hash.ct_eq(&self.expected_hash))
            }
            None => false,
        };

        if ok {
            Decision::Continue
        } else {
            Decision::Respond {
                status: StatusCode::UNAUTHORIZED,
                headers: Vec::new(),
                body: ResponseBody::Buffered(Bytes::from_static(br#"{"error":"unauthorized"}"#)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use http::{HeaderMap, HeaderValue, Method};
    use nanogateway_plugin::{
        CelEvaluator, Identity, InMemoryStateBackend, RequestSnapshot, TagMap,
    };

    use super::*;

    fn ctx(headers: HeaderMap) -> RequestCtx {
        RequestCtx {
            identity: Identity::default(),
            request: RequestSnapshot {
                method: Method::POST,
                path: "/v1/api_keys".to_owned(),
                headers,
                body: None,
            },
            tags: TagMap::new(),
            state_backend: Arc::new(InMemoryStateBackend::new()),
            cel: Arc::new(CelEvaluator::new()),
            pending_extensions: http::Extensions::new(),
        }
    }

    #[tokio::test]
    async fn accepts_matching_bearer() {
        let key = SecretString::from("the-secret".to_owned());
        let plugin = AdminKeyAuthPlugin::new("auth.admin_key", &key).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            HeaderValue::from_static("Bearer the-secret"),
        );
        let mut c = ctx(headers);
        assert!(matches!(
            plugin.on_request(&mut c, Phase::PostAuth).await,
            Decision::Continue
        ));
    }

    #[tokio::test]
    async fn rejects_wrong_bearer() {
        let key = SecretString::from("the-secret".to_owned());
        let plugin = AdminKeyAuthPlugin::new("auth.admin_key", &key).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("authorization", HeaderValue::from_static("Bearer nope"));
        let mut c = ctx(headers);
        match plugin.on_request(&mut c, Phase::PostAuth).await {
            Decision::Respond { status, .. } => {
                assert_eq!(status, StatusCode::UNAUTHORIZED);
            }
            other => panic!("expected 401, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn rejects_missing_header() {
        let key = SecretString::from("the-secret".to_owned());
        let plugin = AdminKeyAuthPlugin::new("auth.admin_key", &key).unwrap();
        let mut c = ctx(HeaderMap::new());
        assert!(matches!(
            plugin.on_request(&mut c, Phase::PostAuth).await,
            Decision::Respond { .. }
        ));
    }

    #[tokio::test]
    async fn empty_key_at_construction_fails() {
        let key = SecretString::from("".to_owned());
        assert!(matches!(
            AdminKeyAuthPlugin::new("auth.admin_key", &key),
            Err(AdminKeyConfigError::Empty)
        ));
    }
}
