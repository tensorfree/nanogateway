//! Admin REST API state, middleware, and `/v1/api_keys` handlers.
//!
//! The route table that wires these together lives in `crate::router::admin_router`.
//! Each handler returns JSON; errors come back as `{"error": "..."}` with an
//! appropriate HTTP status.

use axum::Json;
use axum::extract::{Path, Query, Request, State};
use axum::http::{self, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use nanogateway_config::UserIdentifier;
use secrecy::ExposeSecret;
use serde::{Deserialize, Deserializer};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use subtle::ConstantTimeEq;
use tensorzero_auth::constants::{DEFAULT_ORGANIZATION, DEFAULT_WORKSPACE};
use tensorzero_auth::key::TensorZeroAuthError;
use tensorzero_auth::postgres::{
    create_key, disable_key, get_key_info, list_key_info, update_key_description,
};

/// State for the admin router. Built in `main.rs` from `AuthRuntime` and
/// shared with the admin-key middleware + the `/v1/api_keys` handlers.
pub struct AdminState {
    pub pool: sqlx::PgPool,
    /// SHA-256 of the admin API key, precomputed at startup. We compare
    /// hashes (not raw tokens) so the per-request path has no
    /// length-dependent branch — see `admin_auth_middleware`.
    pub admin_api_key_hash: [u8; 32],
}

impl AdminState {
    pub fn new(pool: sqlx::PgPool, admin_api_key: &secrecy::SecretString) -> Self {
        Self {
            pool,
            admin_api_key_hash: Sha256::digest(admin_api_key.expose_secret().as_bytes()).into(),
        }
    }
}

/// Constant-time bearer-token check against the admin API key. We hash both
/// the expected and provided tokens to fixed-length 32-byte digests before
/// `ct_eq`, so there is no length-dependent fast path that would leak the
/// admin key's length via timing. Hashing the provided token takes time
/// proportional to attacker-supplied input length, which the attacker
/// already knows, so it leaks nothing about the secret.
pub(crate) async fn admin_auth_middleware(
    State(state): State<Arc<AdminState>>,
    request: Request,
    next: Next,
) -> Response {
    let provided = request
        .headers()
        .get(http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "));
    let ok = provided.is_some_and(|provided| {
        let provided_hash: [u8; 32] = Sha256::digest(provided.as_bytes()).into();
        bool::from(provided_hash.ct_eq(&state.admin_api_key_hash))
    });
    if !ok {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "unauthorized"})),
        )
            .into_response();
    }
    next.run(request).await
}

pub(crate) async fn admin_not_found() -> Response {
    (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))).into_response()
}

// ---- /v1/api_keys handlers ------------------------------------------------

#[derive(Deserialize)]
pub(crate) struct CreateBody {
    /// Workspace name to associate the new key with. Banned from starting with
    /// `tensorzero::` since this is a fresh user-defined identifier; the
    /// reserved prefix is for built-in workspaces (e.g. `tensorzero::system`).
    workspace: Option<UserIdentifier>,
    description: Option<String>,
    /// RFC3339 timestamp; rejected if it's in the past. `chrono`'s serde
    /// impl handles the parsing; serde returns a 400 with the parse error
    /// message when the field is malformed.
    expires_at: Option<DateTime<Utc>>,
}

pub(crate) async fn create_api_key(
    State(state): State<Arc<AdminState>>,
    Json(body): Json<CreateBody>,
) -> Response {
    let workspace = body.workspace.as_deref().unwrap_or(DEFAULT_WORKSPACE);
    if let Some(expires_at) = body.expires_at
        && expires_at <= Utc::now()
    {
        return error_response(
            StatusCode::BAD_REQUEST,
            "`expires_at` must be in the future",
        );
    }
    let key = match create_key(
        DEFAULT_ORGANIZATION,
        workspace,
        body.description.as_deref(),
        body.expires_at,
        &state.pool,
    )
    .await
    {
        Ok(k) => k,
        Err(e) => return auth_error_response(e),
    };
    (
        StatusCode::OK,
        Json(json!({"api_key": key.expose_secret()})),
    )
        .into_response()
}

