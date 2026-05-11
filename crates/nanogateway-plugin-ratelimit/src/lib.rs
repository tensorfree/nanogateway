//! Rate limiting plugin: declarative rules driven by CEL, atomic counters
//! backed by [`nanogateway_plugin::StateBackend`].
//!
//! See `RateLimitPlugin` for the implementation and `RateLimitConfig` for
//! the configuration shape exposed under `[plugins.ratelimit_standard]`.

mod config;
mod factory;
mod plugin;
mod rule;

pub use config::{ExceededAction, FailMode, RateLimitConfig, RuleConfig};
pub use factory::{RATELIMIT_STANDARD_ID, RateLimitFactory};
pub use plugin::{RateLimitPlugin, RateLimitPluginError};
pub use rule::CompiledRule;
