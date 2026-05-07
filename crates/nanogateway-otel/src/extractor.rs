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

use crate::loose::{Loose, ParseError, ParseErrorKind};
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
/// Implementors MUST always return a `Loose<Self>` — there is no `Result<>` in
/// the pipeline.
pub trait LooseParseFromBytes: Sized {
    fn loose_parse(bytes: &[u8]) -> Loose<Self>;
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
    fn loose_parse(bytes: &[u8]) -> Loose<Self> {
        let value: serde_json::Value = match serde_json::from_slice(bytes) {
            Ok(v) => v,
            Err(e) => {
                return Loose::empty_with_error(ParseError::with_context(
                    ParseErrorKind::InvalidJson,
                    e.to_string(),
                ));
            }
        };
        match serde_json::from_value::<Self>(value) {
            Ok(v) => Loose::ok(v),
            Err(e) => Loose::empty_with_error(ParseError::with_context(
                ParseErrorKind::UnexpectedShape { field: None },
                e.to_string(),
            )),
        }
    }
}

// =============================================================================
// Stage 2: typed Rust mirror -> OTel-shaped output
// =============================================================================

/// Lossy mapping into an OTel-shaped output type ([`RequestParts`] /
/// [`ResponseParts`]).
///
/// Implementors MUST always return a `Loose<T>` — failures (unknown finish
/// reasons, malformed tool-call arguments, etc.) accumulate in the side-data
/// without preventing the rest of the mapping from succeeding.
pub trait IntoGenAi<T> {
    fn into_gen_ai(self) -> Loose<T>;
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

impl<Req, Resp, Stream> LooseExtractor for TypedExtractor<Req, Resp, Stream>
where
    Req: LooseParseFromBytes + IntoGenAi<RequestParts> + Send + Sync + 'static,
    Resp: LooseParseFromBytes + IntoGenAi<ResponseParts> + Send + Sync + 'static,
    Stream: LooseParseFromBytes + IntoGenAi<ResponseParts> + Send + Sync + 'static,
{
    fn extract_request(&self, bytes: &[u8]) -> Loose<RequestParts> {
        Req::loose_parse(bytes).and_then(IntoGenAi::into_gen_ai)
    }

    fn extract_response(&self, bytes: &[u8]) -> Loose<ResponseParts> {
        Resp::loose_parse(bytes).and_then(IntoGenAi::into_gen_ai)
    }

    fn extract_streaming_response(&self, bytes: &[u8]) -> Loose<ResponseParts> {
        Stream::loose_parse(bytes).and_then(IntoGenAi::into_gen_ai)
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fallible::{Fallible, OptFallibleExt};
    use crate::loose::{ParseError, ParseErrorKind};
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
        fn loose_parse(bytes: &[u8]) -> Loose<Self> {
            if bytes.is_empty() {
                Loose::empty_with_error(ParseError::kind(ParseErrorKind::InvalidJson))
            } else {
                Loose::ok(Self)
            }
        }
    }
    impl IntoGenAi<RequestParts> for DummyReq {
        fn into_gen_ai(self) -> Loose<RequestParts> {
            Loose::ok(RequestParts {
                model: Some(Fallible::Ok("dummy-1".into())),
                ..RequestParts::default()
            })
        }
    }

    impl LooseParseFromBytes for DummyResp {
        fn loose_parse(_bytes: &[u8]) -> Loose<Self> {
            Loose::ok(Self)
        }
    }
    impl IntoGenAi<ResponseParts> for DummyResp {
        fn into_gen_ai(self) -> Loose<ResponseParts> {
            Loose::ok(ResponseParts {
                response_id: Some(Fallible::Ok("resp_1".into())),
                ..ResponseParts::default()
            })
        }
    }

    impl LooseParseFromBytes for DummyStream {
        fn loose_parse(_bytes: &[u8]) -> Loose<Self> {
            Loose::ok(Self)
        }
    }
    impl IntoGenAi<ResponseParts> for DummyStream {
        fn into_gen_ai(self) -> Loose<ResponseParts> {
            Loose::with_error(
                ResponseParts {
                    response_id: Some(Fallible::Ok("stream_1".into())),
                    ..ResponseParts::default()
                },
                ParseError::kind(ParseErrorKind::StreamingAggregationFailed),
            )
        }
    }

    type DummyExtractor = TypedExtractor<DummyReq, DummyResp, DummyStream>;

    #[test]
    fn typed_extractor_request_happy_path() {
        let ext = DummyExtractor::new();
        let out = ext.extract_request(b"non-empty");
        assert!(out.is_ok());
        assert_eq!(
            out.value.model.as_ok_value().map(String::as_str),
            Some("dummy-1")
        );
    }

    #[test]
    fn typed_extractor_request_propagates_stage_one_errors() {
        let ext = DummyExtractor::new();
        let out = ext.extract_request(b"");
        // Stage 1 produced an InvalidJson error; stage 2 still ran on the
        // default value and left model = None (because DummyReq's mapping
        // always sets it, but DummyReq::default()'s mapping does too — so
        // confirm errors are preserved AND value was overwritten).
        assert_eq!(
            out.value.model.as_ok_value().map(String::as_str),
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
        assert_eq!(
            out.value.response_id.as_ok_value().map(String::as_str),
            Some("resp_1")
        );
    }

    #[test]
    fn typed_extractor_streaming_carries_aggregation_error() {
        let ext = DummyExtractor::new();
        let out = ext.extract_streaming_response(b"any");
        assert_eq!(
            out.value.response_id.as_ok_value().map(String::as_str),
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
        // Confirm LooseExtractor is dyn-compatible — required for the future
        // dispatch table `HashMap<RouteKey, Arc<dyn LooseExtractor>>` in §6.4.
        let ext: Arc<dyn LooseExtractor> = Arc::new(DummyExtractor::new());
        let out = ext.extract_response(b"x");
        assert!(out.is_ok());
    }
}
