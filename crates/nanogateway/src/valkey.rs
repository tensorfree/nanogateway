//! Shared Valkey bootstrap: opens one [`redis::aio::MultiplexedConnection`]
//! at startup and hands clones to every subsystem that needs Valkey
//! (rate-limiting and the inference cache, today). The multiplexed
//! connection pipelines through a single socket so cloning it is cheap and
//! all callers benefit from request batching on the same TCP stream.
//!
//! Returns `Ok(None)` when neither `[rate_limiting] enabled` nor
//! `[cache] enabled` is set — in that case nothing connects, no env vars
//! are required, and the gateway hot path skips Valkey entirely.
//!
//! When at least one subsystem is enabled, `NANOGATEWAY_VALKEY_URL` MUST be
//! set or startup fails. Initial connect failure is also fatal: same
//! posture as the rate-limiter's pre-refactor `init` and the auth
//! Postgres pool.

use nanogateway_config::env::valkey::{COMMAND_TIMEOUT_MS, POOL_SIZE, URL};
use nanogateway_config::{CacheConfig, EnvKey, EnvSource, RateLimitingConfig};
use redis::aio::MultiplexedConnection;
use thiserror::Error;

const DEFAULT_POOL_SIZE: u32 = 10;
const DEFAULT_COMMAND_TIMEOUT_MS: u64 = 250;

/// Live shared Valkey state. The connection is `Clone` and routes through
/// a single underlying socket; subsystems clone it freely.
#[derive(Clone)]
pub struct SharedValkey {
    pub conn: MultiplexedConnection,
    pub command_timeout_ms: u64,
}

#[derive(Debug, Error)]
pub enum SharedValkeyInitError {
    #[error(
        "`[rate_limiting] enabled = true` or `[cache] enabled = true` but environment variable `{0}` is not set"
    )]
    MissingEnvVar(EnvKey),
    #[error("invalid `{name}` value: {source}")]
    InvalidEnvVar {
        name: EnvKey,
        #[source]
        source: std::num::ParseIntError,
    },
    #[error("valkey connection failed: {0}")]
    Connect(String),
}

/// Bootstrap the shared Valkey connection if any subsystem needs it.
///
/// Returns `Ok(None)` when both rate-limiting and caching are disabled.
/// Otherwise reads `NANOGATEWAY_VALKEY_URL` (required),
/// `NANOGATEWAY_VALKEY_CONNECTION_POOL_SIZE` (optional; reserved — the
/// multiplexed connection pipelines through one socket today), and
/// `NANOGATEWAY_VALKEY_COMMAND_TIMEOUT_MS` (optional, default 250ms), then
/// opens the multiplexed connection.
pub async fn connect_shared(
    rate_limiting: &RateLimitingConfig,
    cache: &CacheConfig,
    env: &impl EnvSource,
) -> Result<Option<SharedValkey>, SharedValkeyInitError> {
    if !rate_limiting.enabled && !cache.enabled {
        return Ok(None);
    }
    let url = env
        .get(URL)
        .ok_or(SharedValkeyInitError::MissingEnvVar(URL))?;
    // POOL_SIZE is currently unused (MultiplexedConnection pipelines a single
    // socket) but parsing it here pins forward compatibility with a future
    // pooled-connection backend and lets operators set the env var without
    // surprises.
    let _pool_size = match env.get(POOL_SIZE) {
        Some(s) if !s.is_empty() => {
            s.parse::<u32>()
                .map_err(|source| SharedValkeyInitError::InvalidEnvVar {
                    name: POOL_SIZE,
                    source,
                })?
        }
        _ => DEFAULT_POOL_SIZE,
    };
    let command_timeout_ms = match env.get(COMMAND_TIMEOUT_MS) {
        Some(s) if !s.is_empty() => {
            s.parse::<u64>()
                .map_err(|source| SharedValkeyInitError::InvalidEnvVar {
                    name: COMMAND_TIMEOUT_MS,
                    source,
                })?
        }
        _ => DEFAULT_COMMAND_TIMEOUT_MS,
    };
    let client = redis::Client::open(url.as_str())
        .map_err(|e| SharedValkeyInitError::Connect(format!("invalid valkey url: {e}")))?;
    let conn = client
        .get_multiplexed_async_connection()
        .await
        .map_err(|e| SharedValkeyInitError::Connect(format!("connect failed: {e}")))?;
    Ok(Some(SharedValkey {
        conn,
        command_timeout_ms,
    }))
}
