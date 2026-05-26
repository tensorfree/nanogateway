//! `[observability]` configuration for telemetry export.
//!
//! Layout:
//!
//! ```text
//! [observability]                       # exporter-agnostic switches
//! [observability.otlp]                  # OTLP exporter config
//! [observability.otlp.traces]           # trace-specific knobs (enabled, body caps, capture_content)
//! ```
//!
//! ## What lives in TOML vs. env
//!
//! Endpoint, protocol, headers, and `service.name` come from standard
//! OpenTelemetry env vars and are consumed directly by the upstream
//! `tensorzero-otel` crate via the `opentelemetry_otlp` SDK:
//!
//! - `OTEL_EXPORTER_OTLP_ENDPOINT` / `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`
//! - `OTEL_EXPORTER_OTLP_PROTOCOL` / `OTEL_EXPORTER_OTLP_TRACES_PROTOCOL`
//! - `OTEL_EXPORTER_OTLP_HEADERS` / `OTEL_EXPORTER_OTLP_TRACES_HEADERS`
//! - `OTEL_SERVICE_NAME`
//!
//! TOML carries the `enabled` switch (which the binary uses to decide
//! whether to fire the `DelayedOtelEnable` handle), the per-signal body
//! caps, and `capture_content` (also overridable via
//! `OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT`; TOML wins).

use crate::env::{EnvSource, StdEnvSource, otel};
use serde::Deserialize;

// =============================================================================
// Defaults
// =============================================================================

const DEFAULT_CAPTURE_CONTENT: bool = true;
const DEFAULT_REQUEST_BODY_CAP_BYTES: usize = 1_048_576; // 1 MiB
const DEFAULT_RESPONSE_BODY_CAP_BYTES: usize = 4_194_304; // 4 MiB
/// Per-attribute serialized-string cap (4 MiB). Mirrors the response body cap;
/// the wire-encoding overhead between a parsed body and its captured attribute
/// is small, so an attribute that would exceed this is almost certainly a
/// blob payload (base64 image / audio / video bytes) that doesn't belong in
/// the OTel export. Values over the cap collapse to `"<TRUNCATED>"` —
/// see `nanogateway_otel::report::report_fallible`.
///
/// Typed `usize` because the cap is compared against string byte lengths
/// in the consumer (`nanogateway_otel::report::report_fallible`); using
/// the consumer's native unit-of-length removes a per-request `try_from`
/// at every read site. Exposed `pub` so request-handling code can resolve
/// the cap directly from `state.config.observability.otlp.traces`.
pub const DEFAULT_MAX_ATTRIBUTE_BYTES: usize = 4 * 1024 * 1024;

// =============================================================================
// Config (TOML shape)
// =============================================================================

/// TOML shape for the `[observability]` section. All fields are optional;
/// resolution is via [`ObservabilityConfig::resolve`].
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservabilityConfig {
    /// `[observability.otlp]` — OTLP exporter config and its signal subsections.
    #[serde(default)]
    pub otlp: OtlpConfig,
}

/// TOML shape for the `[observability.otlp]` section.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OtlpConfig {
    /// `[observability.otlp.traces]` — OTLP trace-export-specific settings.
    #[serde(default)]
    pub traces: OtlpTracesConfig,
}

