//! OTel attribute names referenced by GenAI semconv.
//!
//! All attribute strings used by the gateway live here so the wire contract is
//! visible in one place. Constants are grouped by where they appear in the
//! spec; nanogateway-internal attributes live under [`nanogateway`].

// =============================================================================
// gen_ai.* — from the GenAI semconv registry
// =============================================================================

pub const GEN_AI_OPERATION_NAME: &str = "gen_ai.operation.name";
pub const GEN_AI_PROVIDER_NAME: &str = "gen_ai.provider.name";
pub const GEN_AI_CONVERSATION_ID: &str = "gen_ai.conversation.id";
pub const GEN_AI_OUTPUT_TYPE: &str = "gen_ai.output.type";

// Request parameters
pub const GEN_AI_REQUEST_MODEL: &str = "gen_ai.request.model";
pub const GEN_AI_REQUEST_STREAM: &str = "gen_ai.request.stream";
pub const GEN_AI_REQUEST_SEED: &str = "gen_ai.request.seed";
pub const GEN_AI_REQUEST_CHOICE_COUNT: &str = "gen_ai.request.choice.count";
pub const GEN_AI_REQUEST_TEMPERATURE: &str = "gen_ai.request.temperature";
pub const GEN_AI_REQUEST_TOP_P: &str = "gen_ai.request.top_p";
pub const GEN_AI_REQUEST_TOP_K: &str = "gen_ai.request.top_k";
pub const GEN_AI_REQUEST_MAX_TOKENS: &str = "gen_ai.request.max_tokens";
pub const GEN_AI_REQUEST_FREQUENCY_PENALTY: &str = "gen_ai.request.frequency_penalty";
pub const GEN_AI_REQUEST_PRESENCE_PENALTY: &str = "gen_ai.request.presence_penalty";
pub const GEN_AI_REQUEST_STOP_SEQUENCES: &str = "gen_ai.request.stop_sequences";

// Response
pub const GEN_AI_RESPONSE_ID: &str = "gen_ai.response.id";
pub const GEN_AI_RESPONSE_MODEL: &str = "gen_ai.response.model";
pub const GEN_AI_RESPONSE_FINISH_REASONS: &str = "gen_ai.response.finish_reasons";
pub const GEN_AI_RESPONSE_TIME_TO_FIRST_CHUNK: &str = "gen_ai.response.time_to_first_chunk";

// Token usage
pub const GEN_AI_USAGE_INPUT_TOKENS: &str = "gen_ai.usage.input_tokens";
pub const GEN_AI_USAGE_OUTPUT_TOKENS: &str = "gen_ai.usage.output_tokens";
pub const GEN_AI_USAGE_CACHE_CREATION_INPUT_TOKENS: &str =
    "gen_ai.usage.cache_creation.input_tokens";
pub const GEN_AI_USAGE_CACHE_READ_INPUT_TOKENS: &str = "gen_ai.usage.cache_read.input_tokens";

// Content (Opt-In per spec)
pub const GEN_AI_INPUT_MESSAGES: &str = "gen_ai.input.messages";
pub const GEN_AI_OUTPUT_MESSAGES: &str = "gen_ai.output.messages";
pub const GEN_AI_SYSTEM_INSTRUCTIONS: &str = "gen_ai.system_instructions";
pub const GEN_AI_TOOL_DEFINITIONS: &str = "gen_ai.tool.definitions";

// Token-type dimension (for the token-usage histogram metric, deferred to v2)
pub const GEN_AI_TOKEN_TYPE: &str = "gen_ai.token.type";

// =============================================================================
// Cross-spec attributes used by GenAI spans
// =============================================================================

pub const ERROR_TYPE: &str = "error.type";
pub const SERVER_ADDRESS: &str = "server.address";
pub const SERVER_PORT: &str = "server.port";

// =============================================================================
// nanogateway-specific attributes
// =============================================================================

/// Sub-namespace for attributes nanogateway emits beyond what semconv defines.
pub mod nanogateway {
    /// Request-side parse status. `"failed"` when the loose parser
    /// succeeded on no fields, `"partial"` when it succeeded on some.
    pub const REQUEST_PARSE_STATUS: &str = "nanogateway.otel.request_parse_status";

    /// Array of request-side error-kind discriminants — bounded
    /// cardinality enum names paired with [`REQUEST_PARSE_STATUS`].
    pub const REQUEST_PARSE_ERROR_KIND: &str = "nanogateway.otel.request_parse_error_kind";

    /// JSON-encoded array of `{kind, field, message}` objects, one per
    /// request-side parse failure. Unbounded-cardinality detail companion
    /// to [`REQUEST_PARSE_ERROR_KIND`]; never used as a metric dimension.
    pub const REQUEST_PARSE_ERRORS: &str = "nanogateway.otel.request_parse_errors";

    /// Response-side parse status. Same `"failed"` / `"partial"` values
    /// as [`REQUEST_PARSE_STATUS`]; held in a distinct field so the
    /// async response parse can't overwrite request-side parse signals.
    pub const RESPONSE_PARSE_STATUS: &str = "nanogateway.otel.response_parse_status";

    /// Array of response-side error-kind discriminants — bounded
    /// cardinality enum names paired with [`RESPONSE_PARSE_STATUS`].
    pub const RESPONSE_PARSE_ERROR_KIND: &str = "nanogateway.otel.response_parse_error_kind";

    /// JSON-encoded array of `{kind, field, message}` objects, one per
    /// response-side parse failure. Unbounded-cardinality detail companion
    /// to [`RESPONSE_PARSE_ERROR_KIND`]; never used as a metric dimension.
    pub const RESPONSE_PARSE_ERRORS: &str = "nanogateway.otel.response_parse_errors";

    /// Set to `true` when the response body exceeded the configured cap and
    /// content attributes were not recorded.
    pub const BODY_DROPPED: &str = "nanogateway.otel.body_dropped";

    /// Set to `true` when the request body exceeded the configured cap.
    pub const REQUEST_BODY_DROPPED: &str = "nanogateway.otel.request_body_dropped";

    /// Set to `true` when the client disconnected before the upstream stream
    /// finished. The span is still emitted with whatever was captured.
    pub const CLIENT_DISCONNECTED: &str = "nanogateway.otel.client_disconnected";

    /// Set to `true` when the caller sent
    /// `nanogateway-otel-capture-content: false` and content attributes were
    /// suppressed for this request only.
    pub const CONTENT_SUPPRESSED: &str = "nanogateway.otel.content_suppressed";
}
