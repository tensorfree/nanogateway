//! Auth runtime: Postgres pool, key cache, and admin-key plumbing.
//!
//! [`init`] reads `[auth]` config + the auth-related env vars
//! (`NANOGATEWAY_POSTGRES_URL`, `NANOGATEWAY_POSTGRES_CONNECTION_POOL_SIZE`,
//! `NANOGATEWAY_ADMIN_API_KEY`), opens a Postgres connection pool, runs the
//! `tensorzero-auth` migrations, and constructs the moka cache that the
//! middleware will use.
//!
//! `NANOGATEWAY_ADMIN_API_KEY` is optional: when it is unset the admin
//! REST API is disabled and the caller skips binding the admin listener,
//! but the proxy-side authentication path still runs against Postgres.
//!
//! When `[auth] enabled = false` (the default) [`init`] returns
//! `Ok(None)` without touching Postgres or the env vars — this commit
//! keeps the gateway's runtime behavior unchanged for the off path.

use std::time::Duration;

use moka::sync::Cache;
use nanogateway_config::AuthConfig;
use secrecy::SecretString;
use sqlx::postgres::PgPoolOptions;
use tensorzero_auth::postgres::AuthResult;
use thiserror::Error;

const ENV_POSTGRES_URL: &str = "NANOGATEWAY_POSTGRES_URL";
const ENV_POSTGRES_MIGRATIONS_URL: &str = "NANOGATEWAY_POSTGRES_MIGRATIONS_URL";
const ENV_POOL_SIZE: &str = "NANOGATEWAY_POSTGRES_CONNECTION_POOL_SIZE";
const ENV_ADMIN_API_KEY: &str = "NANOGATEWAY_ADMIN_API_KEY";
const DEFAULT_POOL_SIZE: u32 = 10;

/// Live auth state held by the gateway after a successful [`init`].
///
/// The `pool` is shared with the auth middleware and the admin router
/// (cloned into each), the `cache` is moved into the auth middleware's
/// state, and the `admin_api_key` is moved into the admin router's state.
/// `admin_api_key` is `None` when `NANOGATEWAY_ADMIN_API_KEY` is unset —
/// callers skip building the admin router and binding its listener in
/// that case.
pub struct AuthRuntime {
    pub pool: sqlx::PgPool,
    pub cache: Option<Cache<String, AuthResult>>,
    pub admin_api_key: Option<SecretString>,
}

#[derive(Debug, Error)]
pub enum AuthInitError {
    #[error("`[auth] enabled = true` but environment variable `{0}` is not set")]
    MissingEnvVar(&'static str),
    #[error("invalid `NANOGATEWAY_POSTGRES_CONNECTION_POOL_SIZE` value: {0}")]
    InvalidPoolSize(#[source] std::num::ParseIntError),
    #[error("failed to connect to Postgres: {0}")]
    Connect(#[source] sqlx::Error),
    #[error("failed to run tensorzero-auth migrations: {0}")]
    Migrate(#[source] sqlx::migrate::MigrateError),
}

/// Open the Postgres pool, run migrations, and build the cache. Returns
/// `Ok(None)` when auth is disabled — callers should branch on that to skip
/// the middleware mount and the admin listener entirely.
pub async fn init(config: &AuthConfig) -> Result<Option<AuthRuntime>, AuthInitError> {
    if !config.enabled {
        return Ok(None);
    }
    let postgres_url = read_required_env(ENV_POSTGRES_URL)?;
    let postgres_migrations_url = match std::env::var(ENV_POSTGRES_MIGRATIONS_URL) {
        Ok(s) if !s.is_empty() => s,
        _ => postgres_url.clone(),
    };
    let admin_api_key = match std::env::var(ENV_ADMIN_API_KEY) {
        Ok(s) if !s.is_empty() => Some(SecretString::from(s)),
        _ => None,
    };
    let pool_size = match std::env::var(ENV_POOL_SIZE) {
        Ok(s) if !s.is_empty() => s.parse().map_err(AuthInitError::InvalidPoolSize)?,
        _ => DEFAULT_POOL_SIZE,
    };
    let migration_pool = PgPoolOptions::new()
        .max_connections(pool_size)
        .connect(&postgres_migrations_url)
        .await
        .map_err(AuthInitError::Connect)?;
    tensorzero_auth::postgres::make_migrator()
        .run(&migration_pool)
        .await
        .map_err(AuthInitError::Migrate)?;
    drop(migration_pool);
    let pool = PgPoolOptions::new()
        .max_connections(pool_size)
        .connect(&postgres_url)
        .await
        .map_err(AuthInitError::Connect)?;
    let cache = if config.cache.enabled {
        Some(
            Cache::builder()
                .max_capacity(config.cache.max_entries)
                .time_to_live(Duration::from_millis(config.cache.ttl_ms))
                .build(),
        )
    } else {
        None
    };
    Ok(Some(AuthRuntime {
        pool,
        cache,
        admin_api_key,
    }))
}

fn read_required_env(name: &'static str) -> Result<String, AuthInitError> {
    match std::env::var(name) {
        Ok(s) if !s.is_empty() => Ok(s),
        _ => Err(AuthInitError::MissingEnvVar(name)),
    }
}
