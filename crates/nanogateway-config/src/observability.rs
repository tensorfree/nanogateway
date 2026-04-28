//! `[observability]` configuration for telemetry export.
//!
//! Layout: the schema groups settings by exporter, then by signal.
//!
//! ```text
//! [observability]                       # Resource attributes (exporter-agnostic)
//! [observability.{exporter}]            # exporter-specific config
//! [observability.{exporter}.{signal}]   # signal-specific config under that exporter
//! ```
//!
//! Currently only OTLP traces are wired up — the recognized sections are
//! `[observability]`, `[observability.otlp]`, and `[observability.otlp.traces]`.
//!
//! Resolution order per key: **TOML > env var > built-in default.** Standard
//! OTel SDK env vars (`OTEL_EXPORTER_OTLP_ENDPOINT`, `OTEL_SERVICE_NAME`, etc.)
//! act as fallbacks for unset TOML fields; `OTEL_EXPORTER_OTLP_HEADERS` is
//! parsed and merged with the TOML `headers` map (TOML wins on conflict).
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
//! - **`[observability]` is exporter-agnostic.** Currently just `service_name`,
//!   an OTel Resource attribute applied across every signal regardless of how
//!   it's exported.
//! - **Each exporter gets its own subsection.** Adding Prometheus later would
//!   introduce `[observability.prometheus]` with Prometheus-specific knobs
//!   (bind address, scrape path), without touching `[observability.otlp]`.
//! - **Signals nest under their exporter.** `[observability.otlp.traces]` and
//!   a future `[observability.otlp.logs]` would coexist with a future
//!   `[observability.prometheus.metrics]`. The path itself encodes the
//!   exporter choice — no separate `exporter = "..."` selector field needed.
//! - **Per-signal OTLP overrides are non-breaking additions.** Mirroring
//!   `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` etc., a signal subsection can later
//!   get its own optional `endpoint` / `protocol` / `headers` that override
//!   the shared `[observability.otlp]` values for that signal only.

use crate::credential::LiteralOrCredentialSource;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

// =============================================================================
// Defaults
// =============================================================================

const DEFAULT_SERVICE_NAME: &str = "nanogateway";
const DEFAULT_PROTOCOL: OtlpProtocol = OtlpProtocol::Grpc;
const DEFAULT_CAPTURE_CONTENT: bool = true;
const DEFAULT_REQUEST_BODY_CAP_BYTES: u64 = 1_048_576; // 1 MiB
const DEFAULT_RESPONSE_BODY_CAP_BYTES: u64 = 4_194_304; // 4 MiB

const ENV_ENDPOINT: &str = "OTEL_EXPORTER_OTLP_ENDPOINT";
const ENV_PROTOCOL: &str = "OTEL_EXPORTER_OTLP_PROTOCOL";
const ENV_SERVICE_NAME: &str = "OTEL_SERVICE_NAME";
const ENV_HEADERS: &str = "OTEL_EXPORTER_OTLP_HEADERS";
const ENV_CAPTURE_CONTENT: &str = "OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT";

// =============================================================================
// Config (TOML shape)
// =============================================================================

/// TOML shape for the `[observability]` section. All fields are optional;
/// resolution is via [`ObservabilityConfig::resolve`].
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ObservabilityConfig {
    /// Service name (Resource attribute). Falls back to `OTEL_SERVICE_NAME`,
    /// then `"nanogateway"`. Exporter-agnostic — applies to every signal
    /// regardless of how it's exported.
    #[serde(default)]
    pub service_name: Option<String>,

    /// `[observability.otlp]` — OTLP exporter config and its signal subsections.
    #[serde(default)]
    pub otlp: OtlpConfig,
}

