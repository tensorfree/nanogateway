use serde::{Deserialize, Serialize};

// The default timeout is 30 minutes
pub const DEFAULT_GLOBAL_OUTBOUND_HTTP_TIMEOUT_MS: u64 = 30 * 60 * 1000;

/// TOML shape for the `[gateway]` section. All fields are optional; absence
/// of the section keeps the built-in defaults.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayConfig {
    /// Total deadline for an outbound HTTP request to a provider.
    #[serde(default)]
    pub global_outbound_http_timeout_ms: Option<u64>,

    /// Per-read timeout applied to each read of the response body, reset on
    /// every successful read. Bounds how long we wait for the *next* byte
    /// rather than the entire response. `None` (the default) disables it,
    /// preserving prior behavior where mid-stream stalls only fail when
    /// `global_outbound_http_timeout_ms` fires. Matches `reqwest`'s
    /// `ClientBuilder::read_timeout` semantics.
    #[serde(default)]
    pub global_outbound_http_read_timeout_ms: Option<u64>,
}

impl GatewayConfig {
    /// Resolved total-deadline timeout in milliseconds, falling back to
    /// [`DEFAULT_GLOBAL_OUTBOUND_HTTP_TIMEOUT_MS`].
    pub fn resolved_global_outbound_http_timeout_ms(&self) -> u64 {
        self.global_outbound_http_timeout_ms
            .unwrap_or(DEFAULT_GLOBAL_OUTBOUND_HTTP_TIMEOUT_MS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults() {
        let config: GatewayConfig = toml::from_str("").expect("empty parses");
        assert!(config.global_outbound_http_timeout_ms.is_none());
        assert!(config.global_outbound_http_read_timeout_ms.is_none());
        assert_eq!(
            config.resolved_global_outbound_http_timeout_ms(),
            DEFAULT_GLOBAL_OUTBOUND_HTTP_TIMEOUT_MS,
        );
    }

    #[test]
    fn full_override() {
        let config: GatewayConfig = toml::from_str(
            r#"
            global_outbound_http_timeout_ms = 60000
            global_outbound_http_read_timeout_ms = 5000
            "#,
        )
        .expect("parse");
        assert_eq!(config.global_outbound_http_timeout_ms, Some(60_000));
        assert_eq!(config.global_outbound_http_read_timeout_ms, Some(5_000));
        assert_eq!(config.resolved_global_outbound_http_timeout_ms(), 60_000);
    }

    #[test]
    fn rejects_unknown_field() {
        let err = toml::from_str::<GatewayConfig>("not_a_real_field = 1").unwrap_err();
        assert!(err.to_string().contains("not_a_real_field"));
    }
}
