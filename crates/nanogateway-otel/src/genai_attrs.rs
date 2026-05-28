//! Helpers for mapping `nanogateway-config` types into the OTel GenAI
//! semantic conventions consumed by the inner CLIENT span (§8.2, §10).
//!
//! Three concerns:
//!
//! 1. [`provider_name_for`] — derive the spec-blessed `gen_ai.provider.name`
//!    enum value from the TOML provider key, with an optional explicit
//!    override (`[providers.X] otel_provider_name = "..."`) that takes
//!    precedence so user-defined providers can opt into spec-compliant
//!    tagging.
//! 2. [`operation_name_for`] — derive `gen_ai.operation.name` from the
//!    matched [`SpecialRoute`]. Independent of provider name (Google's
//!    OpenAI-compat route under `[providers.google_ai_studio]` still has
//!    `operation.name = "chat"`).
//! 3. [`inject_traceparent`] — write the current OTel span's trace context
//!    into outbound HTTP headers via [`TraceContextPropagator`]. Completes
//!    the propagation chain that started with the inbound extraction in
//!    [`crate::middleware::http_trace_middleware`].

use nanogateway_config::SpecialRoute;
use opentelemetry::propagation::{Injector, TextMapPropagator};
use opentelemetry_sdk::propagation::TraceContextPropagator;
use tracing::Span;
use tracing_opentelemetry::OpenTelemetrySpanExt;

// =============================================================================
// gen_ai.provider.name
// =============================================================================

/// Returns the spec-blessed `gen_ai.provider.name` for a provider.
///
/// Resolution order:
///
/// 1. Explicit `[providers.X] otel_provider_name = "..."` override, if set.
///    Lets user-defined providers opt into spec-compliant tagging (e.g. an
///    OpenAI-compatible proxy under `[providers.my_openai_proxy]` declaring
///    `otel_provider_name = "openai"`). The config layer rejects empty
///    strings at load time, so `Some("")` cannot reach this function.
/// 2. Built-in mapping (per design doc §10):
///
///    | TOML key | `gen_ai.provider.name` |
///    |---|---|
///    | `openai` | `openai` |
///    | `anthropic` | `anthropic` |
///    | `google_ai_studio` | `gcp.gemini` |
///    | `gcp_vertex` | `gcp.vertex_ai` |
///    | `aws_bedrock` | `aws.bedrock` |
///    | `azure_openai` | `azure.ai.openai` |
///    | `azure_oss` | `azure.ai.inference` |
///    | `azure_anthropic` | `azure.ai.inference` |
///    | `mistral` | `mistral_ai` |
///
/// 3. The TOML key itself.
pub fn provider_name_for<'a>(toml_key: &'a str, override_value: Option<&'a str>) -> &'a str {
    if let Some(o) = override_value {
        return o;
    }
    match toml_key {
        "openai" => "openai",
        "anthropic" => "anthropic",
        "azure_oss" => "azure.ai.inference",
        // Anthropic Claude on Microsoft Foundry surfaces under the
        // partner-models program (deployed alongside Llama / Mistral /
        // Phi etc.); the OpenTelemetry GenAI semconv groups the whole
        // Foundry catalog under `azure.ai.inference` — `azure.ai.openai`
        // is reserved for Azure OpenAI Service specifically. Downstream
        // consumers differentiate Anthropic-via-Foundry from
        // OSS-via-Foundry through `gen_ai.request.model`.
        "azure_anthropic" => "azure.ai.inference",
        "google_ai_studio" => "gcp.gemini",
        "gcp_vertex" => "gcp.vertex_ai",
        "aws_bedrock" => "aws.bedrock",
        "azure_openai" => "azure.ai.openai",
        "mistral" => "mistral_ai",
        other => other,
    }
}

// =============================================================================
// gen_ai.operation.name
// =============================================================================

/// `gen_ai.operation.name` value for an unmapped route — i.e. when no
/// [`SpecialRoute`] matched the request path.
pub const UNKNOWN_OPERATION: &str = "unknown";

