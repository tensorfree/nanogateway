//! `[observability]` configuration for telemetry export.
//!
//! Layout: the schema groups settings by exporter, then by signal.
//!
//! ```text
//! [observability]                       # exporter-agnostic switches
//! [observability.{exporter}]            # exporter-specific config
//! [observability.{exporter}.{signal}]   # signal-specific config under that exporter
//! ```
//!
//! Currently only OTLP traces are wired up — the recognized sections are
//! `[observability]`, `[observability.otlp]`, and `[observability.otlp.traces]`.
//!
//! ## What lives in TOML vs. env
//!
//! Anything the OTel SDK already exposes as a standard env var is configured
//! **only** through that env var — the TOML schema does not duplicate it.
//! Resolution reads:
//!
//! - `OTEL_EXPORTER_OTLP_ENDPOINT` for the collector endpoint
//! - `OTEL_EXPORTER_OTLP_PROTOCOL` for the transport (`grpc` | `http/protobuf`)
//! - `OTEL_EXPORTER_OTLP_HEADERS` for OTLP request headers
//! - `OTEL_SERVICE_NAME` for the `service.name` resource attribute
//!
//! TOML carries the `enabled` switch, the per-signal body caps, and
//! `capture_content` (which can also be set via
//! `OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT`; TOML wins).
//!
//! [`ObservabilityConfig::resolve`] reads env vars from the process
//! environment. Tests use [`ObservabilityConfig::resolve_with_env`] to inject
//! a deterministic [`EnvSource`] without mutating process-global state.
//!
//! # Forward compatibility
//!
//! The schema is committed to be stable. Grouping by exporter first lets it
//! grow with new exporters and signals without breaking changes:
//!
//! - **`[observability]` is exporter-agnostic.** Future exporter-agnostic
//!   switches (e.g. sampling) land here.
//! - **Each exporter gets its own subsection.** Adding Prometheus later would
//!   introduce `[observability.prometheus]` with Prometheus-specific knobs
//!   (bind address, scrape path), without touching `[observability.otlp]`.
//! - **Signals nest under their exporter.** `[observability.otlp.traces]` and
//!   a future `[observability.otlp.logs]` would coexist with a future
//!   `[observability.prometheus.metrics]`. The path itself encodes the
//!   exporter choice — no separate `exporter = "..."` selector field needed.

use crate::env::{EnvSource, StdEnvSource, otel};
use secrecy::SecretString;
use serde::Deserialize;
use std::collections::HashMap;

// =============================================================================
// Defaults
// =============================================================================

const DEFAULT_SERVICE_NAME: &str = "nanogateway";
const DEFAULT_PROTOCOL: OtlpProtocol = OtlpProtocol::Grpc;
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
///
/// Only carries per-signal subsections; OTLP transport settings (endpoint,
/// protocol, headers) are read from the standard `OTEL_EXPORTER_OTLP_*` env
/// vars and not duplicated in TOML.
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
    /// `true` when `OTEL_EXPORTER_OTLP_ENDPOINT` resolves, else `false`.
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

/// OTLP transport protocol.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
pub enum OtlpProtocol {
    /// gRPC over HTTP/2 (default port 4317).
    #[serde(rename = "grpc")]
    Grpc,
    /// Protobuf over HTTP/1.1 (default port 4318, path `/v1/traces`).
    #[serde(rename = "http/protobuf")]
    HttpProtobuf,
}

impl OtlpProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Grpc => "grpc",
            Self::HttpProtobuf => "http/protobuf",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "grpc" => Some(Self::Grpc),
            "http/protobuf" => Some(Self::HttpProtobuf),
            _ => None,
        }
    }
}

// =============================================================================
// Resolved config
// =============================================================================

/// OTLP trace exporter configuration after env-var resolution + default
/// substitution.
///
/// Consumed by `nanogateway-otel`'s `setup_observability` to wire up the OTel
/// SDK trace exporter pipeline. Fields are flat — the TOML split between
/// `[observability]`, `[observability.otlp]`, and `[observability.otlp.traces]`
/// is a config-surface concern; downstream just sees the values it needs to
/// build one trace exporter.
#[derive(Debug)]
pub struct ResolvedOtlpTracesConfig {
    /// `true` iff the OTLP exporter should be wired up. When `false`, the
    /// gateway runs without telemetry (the OTel `tracing` layer is built but
    /// inert per design doc §11.1, §18.2).
    pub enabled: bool,