/// TOML shape for the `[observability.otlp]` section.
///
/// Holds OTLP exporter settings shared across every signal exported via OTLP,
/// plus per-signal subsections.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OtlpConfig {
    /// OTLP collector endpoint. Falls back to `OTEL_EXPORTER_OTLP_ENDPOINT`.
    #[serde(default)]
    pub endpoint: Option<String>,

    /// OTLP transport. Falls back to `OTEL_EXPORTER_OTLP_PROTOCOL`.
    #[serde(default)]
    pub protocol: Option<OtlpProtocol>,

    /// Extra OTLP request headers. Merged with `OTEL_EXPORTER_OTLP_HEADERS`;
    /// TOML wins on conflict. Values may use the `env::FOO` indirection to
    /// pull from the environment.
    #[serde(default)]
    pub headers: HashMap<String, LiteralOrCredentialSource>,

    /// `[observability.otlp.traces]` — OTLP trace-export-specific settings.
    #[serde(default)]
    pub traces: OtlpTracesConfig,
}

/// TOML shape for the `[observability.otlp.traces]` section.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OtlpTracesConfig {
    /// Whether the OTLP trace exporter is wired up. If unset, defaults to
    /// `true` when an endpoint resolves (TOML or env), else `false`.
    #[serde(default)]
    pub enabled: Option<bool>,

    /// Whether to record `gen_ai.{input,output}.messages`,
    /// `gen_ai.system_instructions`, and `gen_ai.tool.definitions`. Falls back
    /// to `OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT`, then `true`.
    #[serde(default)]
    pub capture_content: Option<bool>,

    /// Cap on bytes buffered for parsing the request body. Above this, content
    /// attributes are dropped entirely and `nanogateway.otel.request_body_dropped`
    /// is set on the span.
    #[serde(default)]
    pub request_body_cap_bytes: Option<u64>,

    /// Cap on bytes buffered for parsing the response body. Above this,
    /// content attributes are dropped entirely and `nanogateway.otel.body_dropped`
    /// is set on the span.
    #[serde(default)]
    pub response_body_cap_bytes: Option<u64>,
}

/// OTLP transport protocol.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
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

/// OTLP trace exporter configuration after env-var fallback + default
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

    pub request_body_cap_bytes: u64,

    pub response_body_cap_bytes: u64,
}

// =============================================================================
// Errors
// =============================================================================

#[derive(Debug, thiserror::Error)]
pub enum ObservabilityError {
    #[error(
        "environment variable `{var_name}` not found (referenced by `[observability.otlp].headers`)"
    )]
    EnvVarNotFound { var_name: String },

    #[error(
        "invalid `OTEL_EXPORTER_OTLP_PROTOCOL` value `{value}` (expected `grpc` or `http/protobuf`)"
    )]
    InvalidProtocol { value: String },

    #[error("invalid `OTEL_EXPORTER_OTLP_HEADERS` entry `{entry}`: expected `key=value`")]
    InvalidHeaderEnv { entry: String },

    #[error(
        "`[observability.otlp.traces].enabled = true` requires an endpoint (set `[observability.otlp].endpoint` or `OTEL_EXPORTER_OTLP_ENDPOINT`)"
    )]
    EnabledWithoutEndpoint,
}

// =============================================================================
// Env source — an injectable abstraction over `std::env::var`
// =============================================================================

/// Dependency-injection seam over `std::env::var`. Tests pass a deterministic
/// implementation; production code uses [`StdEnvSource`].
pub trait EnvSource {
    fn get(&self, var: &str) -> Option<String>;
}

/// `EnvSource` backed by the process environment.
pub struct StdEnvSource;

impl EnvSource for StdEnvSource {
    fn get(&self, var: &str) -> Option<String> {
        std::env::var(var).ok()
    }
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
        let otlp = &self.otlp;
        let traces = &otlp.traces;

        // endpoint (shared OTLP)
        let endpoint = otlp
            .endpoint
            .clone()
            .or_else(|| nonempty(env.get(ENV_ENDPOINT)));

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
        let protocol = match &otlp.protocol {
            Some(p) => *p,
            None if !enabled => DEFAULT_PROTOCOL,
            None => match nonempty(env.get(ENV_PROTOCOL)) {
                Some(s) => OtlpProtocol::parse(&s)
                    .ok_or(ObservabilityError::InvalidProtocol { value: s })?,
                None => DEFAULT_PROTOCOL,
            },
        };

        // service name (Resource, exporter-agnostic)
        let service_name = self
            .service_name
            .clone()
            .or_else(|| nonempty(env.get(ENV_SERVICE_NAME)))
            .unwrap_or_else(|| DEFAULT_SERVICE_NAME.to_owned());

