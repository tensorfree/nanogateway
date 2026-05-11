//! TOML/YAML schema for the rate-limit plugin. The shape mirrors the
//! design doc one-to-one — every rule is a (key, scope, limit, action)
//! tuple expressed as CEL.

use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize};

/// Top-level config under `[plugins.ratelimit_standard]`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RateLimitConfig {
    /// What to do when the [`crate::CompiledRule::backend`] is
    /// unavailable. Defaults to [`FailMode::FailOpen`] — better to let a
    /// request through than to take the gateway offline when Redis hiccups.
    #[serde(default)]
    pub fail_mode: FailMode,

    /// Ordered list of rules. Each request runs every rule that
    /// `applies_when` selects; rejection by any one short-circuits the
    /// chain.
    pub rules: Vec<RuleConfig>,
}

/// A single rate-limit rule.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuleConfig {
    /// Human-readable name (also used as the storage-key prefix and as a
    /// telemetry label).
    pub name: String,

    /// CEL expression producing the counter key. Examples:
    /// `"identity.user_id"`, `'"feature:" + tags.feature'`.
    pub scope_key: String,

    /// Optional CEL boolean expression — when present, the rule only
    /// applies to requests where it evaluates to `true`. Skipping the
    /// rule is silent (no telemetry, no allow/deny effect).
    #[serde(default)]
    pub applies_when: Option<String>,

    /// Time window for the counter, parsed via the parser below.
    /// Accepted forms: `"5s"`, `"1m"`, `"30m"`, `"1h"`, `"24h"`.
    #[serde(deserialize_with = "deserialize_duration")]
    pub window: Duration,

    /// CEL expression producing the integer limit. Allowed to depend on
    /// `identity.tier`, `tags.*`, etc., so tier-aware limits are a single
    /// rule, not N.
    pub limit: String,

    /// Optional CEL expression producing the per-request cost. Defaults
    /// to `1`. Use to charge a token-based limit (`request.body.max_tokens`,
    /// once body parsing lands).
    #[serde(default)]
    pub cost_function: Option<String>,

    /// What to do when `count > limit`. Today: block (HTTP 429) or log
    /// (allow but record).
    #[serde(default)]
    pub on_exceeded: ExceededAction,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FailMode {
    /// Backend unavailable → allow the request through, emit a warning
    /// log and a metric. Default; matches what almost every production
    /// rate-limit deployment wants.
    #[default]
    FailOpen,
    /// Backend unavailable → reject the request with HTTP 503. Use for
    /// hard quotas where overshoot is worse than downtime.
    FailClosed,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ExceededAction {
    /// Reject with HTTP 429 and `Retry-After`. Default.
    #[default]
    Block,
    /// Allow the request, but log + metric the overshoot. Useful for
    /// soft thresholds (alert at 80%, block at 100%).
    Log,
}

/// Parse `"5s" | "10m" | "2h"` into a `Duration`. Unit-only suffixes;
/// fractional values are deliberately not supported (rate-limit windows
/// are integer-second precision in practice).
pub fn parse_window(value: &str) -> Result<Duration, String> {
    let s = value.trim();
    if s.is_empty() {
        return Err("window must not be empty".to_owned());
    }
    let last = match s.chars().last() {
        Some(c) => c,
        None => return Err("window must not be empty".to_owned()),
    };
    let (multiplier, n_str) = match last {
        's' => (1u64, &s[..s.len() - 1]),
        'm' => (60, &s[..s.len() - 1]),
        'h' => (60 * 60, &s[..s.len() - 1]),
        'd' => (60 * 60 * 24, &s[..s.len() - 1]),
        c if c.is_ascii_digit() => {
            return Err(format!(
                "window `{value}` missing unit suffix (expected s/m/h/d)"
            ));
        }
        c => return Err(format!("window `{value}` has unknown unit `{c}`")),
    };
    let n: u64 = n_str
        .parse()
        .map_err(|e| format!("window `{value}` has invalid number: {e}"))?;
    if n == 0 {
        return Err(format!("window `{value}` must be non-zero"));
    }
    Ok(Duration::from_secs(n * multiplier))
}

fn deserialize_duration<'de, D>(d: D) -> Result<Duration, D::Error>
where
    D: Deserializer<'de>,
{
    let s = String::deserialize(d)?;
    parse_window(&s).map_err(serde::de::Error::custom)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_window_basic() {
        assert_eq!(parse_window("30s").unwrap(), Duration::from_secs(30));
        assert_eq!(parse_window("1m").unwrap(), Duration::from_secs(60));
        assert_eq!(parse_window("2h").unwrap(), Duration::from_secs(7200));
        assert_eq!(parse_window("1d").unwrap(), Duration::from_secs(86400));
    }

    #[test]
    fn parse_window_rejects_bad() {
        assert!(parse_window("").is_err());
        assert!(parse_window("0s").is_err());
        assert!(parse_window("5").is_err());
        assert!(parse_window("5x").is_err());
        assert!(parse_window("abc").is_err());
    }

    #[test]
    fn rule_config_round_trip_toml() {
        let toml_src = r#"
            name = "per_user_requests"
            scope_key = "identity.user_id"
            applies_when = 'request.path == "/v1/messages"'
            window = "1m"
            limit = "10"
            on_exceeded = "block"
        "#;
        let rule: RuleConfig = toml::from_str(toml_src).unwrap();
        assert_eq!(rule.name, "per_user_requests");
        assert_eq!(rule.window, Duration::from_secs(60));
        assert_eq!(rule.on_exceeded, ExceededAction::Block);
        assert!(rule.cost_function.is_none());
    }
}
