//! OTel GenAI parser framework for nanogateway.
//!
//! Public surface:
//!
//! - [`Loose<T>`](loose::Loose), [`ParseErr`](loose::ParseErr), and the two
//!   parser stages [`LooseParseFromBytes`](extractor::LooseParseFromBytes)
//!   and [`IntoGenAi`](extractor::IntoGenAi).
//! - [`LooseExtractor`](extractor::LooseExtractor) — the proxy-facing dispatch
//!   trait, with [`TypedExtractor`](extractor::TypedExtractor) as the v1
//!   built-in adapter.
//! - [`RequestParts`](parts::RequestParts) /
//!   [`ResponseParts`](parts::ResponseParts) — OTel-shaped output.
//! - [`header_opts_out`](capture_content::header_opts_out),
//!   [`attach_opt_out`](capture_content::attach_opt_out),
//!   [`is_content_suppressed_in`](capture_content::is_content_suppressed_in),
//!   and [`strip_internal_headers`](middleware::strip_internal_headers) —
//!   primitives the gateway binary's per-request middleware composes for
//!   the §10.1 capture-content marker + outbound header strip.
//!
//! Subscriber wiring, OTLP export, the overhead-timing layer, and SERVER-span
//! middleware are provided by the upstream
//! [`tensorzero_otel`](https://github.com/tensorzero/tensorzero/tree/main/crates/tensorzero-otel)
//! crate; this crate consumes them rather than reimplementing.

pub mod capture_content;
pub mod extractor;
pub mod genai_attrs;
pub mod loose;
pub mod middleware;
pub mod parsers;
pub mod parts;
pub mod report;
pub mod tee;
#[cfg(feature = "e2e_tests")]
pub mod test_collector;

pub use capture_content::{
    CAPTURE_CONTENT_HEADER, CaptureContentOptOut, INBOUND_HEADER_PREFIX, attach_opt_out,
    header_opts_out, is_content_suppressed_in,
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
    parse_server_address, parse_server_port, strip_internal_headers, synthesize_route,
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
pub use tee::{CapturedBody, TeeStream, tee_stream};