        // capture content (trace-specific)
        let capture_content = match traces.capture_content {
            Some(b) => b,
            None => match nonempty(env.get(ENV_CAPTURE_CONTENT)) {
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

        // headers: env first, then overlay TOML (TOML wins on conflict). Skip
        // entirely when disabled — headers are unused, and we don't want
        // malformed `OTEL_EXPORTER_OTLP_HEADERS` or missing env-indirection
        // vars to break startup for a gateway that won't export traces.
        let mut headers: HashMap<String, SecretString> = HashMap::new();
        if enabled {
            if let Some(env_h) = nonempty(env.get(ENV_HEADERS)) {
                parse_otlp_headers_env(&env_h, &mut headers)?;
            }
            for (k, v) in &otlp.headers {
                let value = match v {
                    LiteralOrCredentialSource::Literal(s) => s.clone(),
                    LiteralOrCredentialSource::Env(name) => {
                        env.get(name)
                            .ok_or_else(|| ObservabilityError::EnvVarNotFound {
                                var_name: name.clone(),
                            })?
                    }
                };
                headers.insert(k.clone(), SecretString::from(value));
            }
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
    use secrecy::ExposeSecret;

    /// Test [`EnvSource`] backed by a `HashMap`. Avoids mutating
    /// process-global env state, which would race across concurrent tests.
    #[derive(Default)]
    struct FakeEnv(HashMap<String, String>);

    impl FakeEnv {
        fn new() -> Self {
            Self::default()
        }
        fn set(mut self, k: &str, v: &str) -> Self {
            self.0.insert(k.to_owned(), v.to_owned());
            self
        }
    }

    impl EnvSource for FakeEnv {
        fn get(&self, var: &str) -> Option<String> {
            self.0.get(var).cloned()
        }
    }

    /// Build an `ObservabilityConfig` with an OTLP endpoint set; common case
    /// for tests that just want telemetry enabled.
    fn cfg_with_endpoint(endpoint: &str) -> ObservabilityConfig {
        ObservabilityConfig {
            otlp: OtlpConfig {
                endpoint: Some(endpoint.into()),
                ..Default::default()
            },
            ..Default::default()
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
    }

    // --- endpoint --------------------------------------------------------

    #[test]
    fn endpoint_from_toml_enables_traces() {
        let cfg = cfg_with_endpoint("http://collector:4317");
        let r = cfg.resolve_with_env(&FakeEnv::new()).expect("resolve");
        assert!(r.enabled);
        assert_eq!(r.endpoint.as_deref(), Some("http://collector:4317"));
    }

    #[test]
    fn endpoint_from_env_enables_traces() {
        let cfg = ObservabilityConfig::default();
        let env = FakeEnv::new().set(ENV_ENDPOINT, "http://collector:4317");
        let r = cfg.resolve_with_env(&env).expect("resolve");
        assert!(r.enabled);
        assert_eq!(r.endpoint.as_deref(), Some("http://collector:4317"));
    }

    #[test]
    fn toml_endpoint_wins_over_env() {
        let cfg = cfg_with_endpoint("http://toml:4317");
        let env = FakeEnv::new().set(ENV_ENDPOINT, "http://env:4317");
        let r = cfg.resolve_with_env(&env).expect("resolve");
        assert_eq!(r.endpoint.as_deref(), Some("http://toml:4317"));
    }

    // --- enabled ---------------------------------------------------------

    #[test]
    fn explicit_enabled_false_overrides_endpoint() {
        let cfg = ObservabilityConfig {
            otlp: OtlpConfig {
                endpoint: Some("http://collector:4317".into()),
                traces: OtlpTracesConfig {
                    enabled: Some(false),
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        };
        let r = cfg.resolve_with_env(&FakeEnv::new()).expect("resolve");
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
                ..Default::default()
            },
            ..Default::default()
        };
        let err = cfg.resolve_with_env(&FakeEnv::new()).unwrap_err();
        assert!(matches!(err, ObservabilityError::EnabledWithoutEndpoint));
    }

    #[test]
    fn empty_endpoint_string_does_not_enable() {
        let cfg = cfg_with_endpoint("");
        let r = cfg.resolve_with_env(&FakeEnv::new()).expect("resolve");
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
                ..Default::default()
            },
            ..Default::default()
        };
        let env = FakeEnv::new().set(ENV_PROTOCOL, "carrier-pigeon");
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
                ..Default::default()
            },
            ..Default::default()
        };
        let env = FakeEnv::new().set(ENV_HEADERS, "this is not a valid header list");
        let r = cfg.resolve_with_env(&env).expect("resolve");
        assert!(!r.enabled);
        assert!(r.headers.is_empty());
    }