    /// Resolved OTLP collector endpoint, or `None` if no endpoint was set
    /// anywhere. When `None`, `enabled` will be `false`.
    pub endpoint: Option<String>,

    pub protocol: OtlpProtocol,

    pub service_name: String,

    /// Resolved header values. Secrets are stored as [`SecretString`] so the
    /// `Debug` impl on [`ResolvedOtlpTracesConfig`] doesn't accidentally leak
    /// them into logs.
    pub headers: HashMap<String, SecretString>,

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
        "invalid `OTEL_EXPORTER_OTLP_PROTOCOL` value `{value}` (expected `grpc` or `http/protobuf`)"
    )]
    InvalidProtocol { value: String },

    #[error("invalid `OTEL_EXPORTER_OTLP_HEADERS` entry `{entry}`: expected `key=value`")]
    InvalidHeaderEnv { entry: String },

    #[error(
        "`[observability.otlp.traces].enabled = true` requires `OTEL_EXPORTER_OTLP_ENDPOINT` to be set"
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

        // endpoint — env only
        let endpoint = nonempty(env.get(otel::ENDPOINT));

        // enabled: explicit > derived-from-endpoint
        let enabled = match traces.enabled {
            Some(true) => {
                if endpoint.as_deref().is_none_or(str::is_empty) {
                    return Err(ObservabilityError::EnabledWithoutEndpoint);
                }
                true
            }
            Some(false) => false,
            None => endpoint.as_deref().is_some_and(|s| !s.is_empty()),
        };

        // protocol — skip env-var parsing when traces are disabled, so a
        // malformed `OTEL_EXPORTER_OTLP_PROTOCOL` doesn't fail startup for a
        // gateway that was never going to export traces.
        let protocol = if !enabled {
            DEFAULT_PROTOCOL
        } else {
            match nonempty(env.get(otel::PROTOCOL)) {
                Some(s) => OtlpProtocol::parse(&s)
                    .ok_or(ObservabilityError::InvalidProtocol { value: s })?,
                None => DEFAULT_PROTOCOL,
            }
        };

        // service name (Resource, exporter-agnostic)
        let service_name = nonempty(env.get(otel::SERVICE_NAME))
            .unwrap_or_else(|| DEFAULT_SERVICE_NAME.to_owned());

        // capture content (trace-specific)
        let capture_content = match traces.capture_content {
            Some(b) => b,
            None => match nonempty(env.get(otel::CAPTURE_CONTENT)) {
                Some(s) => parse_bool(&s).unwrap_or(DEFAULT_CAPTURE_CONTENT),
                None => DEFAULT_CAPTURE_CONTENT,
            },
        };

        // body caps (trace-specific)
        let request_body_cap_bytes = traces
            .request_body_cap_bytes
            .unwrap_or(DEFAULT_REQUEST_BODY_CAP_BYTES);
        let response_body_cap_bytes = traces
            .response_body_cap_bytes
            .unwrap_or(DEFAULT_RESPONSE_BODY_CAP_BYTES);
        let max_attribute_bytes = traces.max_attribute_bytes;

        // headers — env only. Skip parsing when disabled so a malformed
        // `OTEL_EXPORTER_OTLP_HEADERS` doesn't break startup for a gateway
        // that won't export traces.
        let mut headers: HashMap<String, SecretString> = HashMap::new();
        if enabled && let Some(env_h) = nonempty(env.get(otel::HEADERS)) {
            parse_otlp_headers_env(&env_h, &mut headers)?;
        }

        Ok(ResolvedOtlpTracesConfig {
            enabled,
            endpoint,
            protocol,
            service_name,
            headers,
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

fn parse_otlp_headers_env(
    s: &str,
    out: &mut HashMap<String, SecretString>,
) -> Result<(), ObservabilityError> {
    // OTel spec format: comma-separated `key=value` pairs.
    for entry in s.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let Some((k, v)) = entry.split_once('=') else {
            return Err(ObservabilityError::InvalidHeaderEnv {
                entry: entry.to_owned(),
            });
        };
        let k = k.trim();
        if k.is_empty() {
            return Err(ObservabilityError::InvalidHeaderEnv {
                entry: entry.to_owned(),
            });
        }
        out.insert(k.to_owned(), SecretString::from(v.trim().to_owned()));
    }
    Ok(())
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::EnvKey;
    use secrecy::ExposeSecret;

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
    fn empty_config_with_empty_env_disables_traces() {
        let cfg = ObservabilityConfig::default();
        let r = cfg.resolve_with_env(&FakeEnv::new()).expect("resolve");
        assert!(!r.enabled);
        assert!(r.endpoint.is_none());
        assert_eq!(r.protocol, OtlpProtocol::Grpc);
        assert_eq!(r.service_name, "nanogateway");
        assert!(r.headers.is_empty());
        assert!(r.capture_content);
        assert_eq!(r.request_body_cap_bytes, 1_048_576);
        assert_eq!(r.response_body_cap_bytes, 4_194_304);
        assert_eq!(r.max_attribute_bytes, 4_194_304);
    }

    // --- endpoint --------------------------------------------------------

    #[test]
    fn endpoint_from_env_enables_traces() {
        let cfg = ObservabilityConfig::default();
        let env = FakeEnv::new().set(otel::ENDPOINT, "http://collector:4317");
        let r = cfg.resolve_with_env(&env).expect("resolve");
        assert!(r.enabled);
        assert_eq!(r.endpoint.as_deref(), Some("http://collector:4317"));
    }

    // --- enabled ---------------------------------------------------------

    #[test]
    fn explicit_enabled_false_overrides_endpoint() {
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
        // endpoint is still resolved — it just isn't used
        assert_eq!(r.endpoint.as_deref(), Some("http://collector:4317"));
    }

    #[test]
    fn explicit_enabled_true_without_endpoint_errors() {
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
    fn empty_endpoint_env_does_not_enable() {
        let cfg = ObservabilityConfig::default();
        let env = FakeEnv::new().set(otel::ENDPOINT, "");
        let r = cfg.resolve_with_env(&env).expect("resolve");
        assert!(!r.enabled);
    }

    #[test]
    fn disabled_skips_invalid_protocol_env() {
        // Explicit `enabled = false` must not validate exporter env vars; an
        // OTel-instrumented host with a malformed global protocol setting
        // shouldn't break a gateway that opts out of traces.
        let cfg = ObservabilityConfig {
            otlp: OtlpConfig {
                traces: OtlpTracesConfig {
                    enabled: Some(false),
                    ..Default::default()
                },
            },
        };
        let env = FakeEnv::new().set(otel::PROTOCOL, "carrier-pigeon");
        let r = cfg.resolve_with_env(&env).expect("resolve");
        assert!(!r.enabled);
        assert_eq!(r.protocol, OtlpProtocol::Grpc);
    }

    #[test]
    fn disabled_skips_invalid_headers_env() {
        let cfg = ObservabilityConfig {
            otlp: OtlpConfig {
                traces: OtlpTracesConfig {
                    enabled: Some(false),
                    ..Default::default()
                },
            },
        };
        let env = FakeEnv::new().set(otel::HEADERS, "this is not a valid header list");
        let r = cfg.resolve_with_env(&env).expect("resolve");
        assert!(!r.enabled);
        assert!(r.headers.is_empty());
    }

    #[test]
    fn implicitly_disabled_skips_invalid_protocol_env() {
        // No endpoint, no explicit enabled — implicitly disabled. The same
        // skip-validation behavior applies.
        let cfg = ObservabilityConfig::default();
        let env = FakeEnv::new().set(otel::PROTOCOL, "carrier-pigeon");
        let r = cfg.resolve_with_env(&env).expect("resolve");
        assert!(!r.enabled);
        assert_eq!(r.protocol, OtlpProtocol::Grpc);
    }

    // --- protocol --------------------------------------------------------

    #[test]
    fn protocol_default_is_grpc() {
        let cfg = ObservabilityConfig::default();
        let r = cfg.resolve_with_env(&FakeEnv::new()).expect("resolve");
        assert_eq!(r.protocol, OtlpProtocol::Grpc);
    }

    #[test]
    fn protocol_from_env() {
        let cfg = ObservabilityConfig::default();
        // endpoint must be set or env protocol is ignored (traces disabled)
        let env = FakeEnv::new()
            .set(otel::ENDPOINT, "http://collector:4317")
            .set(otel::PROTOCOL, "http/protobuf");
        let r = cfg.resolve_with_env(&env).expect("resolve");
        assert_eq!(r.protocol, OtlpProtocol::HttpProtobuf);
    }

    #[test]
    fn invalid_protocol_env_errors() {
        let cfg = ObservabilityConfig::default();
        let env = FakeEnv::new()
            .set(otel::ENDPOINT, "http://collector:4317")
            .set(otel::PROTOCOL, "carrier-pigeon");
        let err = cfg.resolve_with_env(&env).unwrap_err();
        assert!(matches!(err, ObservabilityError::InvalidProtocol { .. }));
    }

    // --- service name ----------------------------------------------------

    #[test]
    fn service_name_from_env_falls_back_to_default() {
        let cfg = ObservabilityConfig::default();
        let r1 = cfg.resolve_with_env(&FakeEnv::new()).expect("resolve");
        assert_eq!(r1.service_name, "nanogateway");

        let env = FakeEnv::new().set(otel::SERVICE_NAME, "my-svc");
        let r2 = cfg.resolve_with_env(&env).expect("resolve");
        assert_eq!(r2.service_name, "my-svc");
    }

    // --- capture content -------------------------------------------------

    #[test]
    fn capture_content_default_is_true() {
        let cfg = ObservabilityConfig::default();
        let r = cfg.resolve_with_env(&FakeEnv::new()).expect("resolve");
        assert!(r.capture_content);
    }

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

    // --- headers ---------------------------------------------------------

    #[test]
    fn headers_from_env() {
        let cfg = ObservabilityConfig::default();
        let env = FakeEnv::new()
            .set(otel::ENDPOINT, "http://collector:4317")
            .set(otel::HEADERS, "api-key=abc,x-tenant=foo");
        let r = cfg.resolve_with_env(&env).expect("resolve");
        assert_eq!(r.headers.len(), 2);
        assert_eq!(r.headers["api-key"].expose_secret(), "abc");
        assert_eq!(r.headers["x-tenant"].expose_secret(), "foo");
    }

    #[test]
    fn headers_env_with_whitespace_trimmed() {
        let cfg = ObservabilityConfig::default();
        let env = FakeEnv::new()
            .set(otel::ENDPOINT, "http://collector:4317")
            .set(otel::HEADERS, "  api-key = abc , x-foo = bar  ");
        let r = cfg.resolve_with_env(&env).expect("resolve");
        assert_eq!(r.headers["api-key"].expose_secret(), "abc");
        assert_eq!(r.headers["x-foo"].expose_secret(), "bar");
    }

    #[test]
    fn headers_invalid_env_entry_errors() {
        let cfg = ObservabilityConfig::default();
        // traces must be enabled or env-header parsing is skipped
        let env = FakeEnv::new()
            .set(otel::ENDPOINT, "http://collector:4317")
            .set(otel::HEADERS, "no_equals_sign");
        let err = cfg.resolve_with_env(&env).unwrap_err();
        assert!(matches!(err, ObservabilityError::InvalidHeaderEnv { .. }));
    }

    #[test]
    fn headers_env_empty_key_errors() {
        let cfg = ObservabilityConfig::default();
        let env = FakeEnv::new()
            .set(otel::ENDPOINT, "http://collector:4317")
            .set(otel::HEADERS, "  =token");
        let err = cfg.resolve_with_env(&env).unwrap_err();
        assert!(matches!(err, ObservabilityError::InvalidHeaderEnv { .. }));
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
        assert!(cfg.otlp.traces.request_body_cap_bytes.is_none());
        assert!(cfg.otlp.traces.response_body_cap_bytes.is_none());
        // `max_attribute_bytes` uses a value-typed serde default rather
        // than `Option<u64>`, so an omitted TOML field deserializes to
        // the 4 MiB default directly.
        assert_eq!(cfg.otlp.traces.max_attribute_bytes, 4_194_304);
    }

    // --- protocol helpers ------------------------------------------------

    #[test]
    fn protocol_as_str_round_trip() {
        assert_eq!(OtlpProtocol::Grpc.as_str(), "grpc");
        assert_eq!(OtlpProtocol::HttpProtobuf.as_str(), "http/protobuf");
    }
}
