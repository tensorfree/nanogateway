//! Proxy-port bearer authentication as a [`Plugin`].
//!
//! This is the plugin form of what used to live as an axum tower
//! middleware (`tensorzero_auth::middleware::tensorzero_auth_middleware`).
//! Moving it into the chain has two payoffs:
//!
//! 1. **One model.** Every request-side gate the gateway does is a
//!    plugin: auth, rate-limit, VCR replay, future caching, future
//!    redaction. Operators see one configuration shape and one ordering
//!    discipline.
//! 2. **Testable in-process.** The harness in `nanogateway-plugin`'s
//!    `test_support` module lets a test instantiate this plugin against a
//!    test Postgres pool (or a mocked `AuthResult`) and drive requests
//!    without ever spawning the gateway binary.
//!
//! The plugin runs in `Phase::PostAuth` and must register **first** in
//! the chain — subsequent plugins (rate-limit scope_key reads
//! `identity.workspace`, VCR `tenant` reads `identity.team_id`) depend
//! on it having populated the identity. The binary's chain assembly
//! enforces this; see `nanogateway::plugins::build_chain`.
//!
//! On success, the plugin:
//! - mutates `ctx.identity` (`user_id`, `workspace`, `team_id`,
//!   `api_key_id`) so downstream plugins see the populated identity;
//! - publishes a `tensorzero_auth::middleware::RequestApiKeyExtension`
//!   into `ctx.pending_extensions` so the proxy handler can read it via
//!   `Extension<RequestApiKeyExtension>` exactly as it did when auth
//!   was a tower middleware.
//!
//! On failure, the plugin returns `Decision::Respond` with a 401 and a
//! body shaped like the original middleware's (so existing API
//! consumers don't see a contract change).

use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use http::{HeaderName, HeaderValue, StatusCode};
use moka::sync::Cache;
use nanogateway_plugin::{Decision, Phase, Plugin, RequestCtx, ResponseBody};
use serde_json::json;
use tensorzero_auth::key::{TensorZeroApiKey, TensorZeroAuthError};
use tensorzero_auth::middleware::RequestApiKeyExtension;
use tensorzero_auth::postgres::AuthResult;

const PHASES: &[Phase] = &[Phase::PostAuth];

/// The plugin. Constructed by the binary from the live `AuthRuntime`
/// (Postgres pool + optional cache). Cheap to clone (everything inside
/// is `Arc`-shaped); we don't bother because the binary holds exactly
/// one instance per gateway.
pub struct BearerAuthPlugin {
    id: String,
    pool: sqlx::PgPool,
    cache: Option<Cache<String, AuthResult>>,
    /// Returned in the 401 body when `true`. Mirrors the
    /// `tensorzero_auth_middleware`'s `error_json` knob — some API
    /// shapes (OpenAI-compatible routes) want a richer body; others
    /// want plain text.
    error_json: bool,
}

impl BearerAuthPlugin {
    pub fn new(
        id: impl Into<String>,
        pool: sqlx::PgPool,
        cache: Option<Cache<String, AuthResult>>,
    ) -> Self {
        Self {
            id: id.into(),
            pool,
            cache,
            error_json: false,
        }
    }

    pub fn with_error_json(mut self, on: bool) -> Self {
        self.error_json = on;
        self
    }
}

#[async_trait]
impl Plugin for BearerAuthPlugin {
    fn id(&self) -> &str {
        &self.id
    }

    fn phases(&self) -> &[Phase] {
        PHASES
    }

    async fn on_request(&self, ctx: &mut RequestCtx, _phase: Phase) -> Decision {
        let raw_key = match extract_bearer(ctx) {
            Ok(k) => k,
            Err(err) => return unauthorized(self.error_json, &err),
        };
        let parsed = match TensorZeroApiKey::parse(&raw_key) {
            Ok(p) => p,
            Err(err) => return unauthorized(self.error_json, &err.to_string()),
        };

        let result = match self.lookup(&parsed).await {
            Ok(r) => r,
            Err(err) => return unauthorized(self.error_json, &err),
        };

        let key_info = match result {
            AuthResult::Success(info) => {
                if let Some(expires_at) = info.expires_at
                    && expires_at <= Utc::now()
                {
                    return unauthorized(
                        self.error_json,
                        &format!("API key expired at: {expires_at}"),
                    );
                }
                info
            }
            AuthResult::Disabled(at, _) => {
                return unauthorized(self.error_json, &format!("API key was disabled at: {at}"));
            }
            AuthResult::Expired(at, _) => {
                return unauthorized(self.error_json, &format!("API key expired at: {at}"));
            }
            AuthResult::MissingKey => {
                return unauthorized(
                    self.error_json,
                    "Provided API key does not exist in the database",
                );
            }
        };

        // Populate identity for downstream plugins (rate-limit reads
        // `identity.workspace`, VCR reads `identity.team_id`, etc.).
        ctx.identity.user_id = Some(key_info.public_id.clone());
        ctx.identity.workspace = Some(key_info.workspace.clone());
        ctx.identity.api_key_id = Some(key_info.public_id.clone());
        // `team_id` doesn't have a 1:1 in `KeyInfo`; downstream code
        // that needs it can derive from `workspace`.

        // Publish the API-key extension so the proxy handler's
        // `Option<Extension<RequestApiKeyExtension>>` extractor sees it
        // exactly as it did when auth was a tower middleware. The chain
        // merges `pending_extensions` into `parts.extensions` before
        // forwarding upstream.
        ctx.pending_extensions.insert(RequestApiKeyExtension {
            api_key: Arc::new(parsed),
            key_info,
        });
        Decision::Continue
    }
}

impl BearerAuthPlugin {
    /// Cache check, then DB lookup. Same control flow as the original
    /// middleware: cache hit short-circuits; cache miss issues the
    /// `postgres::check_key` query and back-populates the cache.
    async fn lookup(&self, parsed: &TensorZeroApiKey) -> Result<AuthResult, String> {
        if let Some(cache) = &self.cache
            && let Some(hit) = cache.get(&parsed.cache_key())
        {
            return Ok(hit);
        }
        let result = tensorzero_auth::postgres::check_key(parsed, &self.pool)
            .await
            .map_err(|e: TensorZeroAuthError| e.to_string())?;
        if let Some(cache) = &self.cache {
            cache.insert(parsed.cache_key(), result.clone());
        }
        Ok(result)
    }
}

fn extract_bearer(ctx: &RequestCtx) -> Result<String, String> {
    let header = ctx
        .request
        .headers
        .get(http::header::AUTHORIZATION)
        .ok_or_else(|| "Authorization header is required".to_owned())?;
    let value = header
        .to_str()
        .map_err(|e| format!("Invalid authorization header: {e}"))?;
    let raw = value
        .strip_prefix("Bearer ")
        .ok_or_else(|| "Authorization header must start with 'Bearer '".to_owned())?;
    Ok(raw.to_owned())
}

fn unauthorized(error_json: bool, message: &str) -> Decision {
    let body_str = if error_json {
        json!({"error": format!("TensorZero authentication error: {message}")}).to_string()
    } else {
        format!("TensorZero authentication error: {message}")
    };
    let mut headers = Vec::new();
    if error_json {
        headers.push((
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("application/json"),
        ));
    }
    Decision::Respond {
        status: StatusCode::UNAUTHORIZED,
        headers,
        body: ResponseBody::Buffered(bytes::Bytes::from(body_str)),
    }
}