/// TOML shape for the `[observability.otlp.traces]` section.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct OtlpTracesConfig {
    /// Whether the OTLP trace exporter is wired up. If unset, defaults to
    /// `true` when `OTEL_EXPORTER_OTLP_ENDPOINT` or
    /// `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` resolves, else `false`. Explicit
    /// `true` with no endpoint set is an error.
    pub enabled: Option<bool>,

    /// Whether to record `gen_ai.{input,output}.messages`,
    /// `gen_ai.system_instructions`, and `gen_ai.tool.definitions`. Falls back
    /// to `OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT`, then `true`.
    pub capture_content: Option<bool>,

    /// Cap on the request body size that the OTel request-parse pass will
    /// touch. Above this, the entire request-side parse is skipped (no
    /// `gen_ai.request.*`, no `gen_ai.input.messages`, etc.) and
    /// `nanogateway.otel.request_body_dropped` is set on the span. The body
    /// is still forwarded to the upstream verbatim — the cap only bounds
    /// telemetry work, not request size (use `DefaultBodyLimit` for that).
    #[serde(default)]
    pub request_body_cap_bytes: Option<usize>,

    /// Cap on the response bytes buffered for OTel parsing. The response
    /// stream is teed to the client unmodified; the capture-buffer side
    /// stops accumulating once this cap is reached, the parse pass is
    /// skipped, and `nanogateway.otel.body_dropped` is set on the span.
    #[serde(default)]
    pub response_body_cap_bytes: Option<usize>,

    /// Cap on the serialized size of any one OTel span attribute, in bytes.
    /// Defaults to 4 MiB. Strings (and JSON-encoded structured values) above
    /// this length are replaced with `"<TRUNCATED>"` at record time by
    /// [`nanogateway_otel::report::report_fallible`]. Non-string primitives
    /// (`i64` / `f64` / `bool`) are never subject to the cap.
    ///
    /// The intent is to keep a single oversized payload (e.g. a base64
    /// image returned by the Responses-API `image_generation` hosted tool,
    /// which is hundreds of KB to several MB per call) from inflating OTel
    /// spans and overwhelming downstream collectors. Operators dealing
    /// with very large captured prompts can raise the cap; setting it to a
    /// small value is a knob for "structural metadata only" deployments.
    ///
    /// Typed `usize` (not `Option<u64>`) so request handlers can read
    /// the resolved value off `AppState.config` without re-applying the
    /// default and without an integer cast at every read site — the
    /// consumer
    /// ([`nanogateway_otel::report::report_fallible`]) compares against
    /// `str::len()`, which is already `usize`. Serde fills in
    /// [`DEFAULT_MAX_ATTRIBUTE_BYTES`] when the TOML field is omitted.
    #[serde(default = "default_max_attribute_bytes")]
    pub max_attribute_bytes: usize,
}

fn default_max_attribute_bytes() -> usize {
    DEFAULT_MAX_ATTRIBUTE_BYTES
}

impl Default for OtlpTracesConfig {
    fn default() -> Self {
        Self {
            enabled: None,
            capture_content: None,
            request_body_cap_bytes: None,
            response_body_cap_bytes: None,
            max_attribute_bytes: DEFAULT_MAX_ATTRIBUTE_BYTES,
        }
    }
}

// =============================================================================
// Resolved config
// =============================================================================

/// GenAI trace-export configuration after env-var resolution + default
/// substitution. Consumed by `nanogateway-otel`'s parsers to decide whether
/// and how much body content to capture; the binary additionally uses
/// `enabled` to decide whether to fire the `DelayedOtelEnable` handle.
#[derive(Debug, Clone)]
pub struct ResolvedOtlpTracesConfig {
    /// `true` iff the OTLP exporter should be wired up. When `false`, the
    /// gateway runs without telemetry. Resolved from the explicit
    /// `[observability.otlp.traces].enabled` TOML field, falling back to
    /// "endpoint is set" when unset.
    pub enabled: bool,
    pub capture_content: bool,
    pub request_body_cap_bytes: usize,
    pub response_body_cap_bytes: usize,

    /// See [`OtlpTracesConfig::max_attribute_bytes`].
    pub max_attribute_bytes: usize,
}

// =============================================================================
// Errors
// =============================================================================

#[derive(Debug, thiserror::Error)]
pub enum ObservabilityError {
    #[error(
        "`[observability.otlp.traces].enabled = true` requires `OTEL_EXPORTER_OTLP_ENDPOINT` or `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` to be set"
    )]
    EnabledWithoutEndpoint,
}

// =============================================================================
// Resolution
// =============================================================================

impl ObservabilityConfig {
    /// Resolve via the process environment.
    pub fn resolve(&self) -> Result<ResolvedOtlpTracesConfig, ObservabilityError> {
        self.resolve_with_env(&StdEnvSource)
    }

