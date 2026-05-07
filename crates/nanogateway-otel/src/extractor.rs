//! Two-stage parsing pipeline and the [`LooseExtractor`] dispatch seam.
//!
//! The pipeline is:
//!
//! ```text
//!   bytes
//!     |
//!     v  loose_parse                -- stage 1 --
//!   typed Rust mirror (Loose<MirrorType>)
//!     |
//!     v  IntoGenAi::into_gen_ai               -- stage 2 --
//!   OTel-shaped Loose<RequestParts | ResponseParts>
//! ```
//!
//! Each provider supplies free-function parsers for request, non-streaming
//! response, and streaming response. [`TypedExtractor`] holds three function
//! pointers and exposes them through the [`LooseExtractor`] trait — the seam
//! the proxy actually calls.
//!
//! The [`LooseExtractor`] trait is the forward-compatibility point for §6.8
//! of the design doc: a future Rhai-style scripted extractor would implement
//! this trait directly without going through `TypedExtractor`.

use crate::loose::{Loose, ParseError, ParseErrorKind};
use crate::parsers::shared::Context;
use crate::parts::{RequestParts, ResponseParts};
use serde::de::DeserializeOwned;

// =============================================================================
// Stage 1: bytes -> typed Rust mirror
// =============================================================================

/// Two-pass JSON parse with top-level field-path tracking:
///
/// 1. `bytes → serde_json::Value` — failures here are genuine JSON
///    malformation (syntax errors, truncation) and surface as
///    [`ParseErrorKind::InvalidJson`].
/// 2. `Value → Self` via [`serde_path_to_error`] — failures surface as
///    [`ParseErrorKind::UnexpectedShape`] with the JSON path of the
///    offending field in the error context.
///
/// Note: [`Fallible`](crate::parsers::shared::Fallible) wraps each
/// individual struct field, swallowing per-field deserialization errors so
/// stage 1 can still produce a typed mirror. Errors that came through
/// `Fallible` therefore *don't* carry a path here — the path is recovered
/// later in stage 2 by [`IntoGenAi`] impls walking the typed mirror with a
/// [`Context`] that records each field/index as it descends.
///
/// Splitting the passes keeps parse telemetry able to distinguish "client
/// sent garbage" from "schema drifted" — both signals matter to operators
/// for different reasons.
pub fn loose_parse<T>(bytes: &[u8]) -> Loose<T>
where
    T: Default + DeserializeOwned,
{
    let value: serde_json::Value = match serde_json::from_slice(bytes) {
        Ok(v) => v,
        Err(e) => {
            return Loose::empty_with_error(ParseError::with_context(
                ParseErrorKind::InvalidJson,
                e.to_string(),
            ));
        }
    };
    match serde_path_to_error::deserialize::<_, T>(&value) {
        Ok(v) => Loose::ok(v),
        Err(e) => {
            let path = e.path().to_string();
            let inner = e.into_inner();
            let context = if path.is_empty() || path == "." {
                inner.to_string()
            } else {
                format!("{path}: {inner}")
            };
            Loose::empty_with_error(ParseError::with_context(
                ParseErrorKind::UnexpectedShape,
                context,
            ))
        }
    }
}

// =============================================================================
// Stage 2: typed Rust mirror -> OTel-shaped output
// =============================================================================

