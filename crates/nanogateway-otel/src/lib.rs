//! OTel GenAI exporter for nanogateway.
//!
//! Public surface (PR 3b of 12 — see `docs/otel-genai-exports.md` §16):
//!
//! - [`Loose<T>`](loose::Loose), [`ParseError`](loose::ParseError), and the
//!   two parser stages [`LooseParseFromBytes`](extractor::LooseParseFromBytes)
//!   and [`IntoGenAi`](extractor::IntoGenAi).
//! - [`LooseExtractor`](extractor::LooseExtractor) — the proxy-facing dispatch
//!   trait, with [`TypedExtractor`](extractor::TypedExtractor) as the v1
//!   built-in adapter.
//! - [`RequestParts`](parts::RequestParts) /
//!   [`ResponseParts`](parts::ResponseParts) — OTel-shaped output.
//! - [`setup_observability`](subscriber::setup_observability) and
//!   [`ObservabilityHandle`](subscriber::ObservabilityHandle) — subscriber
//!   wiring, OTLP export, graceful shutdown.
//!
//! The provider parsers (`parsers::*`) are placeholders in this PR and will
//! be filled in PRs 7, 9, and 10.

pub mod capture_content;
pub mod exporter_wrapper;
pub mod extractor;
pub mod genai_attrs;
pub mod loose;
pub mod middleware;
pub mod parsers;
pub mod parts;
pub mod report;
pub mod span_leak_detector;
pub mod subscriber;
pub mod tee;
#[cfg(feature = "e2e_tests")]
pub mod test_collector;
pub mod tracing_bug;

pub use capture_content::{
    CAPTURE_CONTENT_HEADER, CaptureContentOptOut, INBOUND_HEADER_PREFIX, attach_opt_out,
    is_content_suppressed_in,
};
pub use extractor::{
    IntoGenAi, LooseExtractor, LooseParseFromBytes, LooseParseFromValue, TypedExtractor,
    loose_extract, loose_extract_from_value, with_scope,
};
pub use genai_attrs::{
    UNKNOWN_OPERATION, inject_traceparent, inner_span_name, operation_name_for, provider_name_for,
    unmapped_span_name,
};
pub use loose::{Fallible, Loose, ParseErr, ParseErrorKind, ParseErrorScope, ParseStage};
pub use middleware::{
    HttpTraceState, http_trace_middleware, parse_server_address, parse_server_port,
};
pub use parsers::{
    RequestParser, ResponseParser, has_request_parser, has_response_parser, parse_request_for,
    parse_response_for, request_parser_for, response_parser_for, streaming_response_parser_for,
};
pub use parts::{
    ChatCompletionRequestParts, ChatCompletionResponseParts, EmbeddingsRequestParts,
    EmbeddingsResponseParts, RequestParts, ResponseParts, SamplingParams, TokenUsage,
};
pub use report::{
    ParseSide, TRUNCATED_ATTRIBUTE_SENTINEL, finish_parse_errors, redact_blob_content,
    report_fallible, report_fallible_redact_blobs,
};
pub use span_leak_detector::SpanLeakDetector;
pub use subscriber::{
    DelayedOtelEnable, InFlightOtelOnlySpan, LogFormat, OVERHEAD_HISTOGRAM_NAME,
    ObservabilityError, ObservabilityHandle, setup_observability,
};
pub use tee::{CapturedBody, TeeStream, tee_stream};
pub use tracing_subscriber::layer::Identity;