    /// Resolve with an injected [`EnvSource`]. Tests use this to avoid mutating
    /// process-global env state.
    pub fn resolve_with_env(
        &self,
        env: &impl EnvSource,
    ) -> Result<ResolvedOtlpTracesConfig, ObservabilityError> {
        let traces = &self.otlp.traces;

        // Either of the two OTLP endpoint env vars (signal-agnostic +
        // traces-specific) counts as "an endpoint is set".
        let endpoint_set = nonempty(env.get(otel::ENDPOINT))
            .or_else(|| nonempty(env.get(otel::TRACES_ENDPOINT)))
            .is_some();

        // enabled: explicit > derived-from-endpoint. Explicit `true` without
        // an endpoint is rejected — the operator asked for exporting and we
        // have nowhere to export to.
        let enabled = match traces.enabled {
            Some(true) => {
                if !endpoint_set {
                    return Err(ObservabilityError::EnabledWithoutEndpoint);
                }
                true
            }
            Some(false) => false,
            None => endpoint_set,
        };

        let capture_content = match traces.capture_content {
            Some(b) => b,
            None => match nonempty(env.get(otel::CAPTURE_CONTENT)) {
                Some(s) => parse_bool(&s).unwrap_or(DEFAULT_CAPTURE_CONTENT),
                None => DEFAULT_CAPTURE_CONTENT,
            },
        };

        let request_body_cap_bytes = traces
            .request_body_cap_bytes
            .unwrap_or(DEFAULT_REQUEST_BODY_CAP_BYTES);
        let response_body_cap_bytes = traces
            .response_body_cap_bytes
            .unwrap_or(DEFAULT_RESPONSE_BODY_CAP_BYTES);
        let max_attribute_bytes = traces.max_attribute_bytes;

        Ok(ResolvedOtlpTracesConfig {
            enabled,
            capture_content,
            request_body_cap_bytes,
            response_body_cap_bytes,
            max_attribute_bytes,
        })
    }
}

// =============================================================================
// Helpers
// =============================================================================

fn nonempty(s: Option<String>) -> Option<String> {
    s.filter(|x| !x.is_empty())
}