/// Returns the spec-blessed `gen_ai.operation.name` for a matched
/// [`SpecialRoute`].
///
/// Per §10:
///
/// | `SpecialRoute` | `gen_ai.operation.name` |
/// |---|---|
/// | `OpenaiV1ChatCompletions` | `chat` |
/// | `OpenaiV1Responses` | `chat` (closest predefined value) |
/// | `OpenaiV1Embeddings` | `embeddings` |
/// | `AnthropicV1Messages` | `chat` |
/// | `AwsBedrockConverse{,Stream}` | `chat` |
/// | `AwsBedrockInvokeModel{,WithResponseStream}` | `chat` |
/// | `GoogleV1betaModels{,Stream}GenerateContent` | `generate_content` |
/// | `GcpVertexV1Models{,Stream}GenerateContent` | `generate_content` |
pub fn operation_name_for(route: &SpecialRoute) -> &'static str {
    match route {
        SpecialRoute::OpenaiV1Embeddings { .. } => "embeddings",
        SpecialRoute::OpenaiV1ChatCompletions { .. }
        | SpecialRoute::OpenaiV1Responses { .. }
        | SpecialRoute::AnthropicV1Messages { .. }
        | SpecialRoute::AwsBedrockConverse { .. }
        | SpecialRoute::AwsBedrockConverseStream { .. }
        | SpecialRoute::AwsBedrockInvokeModel { .. }
        | SpecialRoute::AwsBedrockInvokeModelWithResponseStream { .. } => "chat",
        SpecialRoute::GoogleV1betaModelsGenerateContent { .. }
        | SpecialRoute::GoogleV1betaModelsStreamGenerateContent { .. }
        | SpecialRoute::GcpVertexV1ModelsGenerateContent { .. }
        | SpecialRoute::GcpVertexV1ModelsStreamGenerateContent { .. } => "generate_content",
    }
}

// =============================================================================
// Inner-span name (§8.2)
// =============================================================================

/// Compose the inner CLIENT span's name per §8.2:
/// - Mapped + model known: `{operation} {model}`
/// - Mapped + model unknown (e.g. body-based route, parser not yet shipped): `{operation}`
/// - Unmapped: handled by the caller via the §12 templated-path form
pub fn inner_span_name(operation: &str, model: Option<&str>) -> String {
    match model {
        Some(m) if !m.is_empty() => format!("{operation} {m}"),
        _ => operation.to_owned(),
    }
}

/// Compose the inner CLIENT span's name on the unmapped path (§12). Replaces
/// the SpecialRoute regex's captures with `*`; if no SpecialRoute matched,
/// collapses to `{METHOD} /{provider}` (same as the outer span — the kind +
/// parent disambiguate them).
///
/// PR 5 ships the no-match case only; v2 / when other-provider parsers
/// arrive (PR 10+) the templated form will plug in here.
pub fn unmapped_span_name(method: &str, provider: &str) -> String {
    format!("{method} /{provider}")
}

// =============================================================================
// Outbound traceparent injection (§9)
// =============================================================================

/// Inject the given span's OTel context — `traceparent` / `tracestate` — into
/// outbound HTTP headers. Lets nanogateway forward its own CLIENT span as the
/// parent context for the upstream call. When OTel is disabled the
/// propagator is unregistered and this call is a no-op.
///
/// Accepts a `tracing::Span` rather than an `opentelemetry::Context` so
/// callers don't need to depend on `tracing-opentelemetry`.
pub fn inject_traceparent(span: &Span, headers: &mut http::HeaderMap) {
    let cx = span.context();
    let propagator = TraceContextPropagator::new();
    propagator.inject_context(&cx, &mut HeaderInjector(headers));
}

/// Adapter that lets [`TextMapPropagator::inject_context`] write into an
/// `http::HeaderMap`. Inverse of [`crate::middleware`]'s `HeaderExtractor`.
struct HeaderInjector<'a>(&'a mut http::HeaderMap);

