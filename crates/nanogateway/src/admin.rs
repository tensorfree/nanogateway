//! Admin REST API state and route handlers.
//!
//! Authentication is **not** wired here — it lives in the
//! `nanogateway-plugin-auth-admin-key` plugin which the binary mounts as
//! a `PluginChain` on the admin port (see `crate::router::admin_router`).
//! This file only owns the handlers and the per-route state.
//!
//! Each handler returns JSON; errors come back as `{"error": "..."}`
//! with an appropriate HTTP status. Routes that require Postgres
//! (`/v1/api_keys/...`) return **503** when no pool is configured —
//! letting the admin port itself spin up (for cassette delete, future
//! routes) without dragging in the auth DB.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use secrecy::ExposeSecret;
use serde::{Deserialize, Deserializer};
use serde_json::json;
use std::sync::Arc;
use tensorzero_auth::constants::{DEFAULT_ORGANIZATION, DEFAULT_WORKSPACE};
use tensorzero_auth::key::TensorZeroAuthError;
use tensorzero_auth::postgres::{
    create_key, disable_key, get_key_info, list_key_info, update_key_description,
};

/// State for the admin router. Built in `main.rs`; the pool is optional
/// so the admin port can serve VCR cassette delete (no DB needed) even
/// when the auth-DB isn't configured.
pub struct AdminState {
    pub pool: Option<sqlx::PgPool>,
    /// VCR cassette store — present when the gateway has a VCR plugin
    /// configured. Drives the `DELETE /v1/cassettes/...` endpoint.
    pub vcr_store: Option<Arc<dyn nanogateway_plugin::BlobStore>>,
    /// Path the gateway was started with — `--config <path>`. Used by
    /// the hot-reload endpoint to re-read the same file. `None` when
    /// the gateway booted from built-in defaults; reload then errors.
    pub config_path: Option<std::path::PathBuf>,
    /// The live plugin chain handle, exposed here so the reload
    /// endpoint can publish a fresh chain via `chain_state.replace(...)`.
    pub chain_state: Option<nanogateway_plugin::PluginChainState>,
}

impl AdminState {
    pub fn new() -> Self {
        Self {
            pool: None,
            vcr_store: None,
            config_path: None,
            chain_state: None,
        }
    }

    pub fn with_pool(mut self, pool: sqlx::PgPool) -> Self {
        self.pool = Some(pool);
        self
    }

    pub fn with_vcr_store(mut self, store: Arc<dyn nanogateway_plugin::BlobStore>) -> Self {
        self.vcr_store = Some(store);
        self
    }

    pub fn with_config_path(mut self, path: std::path::PathBuf) -> Self {
        self.config_path = Some(path);
        self
    }

    pub fn with_chain_state(mut self, chain_state: nanogateway_plugin::PluginChainState) -> Self {
        self.chain_state = Some(chain_state);
        self
    }
}

impl Default for AdminState {
    fn default() -> Self {
        Self::new()
    }
}

/// Inputs the binary already has on hand by the time it builds the admin
/// app. Bundled into one struct so `build_admin_app` doesn't grow a long
/// positional argument list as new optional dependencies (e.g. future
/// admin-only plugins) land.
pub struct AdminAppDeps {
    pub auth_pool: Option<sqlx::PgPool>,
    pub vcr_store: Option<Arc<dyn nanogateway_plugin::BlobStore>>,
    pub chain_state: Option<nanogateway_plugin::PluginChainState>,
    pub config_path: Option<std::path::PathBuf>,
    pub trace_state: nanogateway_otel::HttpTraceState,
}

#[derive(Debug, thiserror::Error)]
pub enum AdminBuildError {
    #[error("failed to build admin-key auth plugin: {0}")]
    AuthPlugin(String),
}

/// Build the admin-port `Router` from `NANOGATEWAY_ADMIN_API_KEY` plus the
/// state pieces the binary has on hand.
///
/// Returns `Ok(None)` when the env var is absent or empty — the binary
/// skips binding the admin listener in that case. Errors only on plugin
/// construction failure (malformed key, hashing setup); the admin port
/// then refuses to come up at all rather than booting half-configured.
///
/// The returned router has the trace + request-decompression layers
/// applied; the binary just needs to bind a listener and `axum::serve` it.
pub fn build_admin_app(deps: AdminAppDeps) -> Result<Option<axum::Router>, AdminBuildError> {
    let Some(key_str) = std::env::var("NANOGATEWAY_ADMIN_API_KEY")
        .ok()
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };

    let key = secrecy::SecretString::from(key_str);
    let auth_plugin =
        nanogateway_plugin_auth_admin_key::AdminKeyAuthPlugin::new("auth.admin_key", &key)
            .map_err(|e| AdminBuildError::AuthPlugin(e.to_string()))?;

    // One-plugin chain for the admin port. The CEL + state-backend
    // dependencies are unused by admin-key auth but the PluginChain shape
    // requires them, so we hand it fresh in-memory instances. Cheap.
    let mut admin_chain = nanogateway_plugin::PluginChain::new(
        Arc::new(nanogateway_plugin::InMemoryStateBackend::new()),
        Arc::new(nanogateway_plugin::CelEvaluator::new()),
    );
    admin_chain.push(Arc::new(auth_plugin));
    let admin_chain_state = nanogateway_plugin::PluginChainState::new(Arc::new(admin_chain));

    let mut admin_state = AdminState::new();
    if let Some(pool) = deps.auth_pool {
        admin_state = admin_state.with_pool(pool);
    }
    if let Some(store) = deps.vcr_store {
        admin_state = admin_state.with_vcr_store(store);
    }
    if let Some(chain) = deps.chain_state {
        admin_state = admin_state.with_chain_state(chain);
    }
    if let Some(path) = deps.config_path {
        admin_state = admin_state.with_config_path(path);
    }

    let router = crate::router::admin_router(Arc::new(admin_state), admin_chain_state)
        .layer(tower_http::decompression::RequestDecompressionLayer::new())
        .layer(axum::middleware::from_fn_with_state(
            deps.trace_state,
            nanogateway_otel::http_trace_middleware,
        ));
    Ok(Some(router))
}