#[derive(Deserialize)]
pub(crate) struct ListQuery {
    workspace: Option<String>,
    limit: Option<u32>,
    offset: Option<u32>,
}

pub(crate) async fn list_api_keys(
    State(state): State<Arc<AdminState>>,
    Query(query): Query<ListQuery>,
) -> Response {
    let keys = match list_key_info(
        Some(DEFAULT_ORGANIZATION.to_string()),
        query.workspace,
        query.limit,
        query.offset,
        &state.pool,
    )
    .await
    {
        Ok(keys) => keys,
        Err(e) => return auth_error_response(e),
    };
    (StatusCode::OK, Json(json!({"keys": keys}))).into_response()
}

pub(crate) async fn get_api_key(
    State(state): State<Arc<AdminState>>,
    Path(public_id): Path<String>,
) -> Response {
    match get_key_info(&public_id, &state.pool).await {
        Ok(Some(key)) => (StatusCode::OK, Json(key)).into_response(),
        Ok(None) => error_response(StatusCode::NOT_FOUND, "api key not found"),
        Err(e) => auth_error_response(e),
    }
}

#[derive(Deserialize)]
pub(crate) struct PatchBody {
    /// Tri-state: omitted (`None`) leaves the field unchanged; `Some(None)`
    /// (explicit `null`) clears it; `Some(Some(s))` sets it. RFC 5789 PATCH
    /// semantics — an empty body must not silently clobber existing values.
    #[serde(default, deserialize_with = "deserialize_optional_field")]
    description: Option<Option<String>>,
}

fn deserialize_optional_field<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

pub(crate) async fn patch_api_key(
    State(state): State<Arc<AdminState>>,
    Path(public_id): Path<String>,
    Json(body): Json<PatchBody>,
) -> Response {
    let Some(description) = body.description else {
        // No fields provided — return the current state without writing.
        return match get_key_info(&public_id, &state.pool).await {
            Ok(Some(key)) => (StatusCode::OK, Json(key)).into_response(),
            Ok(None) => error_response(StatusCode::NOT_FOUND, "api key not found"),
            Err(e) => auth_error_response(e),
        };
    };
    match update_key_description(&public_id, description.as_deref(), &state.pool).await {
        Ok(key) => (StatusCode::OK, Json(key)).into_response(),
        Err(TensorZeroAuthError::Sqlx(e)) if matches!(*e, sqlx::Error::RowNotFound) => {
            error_response(StatusCode::NOT_FOUND, "api key not found")
        }
        Err(e) => auth_error_response(e),
    }
}

pub(crate) async fn disable_api_key(
    State(state): State<Arc<AdminState>>,
    Path(public_id): Path<String>,
) -> Response {
    // `disable_key` issues an UPDATE that returns Ok(timestamp) regardless of
    // whether any row matched, so we have to look the key up first to give
    // the client a 404 instead of a misleading 200. The same lookup also lets
    // us short-circuit when the key is already disabled — re-running the
    // UPDATE would clobber the original `disabled_at` with a fresher one.
    match get_key_info(&public_id, &state.pool).await {
        Ok(Some(key)) => {
            if let Some(disabled_at) = key.disabled_at {
                return (StatusCode::OK, Json(json!({"disabled_at": disabled_at}))).into_response();
            }
        }
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "api key not found"),
        Err(e) => return auth_error_response(e),
    }
    match disable_key(&public_id, &state.pool).await {
        Ok(disabled_at) => {
            (StatusCode::OK, Json(json!({"disabled_at": disabled_at}))).into_response()
        }
        Err(e) => auth_error_response(e),
    }
}

fn error_response(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}

fn auth_error_response(err: TensorZeroAuthError) -> Response {
    let message = err.to_string();
    tracing::error!("admin endpoint failed: {message}");
    error_response(StatusCode::INTERNAL_SERVER_ERROR, &message)
}
