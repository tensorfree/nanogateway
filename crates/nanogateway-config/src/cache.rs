//! `[cache]` configuration.
//!
//! The inference cache stores byte-identical upstream responses keyed by a
//! hash of the outbound upstream request, so repeated requests can be served
//! from a fast store without re-billing the upstream provider.
//!
//! Defaults: off. Turning it on requires `NANOGATEWAY_VALKEY_URL` to be set
//! at startup (the cache shares the rate-limiter's Valkey connection for
//! MVP); otherwise the gateway fails to start.
//!
//! Caching can be disabled per-request with the inbound HTTP header
//! `nanogateway-disable-caching: 1`. Clients can opt OUT of caching for a
//! single request but cannot force-enable it.

use crate::SpecialRouteKind;
use serde::Deserialize;

/// Default TTL applied to every cache entry: 24 hours.
const DEFAULT_TTL_S: u64 = 86_400;

fn default_ttl_s() -> u64 {
    DEFAULT_TTL_S
}

/// Rejects `ttl_s = 0` at load time. Valkey's `SET ... EX 0` is invalid and
/// would fail every write at runtime (caching enabled but never populated).
fn deserialize_positive_ttl_s<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = u64::deserialize(deserializer)?;
    if v == 0 {
        Err(serde::de::Error::custom(
            "`cache.ttl_s` must be greater than 0; set `cache.enabled = false` to disable caching",
        ))
    } else {
        Ok(v)
    }
}

/// TOML shape for `[cache]`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheConfig {
    /// Master switch. Off by default. Turning it on requires
    /// `NANOGATEWAY_VALKEY_URL` to be set at startup.
    #[serde(default)]
    pub enabled: bool,

    /// Storage backend. Defaults to `auto`; MVP resolves `auto` to `valkey`.
    /// Future values may include `postgres`, `memory`, etc.
    #[serde(default)]
    pub backend: CacheBackendKind,

    /// Which inference special routes are eligible for caching. `None` means
    /// "every inference `SpecialRouteKind`"; an explicit empty list means
    /// "cache nothing" (useful for a staged rollout where you flip
    /// `enabled = true` but want to add routes one by one).
    ///
    /// Matched by [`SpecialRouteKind`] (the snake_case `type` string in the
    /// provider's `special_routes` array). A provider can have multiple
    /// special_routes of the same kind under different `name`s; all of them
    /// are cacheable when that kind is in this list.
    #[serde(default)]
    pub special_routes: Option<Vec<SpecialRouteKind>>,

    /// TTL applied to every cache entry, in seconds. Default 1 day. Must be
    /// positive — `SET ... EX 0` is rejected by Valkey.
    #[serde(
        default = "default_ttl_s",
        deserialize_with = "deserialize_positive_ttl_s"
    )]
    pub ttl_s: u64,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            backend: CacheBackendKind::default(),
            special_routes: None,
            ttl_s: DEFAULT_TTL_S,
        }
    }
}

/// Storage-backend selector for the cache.
///
/// `Auto` is the default; at startup it resolves to the first backend that's
/// configured and reachable. For MVP, that's always `Valkey` — future
/// additions may include `Postgres` and an in-process `Memory` fallback.
#[derive(Debug, Default, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CacheBackendKind {
    #[default]
    Auto,
    Valkey,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_off() {
        let cfg: CacheConfig = toml::from_str("").expect("empty parses");
        assert!(!cfg.enabled);
        assert_eq!(cfg.backend, CacheBackendKind::Auto);
        assert!(cfg.special_routes.is_none());
        assert_eq!(cfg.ttl_s, DEFAULT_TTL_S);
    }

    #[test]
    fn parses_full_config() {
        let cfg: CacheConfig = toml::from_str(
            r#"
            enabled = true
            backend = "valkey"
            special_routes = ["openai_v1_chat_completions", "openai_v1_responses"]
            ttl_s = 3600
            "#,
        )
        .expect("parse");
        assert!(cfg.enabled);
        assert_eq!(cfg.backend, CacheBackendKind::Valkey);
        assert_eq!(
            cfg.special_routes.as_deref().unwrap(),
            &[
                SpecialRouteKind::OpenaiV1ChatCompletions,
                SpecialRouteKind::OpenaiV1Responses,
            ],
        );
        assert_eq!(cfg.ttl_s, 3600);
    }

    #[test]
    fn rejects_unknown_field() {
        let res: Result<CacheConfig, _> = toml::from_str(r#"frobnicate = 1"#);
        assert!(res.is_err());
    }

    #[test]
    fn rejects_unknown_special_route_kind() {
        let res: Result<CacheConfig, _> = toml::from_str(r#"special_routes = ["not_a_real_kind"]"#);
        assert!(res.is_err());
    }

    #[test]
    fn empty_special_routes_means_no_caching() {
        let cfg: CacheConfig = toml::from_str(
            r#"
            enabled = true
            special_routes = []
            "#,
        )
        .expect("parse");
        assert_eq!(cfg.special_routes.as_deref().unwrap().len(), 0);
    }

    #[test]
    fn rejects_zero_ttl_s() {
        let res: Result<CacheConfig, _> = toml::from_str(r#"ttl_s = 0"#);
        let err = res.expect_err("ttl_s = 0 should be rejected");
        assert!(
            err.to_string().contains("ttl_s"),
            "error should mention ttl_s, got: {err}"
        );
    }

    #[test]
    fn backend_auto_default() {
        let cfg: CacheConfig = toml::from_str(r#"enabled = true"#).expect("parse");
        assert_eq!(cfg.backend, CacheBackendKind::Auto);
    }
}