fn parse_bool(s: &str) -> Option<bool> {
    match s.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::EnvKey;
    use std::collections::HashMap;

    /// Test [`EnvSource`] backed by a `HashMap`. Avoids mutating
    /// process-global env state, which would race across concurrent tests.
    #[derive(Default)]
    struct FakeEnv(HashMap<String, String>);

    impl FakeEnv {
        fn new() -> Self {
            Self::default()
        }
        fn set(mut self, k: impl AsRef<str>, v: &str) -> Self {
            self.0.insert(k.as_ref().to_owned(), v.to_owned());
            self
        }
    }

    impl EnvSource for FakeEnv {
        fn get(&self, key: EnvKey) -> Option<String> {
            self.get_dynamic(key.as_str())
        }
        fn get_dynamic(&self, var: &str) -> Option<String> {
            self.0.get(var).cloned()
        }
    }

    // --- defaults --------------------------------------------------------

    #[test]
    fn empty_config_with_empty_env_uses_defaults() {
        let cfg = ObservabilityConfig::default();
        let r = cfg.resolve_with_env(&FakeEnv::new()).expect("resolve");
        assert!(!r.enabled);
        assert!(r.capture_content);
        assert_eq!(r.request_body_cap_bytes, 1_048_576);
        assert_eq!(r.response_body_cap_bytes, 4_194_304);
        assert_eq!(r.max_attribute_bytes, 4_194_304);
    }

    // --- enabled ---------------------------------------------------------

    #[test]
    fn enabled_unset_derives_from_endpoint() {
        let cfg = ObservabilityConfig::default();
        let env = FakeEnv::new().set(otel::ENDPOINT, "http://collector:4317");
        let r = cfg.resolve_with_env(&env).expect("resolve");
        assert!(r.enabled);
    }

    #[test]
    fn enabled_unset_derives_from_traces_endpoint() {
        let cfg = ObservabilityConfig::default();
        let env = FakeEnv::new().set(otel::TRACES_ENDPOINT, "http://collector:4318/v1/traces");
        let r = cfg.resolve_with_env(&env).expect("resolve");
        assert!(r.enabled);
    }

    #[test]
    fn enabled_explicit_true_with_endpoint_passes() {
        let cfg = ObservabilityConfig {
            otlp: OtlpConfig {
                traces: OtlpTracesConfig {
                    enabled: Some(true),
                    ..Default::default()
                },
            },
        };
        let env = FakeEnv::new().set(otel::ENDPOINT, "http://collector:4317");
        let r = cfg.resolve_with_env(&env).expect("resolve");
        assert!(r.enabled);
    }

    #[test]
    fn enabled_explicit_true_without_endpoint_errors() {
        let cfg = ObservabilityConfig {
            otlp: OtlpConfig {
                traces: OtlpTracesConfig {
                    enabled: Some(true),
                    ..Default::default()
                },
            },
        };
        let err = cfg.resolve_with_env(&FakeEnv::new()).unwrap_err();
        assert!(matches!(err, ObservabilityError::EnabledWithoutEndpoint));
    }

    #[test]
    fn enabled_explicit_false_disables_even_with_endpoint() {
        let cfg = ObservabilityConfig {
            otlp: OtlpConfig {
                traces: OtlpTracesConfig {
                    enabled: Some(false),
                    ..Default::default()
                },
            },
        };
        let env = FakeEnv::new().set(otel::ENDPOINT, "http://collector:4317");
        let r = cfg.resolve_with_env(&env).expect("resolve");
        assert!(!r.enabled);
    }

    #[test]
    fn enabled_empty_endpoint_value_treated_as_unset() {
        let cfg = ObservabilityConfig::default();
        let env = FakeEnv::new().set(otel::ENDPOINT, "");
        let r = cfg.resolve_with_env(&env).expect("resolve");
        assert!(!r.enabled);
    }

    // --- capture content -------------------------------------------------

    #[test]
    fn capture_content_env_false_disables() {
        let cfg = ObservabilityConfig::default();
        let env = FakeEnv::new().set(otel::CAPTURE_CONTENT, "false");
        let r = cfg.resolve_with_env(&env).expect("resolve");
        assert!(!r.capture_content);
    }

    #[test]
    fn capture_content_env_accepts_various_truthy_falsy() {
        let cfg = ObservabilityConfig::default();
        for (val, expected) in [
            ("true", true),
            ("TRUE", true),
            ("1", true),
            ("yes", true),
            ("on", true),
            ("false", false),
            ("0", false),
            ("no", false),
            ("off", false),
        ] {
            let env = FakeEnv::new().set(otel::CAPTURE_CONTENT, val);
            let r = cfg.resolve_with_env(&env).expect("resolve");
            assert_eq!(r.capture_content, expected, "failed for {val}");
        }
    }

    #[test]
    fn capture_content_unparseable_env_falls_back_to_default() {
        let cfg = ObservabilityConfig::default();
        let env = FakeEnv::new().set(otel::CAPTURE_CONTENT, "maybe");
        let r = cfg.resolve_with_env(&env).expect("resolve");
        assert!(r.capture_content);
    }

    #[test]
    fn capture_content_toml_wins_over_env() {
        let cfg = ObservabilityConfig {
            otlp: OtlpConfig {
                traces: OtlpTracesConfig {
                    capture_content: Some(false),
                    ..Default::default()
                },
            },
        };
        let env = FakeEnv::new().set(otel::CAPTURE_CONTENT, "true");
        let r = cfg.resolve_with_env(&env).expect("resolve");
        assert!(!r.capture_content);
    }

    // --- body caps -------------------------------------------------------

    #[test]
    fn body_caps_default_to_1_and_4_mib() {
        let cfg = ObservabilityConfig::default();
        let r = cfg.resolve_with_env(&FakeEnv::new()).expect("resolve");
        assert_eq!(r.request_body_cap_bytes, 1_048_576);
        assert_eq!(r.response_body_cap_bytes, 4_194_304);
    }

    #[test]
    fn body_caps_can_be_overridden() {
        let cfg = ObservabilityConfig {
            otlp: OtlpConfig {
                traces: OtlpTracesConfig {
                    request_body_cap_bytes: Some(2_000_000),
                    response_body_cap_bytes: Some(8_000_000),
                    ..Default::default()
                },
            },
        };
        let r = cfg.resolve_with_env(&FakeEnv::new()).expect("resolve");
        assert_eq!(r.request_body_cap_bytes, 2_000_000);
        assert_eq!(r.response_body_cap_bytes, 8_000_000);
    }

    // --- max_attribute_bytes --------------------------------------------

    #[test]
    fn max_attribute_bytes_defaults_to_4_mib() {
        let cfg = ObservabilityConfig::default();
        let r = cfg.resolve_with_env(&FakeEnv::new()).expect("resolve");
        assert_eq!(r.max_attribute_bytes, 4_194_304);
    }

    #[test]
    fn max_attribute_bytes_can_be_overridden() {
        let cfg = ObservabilityConfig {
            otlp: OtlpConfig {
                traces: OtlpTracesConfig {
                    max_attribute_bytes: 65_536,
                    ..Default::default()
                },
            },
        };
        let r = cfg.resolve_with_env(&FakeEnv::new()).expect("resolve");
        assert_eq!(r.max_attribute_bytes, 65_536);
    }

    // --- TOML deserialize round-trip ------------------------------------

    #[test]
    fn deserialize_full_observability_section() {
        let toml_str = r#"
            [otlp.traces]
            enabled = true
            capture_content = false
            request_body_cap_bytes = 65536
            response_body_cap_bytes = 524288
            max_attribute_bytes = 131072
        "#;
        let cfg: ObservabilityConfig = toml::from_str(toml_str).expect("parse");
        assert_eq!(cfg.otlp.traces.enabled, Some(true));
        assert_eq!(cfg.otlp.traces.capture_content, Some(false));
        assert_eq!(cfg.otlp.traces.request_body_cap_bytes, Some(65_536));
        assert_eq!(cfg.otlp.traces.response_body_cap_bytes, Some(524_288));
        assert_eq!(cfg.otlp.traces.max_attribute_bytes, 131_072);
    }

    #[test]
    fn deserialize_unknown_top_level_field_errors() {
        let toml_str = r#"
            not_a_real_field = "surprise"
        "#;
        assert!(toml::from_str::<ObservabilityConfig>(toml_str).is_err());
    }

    #[test]
    fn deserialize_unknown_otlp_field_errors() {
        let toml_str = r#"
            [otlp]
            not_a_real_field = "surprise"
        "#;
        assert!(toml::from_str::<ObservabilityConfig>(toml_str).is_err());
    }

    #[test]
    fn deserialize_unknown_traces_field_errors() {
        let toml_str = r#"
            [otlp.traces]
            not_a_real_field = "surprise"
        "#;
        assert!(toml::from_str::<ObservabilityConfig>(toml_str).is_err());
    }

    #[test]
    fn deserialize_empty_section_yields_default() {
        let cfg: ObservabilityConfig = toml::from_str("").expect("parse empty");
        assert!(cfg.otlp.traces.enabled.is_none());
        assert!(cfg.otlp.traces.capture_content.is_none());
        assert!(cfg.otlp.traces.request_body_cap_bytes.is_none());
        assert!(cfg.otlp.traces.response_body_cap_bytes.is_none());
        // `max_attribute_bytes` uses a value-typed serde default rather
        // than `Option<u64>`, so an omitted TOML field deserializes to
        // the 4 MiB default directly.
        assert_eq!(cfg.otlp.traces.max_attribute_bytes, 4_194_304);
    }
}
