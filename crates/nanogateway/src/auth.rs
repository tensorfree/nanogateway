//! Auth runtime: Postgres pool, key cache, and admin-key plumbing.
//!
//! [`init`] reads `[auth]` config + the auth-related env vars
//! (`NANOGATEWAY_POSTGRES_URL`, `NANOGATEWAY_POSTGRES_CONNECTION_POOL_SIZE`,
//! `NANOGATEWAY_ADMIN_API_KEY`), and conditionally opens a Postgres
//! connection pool + runs the `tensorzero-auth` migrations.
//!
//! Postgres is initialized when **either** path needs it:
//! - `auth.required = true` — the proxy enforces API keys, so the
//!   middleware needs the pool + cache.
//! - `NANOGATEWAY_ADMIN_API_KEY` is set — the admin `/v1/api_keys`
//!   endpoints need the pool to read and write keys.
//!
//! When neither holds, [`init`] returns `Ok(None)` without touching
//! Postgres. The admin listener still binds and serves `/metrics`
//! (see `router.rs`), but the `/v1/api_keys` routes are not mounted.
//!
//! The moka cache is built only when `auth.required = true` — it is
//! unused when the proxy doesn't enforce.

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
/// (cloned into each). The `cache` is moved into the auth middleware's
/// state and is `None` when `auth.required = false` (the proxy doesn't
/// enforce, so the cache would be unused). The `admin_api_key` is moved
/// into the admin router's state and is `None` when
/// `NANOGATEWAY_ADMIN_API_KEY` is unset — callers skip mounting the
/// `/v1/api_keys` routes in that case but still serve `/metrics` on the
/// admin listener.
pub struct AuthRuntime {
    pub pool: sqlx::PgPool,
    pub cache: Option<Cache<String, AuthResult>>,
    pub admin_api_key: Option<SecretString>,
}

#[derive(Debug, Error)]
pub enum AuthInitError {
    #[error("`auth.required = true` but environment variable `{0}` is not set")]
    MissingEnvVarForProxyAuth(&'static str),
    #[error(
        "`NANOGATEWAY_ADMIN_API_KEY` is set but `NANOGATEWAY_POSTGRES_URL` is not — \
         the admin `/v1/api_keys` endpoints need a Postgres pool"
    )]
    AdminKeyWithoutPostgres,
    #[error("invalid `NANOGATEWAY_POSTGRES_CONNECTION_POOL_SIZE` value: {0}")]
    InvalidPoolSize(#[source] std::num::ParseIntError),
    #[error("failed to connect to Postgres: {0}")]
    Connect(#[source] sqlx::Error),
    #[error("failed to run tensorzero-auth migrations: {0}")]
    Migrate(#[source] sqlx::migrate::MigrateError),
}

/// Open the Postgres pool, run migrations, and (when the proxy enforces
/// auth) build the cache. Returns `Ok(None)` when neither path needs
/// Postgres — `auth.required = false` AND `NANOGATEWAY_ADMIN_API_KEY` is
/// unset. Callers branch on that to skip mounting both the proxy auth
/// middleware and the admin `/v1/api_keys` routes; the admin listener
/// still binds for `/metrics`.
pub async fn init(config: &AuthConfig) -> Result<Option<AuthRuntime>, AuthInitError> {
    let admin_api_key = match std::env::var(ENV_ADMIN_API_KEY) {
        Ok(s) if !s.is_empty() => Some(SecretString::from(s)),
        _ => None,
    };
    if !config.required && admin_api_key.is_none() {
        return Ok(None);
    }
    let postgres_url = match std::env::var(ENV_POSTGRES_URL) {
        Ok(s) if !s.is_empty() => s,
        _ => {
            return Err(if config.required {
                AuthInitError::MissingEnvVarForProxyAuth(ENV_POSTGRES_URL)
            } else {
                AuthInitError::AdminKeyWithoutPostgres
            });
        }
    };
    let postgres_migrations_url = match std::env::var(ENV_POSTGRES_MIGRATIONS_URL) {
        Ok(s) if !s.is_empty() => s,
        _ => postgres_url.clone(),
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
    // Cache only matters when the proxy enforces auth; when `required =
    // false` no middleware reads it, so skip the allocation.
    let cache = if config.required && config.cache.enabled {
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
