//! `[auth]` configuration for API-key authentication.
//!
//! Layout:
//!
//! ```text
//! [auth]            # auth top-level (just `required` for now)
//! [auth.cache]      # in-process cache for key lookups
//! ```
//!
//! `auth.required` controls whether the **proxy listener** rejects requests
//! without a valid API key. It is independent of the admin REST API: the
//! admin `/v1/api_keys` endpoints mount on the admin listener whenever both
//! `NANOGATEWAY_POSTGRES_URL` and `NANOGATEWAY_ADMIN_API_KEY` are set,
//! regardless of `auth.required`. The admin listener always binds and
//! always serves `/metrics` unauthenticated.

use serde::{Deserialize, Serialize};

const DEFAULT_CACHE_ENABLED: bool = true;
const DEFAULT_CACHE_TTL_MS: u64 = 1000;
const DEFAULT_CACHE_MAX_ENTRIES: u64 = 10_000;

/// TOML shape for the `[auth]` section. All fields are optional; absence of the
/// section is equivalent to `required = false`.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AuthConfig {
    /// When `true`, the proxy listener enforces a valid API key on every
    /// request and the gateway fails to start without
    /// `NANOGATEWAY_POSTGRES_URL`. When `false` (the default), the proxy
    /// is open. Independent of the admin REST API, which mounts on the
    /// admin listener whenever both `NANOGATEWAY_POSTGRES_URL` and
    /// `NANOGATEWAY_ADMIN_API_KEY` are set.
    #[serde(default)]
    pub required: bool,

    /// `[auth.cache]` — in-process moka cache for resolved API keys.
    #[serde(default)]
    pub cache: AuthCacheConfig,
}

/// TOML shape for the `[auth.cache]` section.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AuthCacheConfig {
    /// Whether to cache successful and unsuccessful key lookups in process.
    /// On by default — a TTL of 1 s gives roughly free auth on hot paths
    /// while still picking up `disable_key` within a second.
    #[serde(default = "default_cache_enabled")]
    pub enabled: bool,

    /// How long a cached entry lives before it must be re-validated against
    /// Postgres.
    #[serde(default = "default_cache_ttl_ms")]
    pub ttl_ms: u64,

    /// Maximum number of cached entries. moka requires a hard cap; once the
    /// cache fills, least-recently-used entries are evicted.
    #[serde(default = "default_cache_max_entries")]
    pub max_entries: u64,
}

impl Default for AuthCacheConfig {
    fn default() -> Self {
        Self {
            enabled: DEFAULT_CACHE_ENABLED,
            ttl_ms: DEFAULT_CACHE_TTL_MS,
            max_entries: DEFAULT_CACHE_MAX_ENTRIES,
        }
    }
}

fn default_cache_enabled() -> bool {
    DEFAULT_CACHE_ENABLED
}

fn default_cache_ttl_ms() -> u64 {
    DEFAULT_CACHE_TTL_MS
}

fn default_cache_max_entries() -> u64 {
    DEFAULT_CACHE_MAX_ENTRIES
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults() {
        let config: AuthConfig = toml::from_str("").expect("empty parses");
        assert!(!config.required);
        assert!(config.cache.enabled);
        assert_eq!(config.cache.ttl_ms, 1000);
        assert_eq!(config.cache.max_entries, 10_000);
    }

    #[test]
    fn full_override() {
        let config: AuthConfig = toml::from_str(
            r#"
            required = true
            [cache]
            enabled = false
            ttl_ms = 5000
            max_entries = 50
            "#,
        )
        .expect("parse");
        assert!(config.required);
        assert!(!config.cache.enabled);
        assert_eq!(config.cache.ttl_ms, 5000);
        assert_eq!(config.cache.max_entries, 50);
    }

    #[test]
    fn partial_cache_override_keeps_other_defaults() {
        let config: AuthConfig = toml::from_str(
            r#"
            [cache]
            ttl_ms = 250
            "#,
        )
        .expect("parse");
        assert!(!config.required);
        assert!(config.cache.enabled);
        assert_eq!(config.cache.ttl_ms, 250);
        assert_eq!(config.cache.max_entries, 10_000);
    }

    #[test]
    fn rejects_unknown_field_at_top_level() {
        let err = toml::from_str::<AuthConfig>("not_a_real_field = true").unwrap_err();
        assert!(err.to_string().contains("not_a_real_field"));
    }

    #[test]
    fn rejects_unknown_field_in_cache() {
        let err = toml::from_str::<AuthConfig>(
            r#"
            [cache]
            mystery = 1
            "#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("mystery"));
    }
}
