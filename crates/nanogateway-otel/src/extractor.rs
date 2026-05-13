//! Two-stage parser traits and the [`LooseExtractor`] dispatch seam.
//!
//! The pipeline is:
//!
//! ```text
//!   bytes
//!     |
//!     v  LooseParseFromBytes::loose_parse  -- stage 1 --
//!   typed Rust mirror (Loose<MirrorType>)
//!     |
//!     v  IntoGenAi::into_gen_ai            -- stage 2 --
//!   OTel-shaped Loose<RequestParts | ResponseParts>
//! ```
//!
//! Each provider supplies three mirror types (request, non-streaming response,
//! streaming response) that implement both stages. The blanket
//! [`TypedExtractor`] adapter turns those three impls into a single
//! [`LooseExtractor`] — the seam the proxy actually calls.
//!
//! The [`LooseExtractor`] trait is the forward-compatibility point for §6.8
//! of the design doc: a future Rhai-style scripted extractor would implement
//! this trait directly without going through `TypedExtractor`.
//!
//! Field-level resilience: when a field is wrapped in [`crate::Fallible`],
//! deserialization failures are captured per-field rather than collapsing
//! the whole mirror. The dispatch entry points install a
//! [`crate::ParseErrorScope`] so those captured errors merge into the
//! returned `Loose<T>.errors` alongside any top-level / stage-2 errors.

use crate::loose::{Loose, ParseErr, ParseErrorKind, ParseErrorScope};
use crate::parts::{RequestParts, ResponseParts};
use core::marker::PhantomData;
use serde::de::DeserializeOwned;

// =============================================================================
// Stage 1: bytes -> typed Rust mirror
// =============================================================================

/// Loose-parse from raw bytes into a typed Rust mirror.
///
/// The blanket impl below covers every JSON-shaped mirror (`Default +
/// DeserializeOwned`), so providers don't write a body for this trait — they
/// just declare their wire mirror with the usual serde derives and get the
/// two-pass parse for free.
///
/// The `&ParseErrorScope` argument is evidence that an error-collection scope
/// is active. Implementors don't read it directly; calling
/// [`ParseErr::capture_with_kind`] / [`ParseErr::capture_with_context`] inside
/// `loose_parse` pushes the error into that scope automatically, so impls
/// don't need to thread their own `Vec<Arc<ParseErr>>` through the parse.
pub trait LooseParseFromBytes: Sized {
    fn loose_parse(bytes: &[u8], scope: &ParseErrorScope) -> Self;
}

/// Standard two-pass JSON parse:
///
/// 1. `bytes → serde_json::Value` — failures here are genuine JSON
///    malformation (syntax errors, truncation) and surface as
///    [`ParseErrorKind::InvalidJson`].
/// 2. `Value → Self` — failures here are valid JSON whose shape doesn't
///    match the typed mirror (wrong field type, untagged-enum mismatch) and
///    surface as [`ParseErrorKind::UnexpectedShape`].
///
/// Splitting the passes keeps parse telemetry able to distinguish "client
/// sent garbage" from "schema drifted" — both signals matter to operators
/// for different reasons.
impl<T> LooseParseFromBytes for T
where
    T: Default + DeserializeOwned,
{
    fn loose_parse(bytes: &[u8], _scope: &ParseErrorScope) -> Self {
        let value: serde_json::Value = match serde_json::from_slice(bytes) {
            Ok(v) => v,
            Err(e) => {
                ParseErr::capture_with_context(ParseErrorKind::InvalidJson, e.to_string());
                return Self::default();
            }
        };
        match serde_json::from_value::<Self>(value) {
            Ok(v) => v,
            Err(e) => {
                ParseErr::capture_with_context(ParseErrorKind::UnexpectedShape, e.to_string());
                Self::default()
            }
        }
    }
}

/// Loose-parse from a pre-parsed [`serde_json::Value`] into a typed Rust
/// mirror. Mirrors [`LooseParseFromBytes`] for callers that have already
/// converted the body to a `Value` (e.g. `proxy_handler` parses the request
/// body once for both model extraction and OTel parsing).
///
/// The blanket impl below covers every JSON-shaped mirror, so providers don't
/// write a body for this trait either — request parsers just declare the
/// usual serde derives.
pub trait LooseParseFromValue: Sized {
    fn loose_parse_from_value(value: &serde_json::Value, scope: &ParseErrorScope) -> Self;
}

/// `Value → Self` only — the caller has already validated the JSON syntax, so
/// failures here are exclusively shape mismatches and surface as
/// [`ParseErrorKind::UnexpectedShape`].
impl<T> LooseParseFromValue for T
where
    T: Default + DeserializeOwned,
{
    fn loose_parse_from_value(value: &serde_json::Value, _scope: &ParseErrorScope) -> Self {
        match T::deserialize(value) {
            Ok(v) => v,
            Err(e) => {
                ParseErr::capture_with_context(ParseErrorKind::UnexpectedShape, e.to_string());
                Self::default()
            }
        }
    }
}

// =============================================================================
// Stage 2: typed Rust mirror -> OTel-shaped output
// =============================================================================