impl Injector for HeaderInjector<'_> {
    fn set(&mut self, key: &str, value: String) {
        match http::HeaderName::try_from(key) {
            Ok(name) => match http::HeaderValue::try_from(value) {
                Ok(val) => {
                    self.0.insert(name, val);
                }
                Err(_) => {
                    // Drop silently: an OTel propagator producing
                    // non-ASCII header values is a contract violation but
                    // not worth blocking inference over.
                }
            },
            Err(_) => {
                // Drop silently for the same reason.
            }
        }
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use nanogateway_config::{LiteralOrRegex, Route};

    fn route(literal: &str) -> Route {
        Route::path_only(LiteralOrRegex::Literal(literal.into()))
    }

    // --- provider_name_for ---------------------------------------------------

    #[test]
    fn provider_name_for_builtins() {
        assert_eq!(provider_name_for("openai", None), "openai");
        assert_eq!(provider_name_for("anthropic", None), "anthropic");
        assert_eq!(provider_name_for("google_ai_studio", None), "gcp.gemini");
        assert_eq!(provider_name_for("gcp_vertex", None), "gcp.vertex_ai");
        assert_eq!(provider_name_for("aws_bedrock", None), "aws.bedrock");
        assert_eq!(provider_name_for("azure_openai", None), "azure.ai.openai");
        assert_eq!(provider_name_for("azure_oss", None), "azure.ai.inference");
        assert_eq!(
            provider_name_for("azure_anthropic", None),
            "azure.ai.inference"
        );
        assert_eq!(provider_name_for("mistral", None), "mistral_ai");
    }

    #[test]
    fn provider_name_for_unknown_falls_through() {
        assert_eq!(provider_name_for("my_proxy", None), "my_proxy");
        assert_eq!(provider_name_for("", None), "");
    }

    #[test]
    fn provider_name_for_override_takes_precedence_over_builtin() {
        // User reroutes the built-in `openai` name (unusual but legal).
        assert_eq!(
            provider_name_for("openai", Some("openai_alias")),
            "openai_alias",
        );
    }

    #[test]
    fn provider_name_for_override_lifts_user_provider_to_builtin() {
        // The motivating case: an OpenAI-compatible proxy under a custom
        // TOML key opts into spec-blessed tagging.
        assert_eq!(
            provider_name_for("my_openai_proxy", Some("openai")),
            "openai",
        );
    }

    // --- operation_name_for --------------------------------------------------

    #[test]
    fn operation_name_for_chat_routes() {
        for sr in [
            SpecialRoute::OpenaiV1ChatCompletions {
                name: None,
                route: route("/v1/chat/completions"),
                credentials: None,
                region_capture_group: None,
            },
            SpecialRoute::OpenaiV1Responses {
                name: None,
                route: route("/v1/responses"),
                credentials: None,
                region_capture_group: None,
            },
            SpecialRoute::AnthropicV1Messages {
                name: None,
                route: route("/v1/messages"),
                credentials: None,
                region_capture_group: None,
            },
            SpecialRoute::AwsBedrockConverse {
                name: None,
                route: route("/converse"),
                credentials: None,
                region_capture_group: None,
            },
            SpecialRoute::AwsBedrockConverseStream {
                name: None,
                route: route("/converse-stream"),
                credentials: None,
                region_capture_group: None,
            },
            SpecialRoute::AwsBedrockInvokeModel {
                name: None,
                route: route("/invoke"),
                credentials: None,
                region_capture_group: None,
            },
            SpecialRoute::AwsBedrockInvokeModelWithResponseStream {
                name: None,
                route: route("/invoke-with-response-stream"),
                credentials: None,
                region_capture_group: None,
            },
        ] {
            assert_eq!(operation_name_for(&sr), "chat", "wrong op for {sr:?}");
        }
    }

    #[test]
    fn operation_name_for_generate_content_routes() {
        for sr in [
            SpecialRoute::GoogleV1betaModelsGenerateContent {
                name: None,
                route: route("/x"),
                credentials: None,
                region_capture_group: None,
            },
            SpecialRoute::GoogleV1betaModelsStreamGenerateContent {
                name: None,
                route: route("/x"),
                credentials: None,
                region_capture_group: None,
            },
            SpecialRoute::GcpVertexV1ModelsGenerateContent {
                name: None,
                route: route("/x"),
                credentials: None,
                region_capture_group: None,
            },
            SpecialRoute::GcpVertexV1ModelsStreamGenerateContent {
                name: None,
                route: route("/x"),
                credentials: None,
                region_capture_group: None,
            },
        ] {
            assert_eq!(
                operation_name_for(&sr),
                "generate_content",
                "wrong op for {sr:?}"
            );
        }
    }

    #[test]
    fn operation_name_for_embeddings_route() {
        let sr = SpecialRoute::OpenaiV1Embeddings {
            name: None,
            route: route("/v1/embeddings"),
            credentials: None,
            region_capture_group: None,
        };
        assert_eq!(operation_name_for(&sr), "embeddings");
    }

    // --- inner_span_name -----------------------------------------------------

    #[test]
    fn inner_span_name_with_model() {
        assert_eq!(
            inner_span_name("chat", Some("gpt-4o-2024-08-06")),
            "chat gpt-4o-2024-08-06"
        );
    }

    #[test]
    fn inner_span_name_without_model() {
        assert_eq!(inner_span_name("chat", None), "chat");
        assert_eq!(inner_span_name("chat", Some("")), "chat");
    }

    #[test]
    fn unmapped_span_name_examples() {
        assert_eq!(unmapped_span_name("POST", "openai"), "POST /openai");
        assert_eq!(unmapped_span_name("GET", "anthropic"), "GET /anthropic");
    }

    // --- inject_traceparent --------------------------------------------------

    #[test]
    fn inject_traceparent_no_subscriber_is_noop() {
        // Without an OTel-enabled subscriber, `Span::context()` returns an
        // empty Context, so the propagator has nothing to inject; headers
        // stay empty.
        let mut headers = http::HeaderMap::new();
        let span = tracing::Span::none();
        inject_traceparent(&span, &mut headers);
        assert!(
            !headers.contains_key("traceparent"),
            "expected no traceparent on empty span"
        );
    }
}