/// Lossy mapping into an OTel-shaped output type ([`RequestParts`] /
/// [`ResponseParts`]) — or, for nested mirror types like `OpenAIMessage`,
/// a sub-shape used by the parent.
///
/// The `ctx: &Context` argument carries the JSON path the implementor is
/// currently inside (so any error pushed via [`Context::error`] gets the
/// right `messages[0].tool_calls[2].id`-style prefix). When the implementor
/// recurses into a sub-shape, it constructs a fresh child context via
/// [`Context::with_field`] / [`Context::with_index`] and passes that to
/// the recursive call:
///
/// ```ignore
/// let messages_ctx = ctx.with_field("messages");
/// for (i, msg) in raw.into_iter().enumerate() {
///     msg.into_gen_ai(&messages_ctx.with_index(i), errors);
/// }
/// ```
///
/// Errors flow through `errors: &mut Vec<ParseError>` (separate from
/// `Context`) so the value-semantics of `with_field`/`with_index` don't
/// fork the error sink. Implementors should never fail — the contract is
/// "always produce a `T`" so the rest of the pipeline can still run on a
/// stand-in value.
pub trait IntoGenAi<T> {
    fn into_gen_ai(self, ctx: &Context, errors: &mut Vec<ParseError>) -> T;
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

/// Bundle three free-function parsers into a single [`LooseExtractor`].
///
/// Used by the dispatch table to register a built-in provider:
/// ```ignore
/// const OPENAI_CHAT: TypedExtractor = TypedExtractor::new(
///     openai_chat::parse_request,
///     openai_chat::parse_response,
///     openai_chat::parse_streaming_response,
/// );
/// ```
pub struct TypedExtractor {
    request: fn(&[u8]) -> Loose<RequestParts>,
    response: fn(&[u8]) -> Loose<ResponseParts>,
    streaming_response: fn(&[u8]) -> Loose<ResponseParts>,
}

impl TypedExtractor {
    pub const fn new(
        request: fn(&[u8]) -> Loose<RequestParts>,
        response: fn(&[u8]) -> Loose<ResponseParts>,
        streaming_response: fn(&[u8]) -> Loose<ResponseParts>,
    ) -> Self {
        Self {
            request,
            response,
            streaming_response,
        }
    }
}

impl core::fmt::Debug for TypedExtractor {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("TypedExtractor")
    }
}

impl LooseExtractor for TypedExtractor {
    fn extract_request(&self, bytes: &[u8]) -> Loose<RequestParts> {
        (self.request)(bytes)
    }

    fn extract_response(&self, bytes: &[u8]) -> Loose<ResponseParts> {
        (self.response)(bytes)
    }