/// Lossy mapping into an OTel-shaped output type ([`RequestParts`] /
/// [`ResponseParts`]).
///
/// The `&ParseErrorScope` argument is evidence that an error-collection scope
/// is active; impls don't read it directly. Any `ParseErr`s constructed will
/// be automatically pushed to the scope (via a thread-local)
pub trait IntoGenAi<T> {
    fn into_gen_ai(self, scope: &ParseErrorScope) -> T;
}

// =============================================================================
// LooseExtractor — the proxy-facing dispatch trait
// =============================================================================

/// Single seam the proxy calls per request. v1 implementors are
/// [`TypedExtractor`] specializations; v2 will add a `RhaiExtractor` (see
/// §6.8) without changing this trait.
pub trait LooseExtractor: Send + Sync + 'static {
    /// Parse the request body into [`RequestParts`].
    fn extract_request(&self, bytes: &[u8]) -> Loose<RequestParts>;

    /// Parse a non-streaming response body into [`ResponseParts`].
    fn extract_response(&self, bytes: &[u8]) -> Loose<ResponseParts>;

    /// Parse a buffered streaming-response body (full SSE / event-stream
    /// payload) into [`ResponseParts`]. The aggregator inside the
    /// implementation collapses chunks into a single output message per
    /// generation.
    fn extract_streaming_response(&self, bytes: &[u8]) -> Loose<ResponseParts>;
}

// =============================================================================
// TypedExtractor — the v1 implementor
// =============================================================================

type TypedExtractorMarker<Req, Resp, Stream> = PhantomData<(Req, Resp, Stream)>;

/// Compose stage-1 + stage-2 trait impls on three mirror types into a single
/// [`LooseExtractor`]. The mirror types are never instantiated by the
/// extractor itself; `PhantomData` over the type-parameter tuple keeps the
/// generics tied to the impl without storing any data.
///
/// Used by the dispatch table to register a built-in provider:
/// ```ignore
/// type OpenAIChat = TypedExtractor<
///     OpenAIChatCompletionsRequest,
///     OpenAIChatCompletionsResponse,
///     OpenAIChatCompletionsStream,
/// >;
/// ```
pub struct TypedExtractor<Req, Resp, Stream> {
    _marker: TypedExtractorMarker<Req, Resp, Stream>,
}

impl<Req, Resp, Stream> TypedExtractor<Req, Resp, Stream> {
    pub const fn new() -> Self {
        Self {
            _marker: PhantomData,
        }
    }
}

impl<Req, Resp, Stream> Default for TypedExtractor<Req, Resp, Stream> {
    fn default() -> Self {
        Self::new()
    }
}

impl<Req, Resp, Stream> core::fmt::Debug for TypedExtractor<Req, Resp, Stream> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("TypedExtractor")
    }
}

/// Wrap a parse pipeline in a [`ParseErrorScope`] so per-field
/// [`crate::Fallible`] failures (and any `ParseErr::capture_with_*` call
/// from stage-2 mapping) merge into the returned `Loose<T>.errors`.
///
/// The closure receives the live scope as evidence; pass it down to any
/// stage that needs to call back into scope-aware machinery (e.g.
/// [`LooseParseFromBytes::loose_parse`] or [`IntoGenAi::into_gen_ai`]).
///
/// Public so per-provider modules can reuse the scope-management plumbing
/// for non-standard pipelines (Anthropic's streaming aggregator, etc.).
pub fn with_scope<T>(f: impl FnOnce(&ParseErrorScope) -> T) -> Loose<T> {
    let scope = ParseErrorScope::enter();
    let value = f(&scope);
    let errors = scope.drain();
    Loose { value, errors }
}

/// Run the full bytes → wire mirror → OTel-shaped pipeline inside a
/// [`ParseErrorScope`].
///
/// Equivalent to `with_scope(|s| Wire::loose_parse(bytes, s).into_gen_ai(s))`,
/// but lifts the boilerplate the per-provider `parse_request` /
/// `parse_response` / `parse_streaming_response` entry points would
/// otherwise repeat. The dispatch in [`TypedExtractor`] uses this; so do
/// the convenience entry points each provider module exposes for direct
/// callers.
pub fn loose_extract<Wire, Out>(bytes: &[u8]) -> Loose<Out>
where
    Wire: LooseParseFromBytes + IntoGenAi<Out>,
{
    with_scope(|scope| Wire::loose_parse(bytes, scope).into_gen_ai(scope))
}

/// `Value` variant of [`loose_extract`]. Used by the request-side dispatch
/// where `proxy_handler` has already parsed the body into a `Value`.
pub fn loose_extract_from_value<Wire, Out>(value: &serde_json::Value) -> Loose<Out>
where
    Wire: LooseParseFromValue + IntoGenAi<Out>,
{
    with_scope(|scope| Wire::loose_parse_from_value(value, scope).into_gen_ai(scope))
}