    #[test]
    fn disabled_skips_missing_header_env_indirection() {
        let mut h = HashMap::new();
        h.insert(
            "api-key".to_owned(),
            LiteralOrCredentialSource::Env("OTLP_API_KEY".into()),
        );
        let cfg = ObservabilityConfig {
            otlp: OtlpConfig {
                headers: h,
                traces: OtlpTracesConfig {
                    enabled: Some(false),
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        };
        // OTLP_API_KEY is missing — would be an error if traces were enabled
        let r = cfg.resolve_with_env(&FakeEnv::new()).expect("resolve");
        assert!(!r.enabled);
        assert!(r.headers.is_empty());
    }

    #[test]
    fn implicitly_disabled_skips_invalid_protocol_env() {
        // No endpoint, no explicit enabled — implicitly disabled. The same
        // skip-validation behavior applies.
        let cfg = ObservabilityConfig::default();
        let env = FakeEnv::new().set(ENV_PROTOCOL, "carrier-pigeon");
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
            .set(ENV_ENDPOINT, "http://collector:4317")
            .set(ENV_PROTOCOL, "http/protobuf");
        let r = cfg.resolve_with_env(&env).expect("resolve");
        assert_eq!(r.protocol, OtlpProtocol::HttpProtobuf);
    }

    #[test]
    fn invalid_protocol_env_errors() {
        let cfg = ObservabilityConfig::default();
        let env = FakeEnv::new()
            .set(ENV_ENDPOINT, "http://collector:4317")
            .set(ENV_PROTOCOL, "carrier-pigeon");
        let err = cfg.resolve_with_env(&env).unwrap_err();
        assert!(matches!(err, ObservabilityError::InvalidProtocol { .. }));
    }

    #[test]
    fn protocol_toml_wins_over_env() {
        let cfg = ObservabilityConfig {
            otlp: OtlpConfig {
                protocol: Some(OtlpProtocol::Grpc),
                ..Default::default()
            },
            ..Default::default()
        };
        let env = FakeEnv::new().set(ENV_PROTOCOL, "http/protobuf");
        let r = cfg.resolve_with_env(&env).expect("resolve");
        assert_eq!(r.protocol, OtlpProtocol::Grpc);
    }

    // --- service name ----------------------------------------------------

    #[test]
    fn service_name_from_env_falls_back_to_default() {
        let cfg = ObservabilityConfig::default();
        let r1 = cfg.resolve_with_env(&FakeEnv::new()).expect("resolve");
        assert_eq!(r1.service_name, "nanogateway");

        let env = FakeEnv::new().set(ENV_SERVICE_NAME, "my-svc");
        let r2 = cfg.resolve_with_env(&env).expect("resolve");
        assert_eq!(r2.service_name, "my-svc");
    }

    #[test]
    fn service_name_toml_wins_over_env() {
        let cfg = ObservabilityConfig {
            service_name: Some("toml-svc".into()),
            ..Default::default()
        };
        let env = FakeEnv::new().set(ENV_SERVICE_NAME, "env-svc");
        let r = cfg.resolve_with_env(&env).expect("resolve");
        assert_eq!(r.service_name, "toml-svc");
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
        let env = FakeEnv::new().set(ENV_CAPTURE_CONTENT, "false");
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
            let env = FakeEnv::new().set(ENV_CAPTURE_CONTENT, val);
            let r = cfg.resolve_with_env(&env).expect("resolve");
            assert_eq!(r.capture_content, expected, "failed for {val}");
        }
    }

    #[test]
    fn capture_content_unparseable_env_falls_back_to_default() {
        let cfg = ObservabilityConfig::default();
        let env = FakeEnv::new().set(ENV_CAPTURE_CONTENT, "maybe");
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
                ..Default::default()
            },
            ..Default::default()
        };
        let env = FakeEnv::new().set(ENV_CAPTURE_CONTENT, "true");
        let r = cfg.resolve_with_env(&env).expect("resolve");
        assert!(!r.capture_content);
    }

    // --- headers ---------------------------------------------------------

    #[test]
    fn headers_from_env_only() {
        let cfg = ObservabilityConfig::default();
        let env = FakeEnv::new()
            .set(ENV_ENDPOINT, "http://collector:4317")
            .set(ENV_HEADERS, "api-key=abc,x-tenant=foo");
        let r = cfg.resolve_with_env(&env).expect("resolve");
        assert_eq!(r.headers.len(), 2);
        assert_eq!(r.headers["api-key"].expose_secret(), "abc");
        assert_eq!(r.headers["x-tenant"].expose_secret(), "foo");
    }

    #[test]
    fn headers_env_with_whitespace_trimmed() {
        let cfg = ObservabilityConfig::default();
        let env = FakeEnv::new()
            .set(ENV_ENDPOINT, "http://collector:4317")
            .set(ENV_HEADERS, "  api-key = abc , x-foo = bar  ");
        let r = cfg.resolve_with_env(&env).expect("resolve");
        assert_eq!(r.headers["api-key"].expose_secret(), "abc");
        assert_eq!(r.headers["x-foo"].expose_secret(), "bar");
    }

    #[test]
    fn headers_invalid_env_entry_errors() {
        let cfg = ObservabilityConfig::default();
        // traces must be enabled or env-header parsing is skipped
        let env = FakeEnv::new()
            .set(ENV_ENDPOINT, "http://collector:4317")
            .set(ENV_HEADERS, "no_equals_sign");
        let err = cfg.resolve_with_env(&env).unwrap_err();
        assert!(matches!(err, ObservabilityError::InvalidHeaderEnv { .. }));
    }

    #[test]
    fn headers_env_empty_key_errors() {
        let cfg = ObservabilityConfig::default();
        let env = FakeEnv::new()
            .set(ENV_ENDPOINT, "http://collector:4317")
            .set(ENV_HEADERS, "  =token");
        let err = cfg.resolve_with_env(&env).unwrap_err();
        assert!(matches!(err, ObservabilityError::InvalidHeaderEnv { .. }));
    }

    #[test]
    fn headers_toml_literal() {
        let mut h = HashMap::new();
        h.insert(
            "api-key".to_owned(),
            LiteralOrCredentialSource::Literal("literal-value".into()),
        );
        let cfg = ObservabilityConfig {
            otlp: OtlpConfig {
                endpoint: Some("http://collector:4317".into()),
                headers: h,
                ..Default::default()
            },
            ..Default::default()
        };
        let r = cfg.resolve_with_env(&FakeEnv::new()).expect("resolve");
        assert_eq!(r.headers["api-key"].expose_secret(), "literal-value");
    }

    #[test]
    fn headers_toml_env_indirection() {
        let mut h = HashMap::new();
        h.insert(
            "api-key".to_owned(),
            LiteralOrCredentialSource::Env("OTLP_API_KEY".into()),
        );
        let cfg = ObservabilityConfig {
            otlp: OtlpConfig {
                endpoint: Some("http://collector:4317".into()),
                headers: h,
                ..Default::default()
            },
            ..Default::default()
        };
        let env = FakeEnv::new().set("OTLP_API_KEY", "secret-from-env");
        let r = cfg.resolve_with_env(&env).expect("resolve");
        assert_eq!(r.headers["api-key"].expose_secret(), "secret-from-env");
    }

    #[test]
    fn headers_toml_env_indirection_missing_var_errors() {
        let mut h = HashMap::new();
        h.insert(
            "api-key".to_owned(),
            LiteralOrCredentialSource::Env("OTLP_API_KEY".into()),
        );
        let cfg = ObservabilityConfig {
            otlp: OtlpConfig {
                endpoint: Some("http://collector:4317".into()),
                headers: h,
                ..Default::default()
            },
            ..Default::default()
        };
        let err = cfg.resolve_with_env(&FakeEnv::new()).unwrap_err();
        assert!(matches!(err, ObservabilityError::EnvVarNotFound { .. }));
    }

    #[test]
    fn headers_toml_overrides_env_on_same_key() {
        let mut h = HashMap::new();
        h.insert(
            "api-key".to_owned(),
            LiteralOrCredentialSource::Literal("from-toml".into()),
        );
        let cfg = ObservabilityConfig {
            otlp: OtlpConfig {
                endpoint: Some("http://collector:4317".into()),
                headers: h,
                ..Default::default()
            },
            ..Default::default()
        };
        let env = FakeEnv::new().set(ENV_HEADERS, "api-key=from-env,x-other=keep");
        let r = cfg.resolve_with_env(&env).expect("resolve");
        // TOML overrode api-key
        assert_eq!(r.headers["api-key"].expose_secret(), "from-toml");
        // env-only key preserved
        assert_eq!(r.headers["x-other"].expose_secret(), "keep");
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
                ..Default::default()
            },
            ..Default::default()
        };
        let r = cfg.resolve_with_env(&FakeEnv::new()).expect("resolve");
        assert_eq!(r.request_body_cap_bytes, 2_000_000);
        assert_eq!(r.response_body_cap_bytes, 8_000_000);
    }

    // --- TOML deserialize round-trip ------------------------------------

    #[test]
    fn deserialize_full_observability_section() {
        let toml_str = r#"
            service_name = "nano"

            [otlp]
            endpoint = "http://collector:4317"
            protocol = "grpc"
            headers = { "api-key" = "env::OTLP_API_KEY", "x-static" = "literal" }

            [otlp.traces]
            enabled = true
            capture_content = false
            request_body_cap_bytes = 65536
            response_body_cap_bytes = 524288
        "#;
        let cfg: ObservabilityConfig = toml::from_str(toml_str).expect("parse");
        assert_eq!(cfg.service_name.as_deref(), Some("nano"));
        assert_eq!(cfg.otlp.endpoint.as_deref(), Some("http://collector:4317"));
        assert_eq!(cfg.otlp.protocol, Some(OtlpProtocol::Grpc));
        assert_eq!(cfg.otlp.headers.len(), 2);
        assert_eq!(
            cfg.otlp.headers["api-key"],
            LiteralOrCredentialSource::Env("OTLP_API_KEY".into())
        );
        assert_eq!(
            cfg.otlp.headers["x-static"],
            LiteralOrCredentialSource::Literal("literal".into())
        );
        assert_eq!(cfg.otlp.traces.enabled, Some(true));
        assert_eq!(cfg.otlp.traces.capture_content, Some(false));
        assert_eq!(cfg.otlp.traces.request_body_cap_bytes, Some(65_536));
        assert_eq!(cfg.otlp.traces.response_body_cap_bytes, Some(524_288));
    }

    #[test]
    fn deserialize_protocol_http_protobuf() {
        let toml_str = r#"
            [otlp]
            protocol = "http/protobuf"
        "#;
        let cfg: ObservabilityConfig = toml::from_str(toml_str).expect("parse");
        assert_eq!(cfg.otlp.protocol, Some(OtlpProtocol::HttpProtobuf));
    }

    #[test]
    fn deserialize_unknown_protocol_errors() {
        let toml_str = r#"
            [otlp]
            protocol = "smoke-signals"
        "#;
        assert!(toml::from_str::<ObservabilityConfig>(toml_str).is_err());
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
        assert!(cfg.service_name.is_none());
        assert!(cfg.otlp.endpoint.is_none());
        assert!(cfg.otlp.protocol.is_none());
        assert!(cfg.otlp.headers.is_empty());
        assert!(cfg.otlp.traces.enabled.is_none());
        assert!(cfg.otlp.traces.capture_content.is_none());
    }

    // --- protocol helpers ------------------------------------------------

    #[test]
    fn protocol_as_str_round_trip() {
        assert_eq!(OtlpProtocol::Grpc.as_str(), "grpc");
        assert_eq!(OtlpProtocol::HttpProtobuf.as_str(), "http/protobuf");
    }
}