    fn extract_streaming_response(&self, bytes: &[u8]) -> Loose<ResponseParts> {
        (self.streaming_response)(bytes)
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loose::{ParseError, ParseErrorKind};
    use std::sync::Arc;

    // Synthetic parser functions so we can exercise the TypedExtractor
    // wiring without depending on a real provider.

    fn dummy_request(bytes: &[u8]) -> Loose<RequestParts> {
        if bytes.is_empty() {
            return Loose::with_error(
                RequestParts {
                    model: Some("dummy-1".into()),
                    ..RequestParts::default()
                },
                ParseError::kind(ParseErrorKind::InvalidJson),
            );
        }
        Loose::ok(RequestParts {
            model: Some("dummy-1".into()),
            ..RequestParts::default()
        })
    }

    fn dummy_response(_bytes: &[u8]) -> Loose<ResponseParts> {
        Loose::ok(ResponseParts {
            response_id: Some("resp_1".into()),
            ..ResponseParts::default()
        })
    }

    fn dummy_streaming_response(_bytes: &[u8]) -> Loose<ResponseParts> {
        Loose::with_error(
            ResponseParts {
                response_id: Some("stream_1".into()),
                ..ResponseParts::default()
            },
            ParseError::kind(ParseErrorKind::StreamingAggregationFailed),
        )
    }

    fn dummy_extractor() -> TypedExtractor {
        TypedExtractor::new(dummy_request, dummy_response, dummy_streaming_response)
    }

    #[test]
    fn typed_extractor_request_happy_path() {
        let ext = dummy_extractor();
        let out = ext.extract_request(b"non-empty");
        assert!(out.is_ok());
        assert_eq!(out.value.model.as_deref(), Some("dummy-1"));
    }

    #[test]
    fn typed_extractor_request_propagates_stage_one_errors() {
        let ext = dummy_extractor();
        let out = ext.extract_request(b"");
        assert_eq!(out.value.model.as_deref(), Some("dummy-1"));
        assert_eq!(out.errors.len(), 1);
        assert_eq!(out.errors[0].kind, ParseErrorKind::InvalidJson);
    }

    #[test]
    fn typed_extractor_response_happy_path() {
        let ext = dummy_extractor();
        let out = ext.extract_response(b"any");
        assert!(out.is_ok());
        assert_eq!(out.value.response_id.as_deref(), Some("resp_1"));
    }

    #[test]
    fn typed_extractor_streaming_carries_aggregation_error() {
        let ext = dummy_extractor();
        let out = ext.extract_streaming_response(b"any");
        assert_eq!(out.value.response_id.as_deref(), Some("stream_1"));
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
        let ext: Arc<dyn LooseExtractor> = Arc::new(dummy_extractor());
        let out = ext.extract_response(b"x");
        assert!(out.is_ok());
    }

    // ---- loose_parse ------------------------------------------
    //
    // Uses fixtures local to this module so the tests don't depend on any
    // particular provider's wire shape.

    use serde::Deserialize;

    #[derive(Debug, Default, Deserialize)]
    struct PathFixture {
        #[serde(default)]
        items: Vec<PathItem>,
        #[serde(default)]
        count: Option<u32>,
    }

    #[derive(Debug, Default, Deserialize)]
    struct PathItem {
        #[serde(default)]
        name: String,
        #[serde(default)]
        #[allow(dead_code)] // exercised only via the deserializer's type check
        weight: f64,
    }

    #[test]
    fn loose_parse_happy_path() {
        let bytes = br#"{"items":[{"name":"a","weight":1.5}],"count":7}"#;
        let loose = loose_parse::<PathFixture>(bytes);
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        assert_eq!(loose.value.count, Some(7));
        assert_eq!(loose.value.items.len(), 1);
        assert_eq!(loose.value.items[0].name, "a");
    }

    #[test]
    fn loose_parse_invalid_json_kept_distinct_from_shape() {
        // Stage 1 (`from_slice → Value`) failure: bytes aren't even JSON.
        // Path tracking does not apply because we never reach the
        // typed-deserialize phase.
        let loose = loose_parse::<PathFixture>(b"not json");
        assert!(!loose.is_ok());
        assert_eq!(loose.errors.len(), 1);
        assert_eq!(loose.errors[0].kind, ParseErrorKind::InvalidJson);
    }

    #[test]
    fn loose_parse_root_shape_mismatch_has_no_path() {
        // Valid JSON but wrong top-level shape (a number where a struct is
        // expected). The path tracker has nothing on the breadcrumb stack
        // when a root-level type mismatch fires, so the helper renders the
        // bare serde error message — no synthetic "<path>: " prefix.
        let loose = loose_parse::<PathFixture>(b"42");
        assert!(!loose.is_ok());
        assert_eq!(loose.errors.len(), 1);
        assert_eq!(loose.errors[0].kind, ParseErrorKind::UnexpectedShape);
        let ctx = loose.errors[0]
            .context
            .as_deref()
            .expect("error has context");
        // The serde message describes the type mismatch directly. It must
        // not be prefixed by any of the schema's field names rendered as a
        // path.
        assert!(
            !ctx.starts_with("count:") && !ctx.starts_with("items"),
            "unexpected path prefix: {ctx:?}"
        );
    }

    #[test]
    fn loose_parse_includes_field_path_in_context() {
        // `items[0].weight` is `f64`, but the JSON has a string. The
        // path-aware helper must surface the offending field's JSON path so
        // operators can locate the bad value in a real payload.
        let bytes = br#"{"items":[{"name":"a","weight":"heavy"}]}"#;
        let loose = loose_parse::<PathFixture>(bytes);
        assert!(!loose.is_ok());
        assert_eq!(loose.errors.len(), 1);
        assert_eq!(loose.errors[0].kind, ParseErrorKind::UnexpectedShape);
        let ctx = loose.errors[0]
            .context
            .as_deref()
            .expect("error has context");
        assert!(
            ctx.contains("items[0].weight"),
            "expected path `items[0].weight` in context, got: {ctx:?}"
        );
    }

    #[test]
    fn loose_parse_top_level_field_path() {
        // Single-component path: `count` is u32 but the JSON gives a string.
        let bytes = br#"{"count":"oops"}"#;
        let loose = loose_parse::<PathFixture>(bytes);
        assert!(!loose.is_ok());
        let ctx = loose.errors[0]
            .context
            .as_deref()
            .expect("error has context");
        assert!(
            ctx.starts_with("count: "),
            "expected leading `count: ` in context, got: {ctx:?}"
        );
    }

    #[test]
    fn loose_parse_default_value_when_failed() {
        // On failure the helper returns the type's default so the rest of
        // the pipeline can still run on a stand-in value.
        let loose = loose_parse::<PathFixture>(br#""hello""#);
        assert!(!loose.is_ok());
        assert!(loose.value.items.is_empty());
        assert!(loose.value.count.is_none());
    }
}