pub(crate) async fn admin_not_found() -> Response {
    (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))).into_response()
}

/// 503 response for handlers that need Postgres when the gateway is
/// running without an auth-DB configured. Surfaces a clear hint at the
/// missing env var so operators don't have to dig.
fn pool_required() -> Response {
    error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        "API key management requires Postgres; set NANOGATEWAY_POSTGRES_URL \
         and `[auth] enabled = true` to enable.",
    )
}

// ---- /v1/api_keys handlers ------------------------------------------------

#[derive(Deserialize)]
pub(crate) struct CreateBody {
    workspace: Option<String>,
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
    let Some(pool) = state.pool.as_ref() else {
        return pool_required();
    };
    let key = match create_key(
        DEFAULT_ORGANIZATION,
        workspace,
        body.description.as_deref(),
        body.expires_at,
        pool,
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
    let Some(pool) = state.pool.as_ref() else {
        return pool_required();
    };
    let keys = match list_key_info(
        Some(DEFAULT_ORGANIZATION.to_string()),
        query.workspace,
        query.limit,
        query.offset,
        pool,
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
    let Some(pool) = state.pool.as_ref() else {
        return pool_required();
    };
    match get_key_info(&public_id, pool).await {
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
    let Some(pool) = state.pool.as_ref() else {
        return pool_required();
    };
    let Some(description) = body.description else {
        // No fields provided — return the current state without writing.
        return match get_key_info(&public_id, pool).await {
            Ok(Some(key)) => (StatusCode::OK, Json(key)).into_response(),
            Ok(None) => error_response(StatusCode::NOT_FOUND, "api key not found"),
            Err(e) => auth_error_response(e),
        };
    };
    match update_key_description(&public_id, description.as_deref(), pool).await {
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
    let Some(pool) = state.pool.as_ref() else {
        return pool_required();
    };
    // `disable_key` issues an UPDATE that returns Ok(timestamp) regardless of
    // whether any row matched, so we have to look the key up first to give
    // the client a 404 instead of a misleading 200.
    match get_key_info(&public_id, pool).await {
        Ok(Some(_)) => {}
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "api key not found"),
        Err(e) => return auth_error_response(e),
    }
    match disable_key(&public_id, pool).await {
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

// ---- /v1/reload handler --------------------------------------------------

/// `POST /v1/reload` — re-read the gateway's config file, rebuild the
/// plugin chain, atomically swap it in. Admin-auth required. Returns
/// 200 with the new chain length on success; 503 when the gateway has
/// no `--config` path (e.g., built-in defaults boot); 400 with the
/// underlying error when the rebuild fails (the existing chain is
/// untouched — this endpoint can't take the gateway down).
pub(crate) async fn reload_config(State(state): State<Arc<AdminState>>) -> Response {
    let Some(path) = state.config_path.as_ref() else {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "no config path is configured for this gateway; reload requires `--config <path>`",
        );
    };
    let Some(chain_state) = state.chain_state.as_ref() else {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "no plugin chain is configured; nothing to reload",
        );
    };
    match crate::plugins::reload_chain(path, chain_state).await {
        Ok(plugin_count) => (
            StatusCode::OK,
            Json(json!({
                "reloaded": true,
                "plugins": plugin_count,
                "config_path": path.display().to_string(),
            })),
        )
            .into_response(),
        Err(err) => {
            tracing::error!(error = ?err, "config reload failed; previous chain remains active");
            error_response(StatusCode::BAD_REQUEST, &err.to_string())
        }
    }
}

// ---- /v1/cassettes handlers ----------------------------------------------

/// `DELETE /v1/cassettes/{run_id}/{label}` — remove a single cassette
/// from the VCR `BlobStore`. Authenticated by the admin API key. Returns
/// 204 on success (even when the cassette didn't exist; idempotent) and
/// 503 when VCR isn't configured.
pub(crate) async fn delete_cassette(
    State(state): State<Arc<AdminState>>,
    Path((run_id, label)): Path<(String, String)>,
) -> Response {
    let Some(store) = state.vcr_store.as_ref() else {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "VCR plugin is not configured on this gateway",
        );
    };
    // Admin delete uses the "default" tenant unless a future iteration
    // surfaces team_id via admin auth. The plugin write path uses
    // Identity.team_id from inbound caller identity; admin operations
    // are operator-scope, so default is fine for v2.0.
    let key = format!("default/{run_id}/{label}.json");
    match store.delete(&key).await {
        Ok(()) => (StatusCode::NO_CONTENT, Json(json!({"deleted": key}))).into_response(),
        Err(err) => {
            tracing::error!(error = ?err, key = %key, "cassette delete failed");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string())
        }
    }
}
