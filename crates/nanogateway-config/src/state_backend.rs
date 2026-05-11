//! `[state_backend]` configuration: chooses between in-memory and Redis
//! for the shared `StateBackend` capability handed to every plugin.
//!
//! In-memory is the default; Redis is the multi-pod / restart-durable
//! option. The binary materializes the choice at startup; plugins are
//! oblivious to which one is selected.

use serde::{Deserialize, Serialize};

/// Tagged enum mirroring `[state_backend]` in TOML.
///
/// ```toml
/// # default
/// [state_backend]
/// type = "in_memory"
///
/// # opt into Redis
/// [state_backend]
/// type = "redis"
/// url = "env::NANOGATEWAY_REDIS_URL"
/// ```
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum StateBackendConfig {
    /// Single-process [`dashmap::DashMap`]-backed store. Cheap; resets on
    /// restart; safe only for `replicas == 1`.
    #[default]
    InMemory,
    /// Shared Redis. URL accepts either a literal `redis://...` or the
    /// `env::VAR` source-string convention used elsewhere in the config.
    Redis { url: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_in_memory() {
        let cfg: StateBackendConfig = toml::from_str(r#"type = "in_memory""#).unwrap();
        assert_eq!(cfg, StateBackendConfig::InMemory);
    }

    #[test]
    fn parses_redis_with_url() {
        let cfg: StateBackendConfig = toml::from_str(
            r#"
            type = "redis"
            url = "redis://localhost:6379"
            "#,
        )
        .unwrap();
        assert_eq!(
            cfg,
            StateBackendConfig::Redis {
                url: "redis://localhost:6379".to_owned(),
            }
        );
    }

    #[test]
    fn rejects_unknown_field() {
        let err = toml::from_str::<StateBackendConfig>(
            r#"
            type = "redis"
            url = "redis://x"
            mystery = "no"
            "#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("mystery"));
    }
}