impl<Req, Resp, Stream> LooseExtractor for TypedExtractor<Req, Resp, Stream>
where
    Req: LooseParseFromBytes + IntoGenAi<RequestParts> + Send + Sync + 'static,
    Resp: LooseParseFromBytes + IntoGenAi<ResponseParts> + Send + Sync + 'static,
    Stream: LooseParseFromBytes + IntoGenAi<ResponseParts> + Send + Sync + 'static,
{
    fn extract_request(&self, bytes: &[u8]) -> Loose<RequestParts> {
        loose_extract::<Req, RequestParts>(bytes)
    }

    fn extract_response(&self, bytes: &[u8]) -> Loose<ResponseParts> {
        loose_extract::<Resp, ResponseParts>(bytes)
    }

    fn extract_streaming_response(&self, bytes: &[u8]) -> Loose<ResponseParts> {
        loose_extract::<Stream, ResponseParts>(bytes)
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loose::{Fallible, ParseErr, ParseErrorKind};
    use std::sync::Arc;

    // Synthetic mirror types so we can exercise the TypedExtractor blanket
    // without depending on a real parser.

    #[derive(Debug, Default)]
    struct DummyReq;
    #[derive(Debug, Default)]
    struct DummyResp;
    #[derive(Debug, Default)]
    struct DummyStream;

    impl LooseParseFromBytes for DummyReq {
        fn loose_parse(bytes: &[u8], _scope: &ParseErrorScope) -> Self {
            if bytes.is_empty() {
                ParseErr::capture_with_kind(ParseErrorKind::InvalidJson);
            }
            Self
        }
    }
    impl IntoGenAi<RequestParts> for DummyReq {
        fn into_gen_ai(self, _scope: &ParseErrorScope) -> RequestParts {
            RequestParts::chat_completion(crate::parts::ChatCompletionRequestParts {
                model: Some(Fallible::Ok("dummy-1".into())),
                ..Default::default()
            })
        }
    }

    impl LooseParseFromBytes for DummyResp {
        fn loose_parse(_bytes: &[u8], _scope: &ParseErrorScope) -> Self {
            Self
        }
    }
    impl IntoGenAi<ResponseParts> for DummyResp {
        fn into_gen_ai(self, _scope: &ParseErrorScope) -> ResponseParts {
            ResponseParts::chat_completion(crate::parts::ChatCompletionResponseParts {
                response_id: Some(Fallible::Ok("resp_1".into())),
                ..Default::default()
            })
        }
    }

    impl LooseParseFromBytes for DummyStream {
        fn loose_parse(_bytes: &[u8], _scope: &ParseErrorScope) -> Self {
            Self
        }
    }
    impl IntoGenAi<ResponseParts> for DummyStream {
        fn into_gen_ai(self, _scope: &ParseErrorScope) -> ResponseParts {
            ParseErr::capture_with_kind(ParseErrorKind::StreamingAggregationFailed);
            ResponseParts::chat_completion(crate::parts::ChatCompletionResponseParts {
                response_id: Some(Fallible::Ok("stream_1".into())),
                ..Default::default()
            })
        }
    }

    type DummyExtractor = TypedExtractor<DummyReq, DummyResp, DummyStream>;

    #[test]
    fn typed_extractor_request_happy_path() {
        let ext = DummyExtractor::new();
        let out = ext.extract_request(b"non-empty");
        assert!(out.is_ok());
        assert_eq!(
            out.value
                .model()
                .as_ref()
                .and_then(Fallible::as_ok)
                .map(String::as_str),
            Some("dummy-1")
        );
    }

    #[test]
    fn typed_extractor_request_propagates_stage_one_errors() {
        let ext = DummyExtractor::new();
        let out = ext.extract_request(b"");
        assert_eq!(
            out.value
                .model()
                .as_ref()
                .and_then(Fallible::as_ok)
                .map(String::as_str),
            Some("dummy-1")
        );
        assert_eq!(out.errors.len(), 1);
        assert_eq!(out.errors[0].kind, ParseErrorKind::InvalidJson);
    }

    #[test]
    fn typed_extractor_response_happy_path() {
        let ext = DummyExtractor::new();
        let out = ext.extract_response(b"any");
        assert!(out.is_ok());
        let chat = out
            .value
            .as_chat_completion()
            .expect("chat completion variant");
        assert_eq!(
            chat.response_id
                .as_ref()
                .and_then(Fallible::as_ok)
                .map(String::as_str),
            Some("resp_1")
        );
    }

    #[test]
    fn typed_extractor_streaming_carries_aggregation_error() {
        let ext = DummyExtractor::new();
        let out = ext.extract_streaming_response(b"any");
        let chat = out
            .value
            .as_chat_completion()
            .expect("chat completion variant");
        assert_eq!(
            chat.response_id
                .as_ref()
                .and_then(Fallible::as_ok)
                .map(String::as_str),
            Some("stream_1")
        );
        assert_eq!(out.errors.len(), 1);
        assert_eq!(
            out.errors[0].kind,
            ParseErrorKind::StreamingAggregationFailed
        );
    }

    #[test]
    fn dyn_loose_extractor_object_safe() {
        let ext: Arc<dyn LooseExtractor> = Arc::new(DummyExtractor::new());
        let out = ext.extract_response(b"x");
        assert!(out.is_ok());
    }
}
