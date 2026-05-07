//! Always-success carrier for the loose-parsing pipeline.
//!
//! `Loose<T>` is the universal output of every parser stage: it always
//! produces a `T`, with failures accumulated in a side-channel `Vec<ParseError>`.
//! There is no `Result<>` anywhere in the pipeline — the loose-parsing invariant
//! ("parsing must never block the proxied bytes from reaching the client") is
//! captured at the type level rather than relying on every callsite to remember
//! to swallow errors.
//!
//! Two stages compose via [`Loose::and_then`]:
//! 1. [`crate::extractor::LooseParseFromBytes`] — bytes → typed Rust mirror
//! 2. [`crate::extractor::IntoGenAi`] — typed Rust mirror → OTel-shaped output

use serde::Serialize;

/// A value plus any non-fatal parse errors produced while constructing it.
///
/// `Loose` always carries a `T`; failures are side-data the span emission
/// code reports via `nanogateway.otel.request_parse_status` /
/// `nanogateway.otel.response_parse_status` and the
/// `nanogateway.otel.parse_errors` counter.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Loose<T> {
    pub value: T,
    pub errors: Vec<ParseError>,
}

impl<T> Loose<T> {
    /// Construct a `Loose` with no errors.
    pub fn ok(value: T) -> Self {
        Self {
            value,
            errors: Vec::new(),
        }
    }

    /// Construct a `Loose` whose value carries a single error alongside the
    /// supplied value.
    pub fn with_error(value: T, error: ParseError) -> Self {
        Self {
            value,
            errors: vec![error],
        }
    }

    /// Transform the carried value, preserving any errors. The mapping function
    /// itself cannot fail — for fallible mappings, use [`Loose::and_then`].
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> Loose<U> {
        Loose {
            value: f(self.value),
            errors: self.errors,
        }
    }

    /// Compose two stages of the parse pipeline. Errors from both are merged
    /// in order; `f` runs unconditionally even when `self.errors` is non-empty,
    /// because we still want the next stage to attempt mapping on whatever
    /// partial value the previous stage produced.
    pub fn and_then<U>(self, f: impl FnOnce(T) -> Loose<U>) -> Loose<U> {
        let next = f(self.value);
        let mut errors = self.errors;
        errors.extend(next.errors);
        Loose {
            value: next.value,
            errors,
        }
    }

    /// Append an error to the existing list. Useful when a downstream caller
    /// detects something the parser couldn't (e.g. a per-route invariant).
    pub fn push_error(mut self, error: ParseError) -> Self {
        self.errors.push(error);
        self
    }

    /// `true` iff the parse encountered no problems.
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }
}

impl<T: Default> Loose<T> {
    /// Construct a `Loose` whose value is the type's default and which carries
    /// a single error. Used as a fallback when stage 1 fails so badly there's
    /// nothing to hand to stage 2.
    pub fn empty_with_error(error: ParseError) -> Self {
        Self {
            value: T::default(),
            errors: vec![error],
        }
    }
}

impl<T: Default> Default for Loose<T> {
    fn default() -> Self {
        Self {
            value: T::default(),
            errors: Vec::new(),
        }
    }
}

// =============================================================================
// ParseError
// =============================================================================

/// One non-fatal failure encountered during parsing.
///
/// Errors are bounded-cardinality by the discriminant (see
/// [`ParseErrorKind`]) so they can be safely emitted as the
/// `nanogateway.otel.{request,response}_parse_error_kind` span attributes
/// and as the `kind` dimension of the parse-error counter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ParseError {
    pub kind: ParseErrorKind,
    /// Optional human-readable detail (e.g. the JSON pointer of a missing
    /// field, or the unrecognized enum variant). Not bounded-cardinality;
    /// kept off all metric dimensions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
}

impl ParseError {
    /// Construct a `ParseError` with a kind and no context.
    pub fn kind(kind: ParseErrorKind) -> Self {
        Self {
            kind,
            context: None,
        }
    }

    /// Construct a `ParseError` with a kind and a context string.
    pub fn with_context(kind: ParseErrorKind, context: impl Into<String>) -> Self {
        Self {
            kind,
            context: Some(context.into()),
        }
    }
}

/// Bounded-cardinality enum used as the `kind` dimension on every
/// parse-failure observation. New variants MUST be added here (rather than
/// passed as ad-hoc strings) so the counter cardinality stays bounded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ParseErrorKind {
    // -- bytes-stage failures --
    /// Top-level JSON parse failed.
    InvalidJson,
    /// JSON parsed but the structural shape (object vs array, etc.) didn't
    /// match what the typed mirror expected. `field` carries the OTel
    /// attribute / mirror field name when the failure is tied to a single
    /// named field; `None` indicates a top-level body deserialize failure.
    UnexpectedShape { field: Option<&'static str> },
    /// A required wire-level field was missing.
    MissingRequiredField,

    // -- mapping-stage failures --
    /// Provider returned a finish reason outside the spec's enum.
    UnknownFinishReason,
    /// Provider returned a role outside the spec's enum.
    UnknownRole,
    /// Tool-call `arguments` weren't valid JSON.
    ToolCallArgumentsNotJson,
    /// A content block whose `type` we don't recognize was encountered.
    /// The block is recorded as `GenAiPart::NanogatewayUnknown`.
    UnknownContentBlock,
    /// A streaming aggregator hit a chunk it couldn't merge into the
    /// in-progress message (e.g. mismatched index, out-of-order delta).
    StreamingAggregationFailed,

    // -- generic --
    /// A failure that doesn't match a more specific variant. Avoid;
    /// add a named variant when a new failure mode is observed.
    Other,
}

impl ParseErrorKind {
    /// The pipeline stage that produces this kind. Recorded as the `stage`
    /// dimension of the `nanogateway.otel.parse_errors` counter so operators
    /// can distinguish "the provider changed their wire shape" (stage 1) from
    /// "the provider added an enum variant we don't handle yet" (stage 2).
    pub fn stage(self) -> ParseStage {
        match self {
            Self::InvalidJson | Self::UnexpectedShape { .. } | Self::MissingRequiredField => {
                ParseStage::BytesToType
            }
            Self::UnknownFinishReason
            | Self::UnknownRole
            | Self::ToolCallArgumentsNotJson
            | Self::UnknownContentBlock
            | Self::StreamingAggregationFailed => ParseStage::TypeToGenAi,
            Self::Other => ParseStage::Other,
        }
    }

    /// The OTel attribute / mirror field name this error is tied to, when
    /// known. Currently only [`Self::UnexpectedShape`] carries one;
    /// other variants always return `None`. Surfaced in the
    /// `nanogateway.otel.{request,response}_parse_errors` span attribute
    /// alongside the per-error message so operators can pinpoint which
    /// field's wire shape drifted.
    pub fn field(self) -> Option<&'static str> {
        match self {
            Self::UnexpectedShape { field } => field,
            _ => None,
        }
    }

    /// The string used for the
    /// `nanogateway.otel.{request,response}_parse_error_kind` span
    /// attributes and the `kind` metric dimension. Stable across crate
    /// versions — renaming is a breaking change.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidJson => "invalid_json",
            Self::UnexpectedShape { .. } => "unexpected_shape",
            Self::MissingRequiredField => "missing_required_field",
            Self::UnknownFinishReason => "unknown_finish_reason",
            Self::UnknownRole => "unknown_role",
            Self::ToolCallArgumentsNotJson => "tool_call_arguments_not_json",
            Self::UnknownContentBlock => "unknown_content_block",
            Self::StreamingAggregationFailed => "streaming_aggregation_failed",
            Self::Other => "other",
        }
    }
}

/// The pipeline stage at which a parse error originated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ParseStage {
    /// `LooseParseFromBytes` — bytes to typed Rust mirror.
    BytesToType,
    /// `IntoGenAi` — typed Rust mirror to OTel-shaped output.
    TypeToGenAi,
    /// Used for `ParseErrorKind::Other` and any other un-attributed failure.
    Other,
}

impl ParseStage {
    /// String form for the `stage` metric dimension.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BytesToType => "bytes_to_type",
            Self::TypeToGenAi => "type_to_gen_ai",
            Self::Other => "other",
        }
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ok_carries_no_errors() {
        let l = Loose::ok(42);
        assert_eq!(l.value, 42);
        assert!(l.errors.is_empty());
        assert!(l.is_ok());
    }

    #[test]
    fn map_preserves_errors() {
        let l = Loose::with_error(1u32, ParseError::kind(ParseErrorKind::Other));
        let mapped = l.map(|x| x + 1);
        assert_eq!(mapped.value, 2);
        assert_eq!(mapped.errors.len(), 1);
        assert_eq!(mapped.errors[0].kind, ParseErrorKind::Other);
    }

    #[test]
    fn and_then_merges_errors_in_order() {
        let l = Loose::with_error(
            1u32,
            ParseError::with_context(ParseErrorKind::InvalidJson, "first"),
        );
        let chained = l.and_then(|x| {
            Loose::with_error(
                x.to_string(),
                ParseError::with_context(ParseErrorKind::UnknownRole, "second"),
            )
        });
        assert_eq!(chained.value, "1");
        assert_eq!(chained.errors.len(), 2);
        assert_eq!(chained.errors[0].kind, ParseErrorKind::InvalidJson);
        assert_eq!(chained.errors[0].context.as_deref(), Some("first"));
        assert_eq!(chained.errors[1].kind, ParseErrorKind::UnknownRole);
        assert_eq!(chained.errors[1].context.as_deref(), Some("second"));
    }

    #[test]
    fn and_then_runs_even_when_prior_stage_had_errors() {
        // The prior stage's `value` is whatever default it produced; the next
        // stage must still get a chance to map it.
        let l: Loose<u32> = Loose::empty_with_error(ParseError::kind(ParseErrorKind::InvalidJson));
        let chained = l.and_then(|x| Loose::ok(x + 100));
        // Default for u32 is 0, so chained.value == 100.
        assert_eq!(chained.value, 100);
        assert_eq!(chained.errors.len(), 1);
        assert_eq!(chained.errors[0].kind, ParseErrorKind::InvalidJson);
    }

    #[test]
    fn push_error_appends() {
        let l = Loose::ok(0u32)
            .push_error(ParseError::kind(ParseErrorKind::Other))
            .push_error(ParseError::kind(ParseErrorKind::UnknownRole));
        assert_eq!(l.errors.len(), 2);
        assert!(!l.is_ok());
    }

    #[test]
    fn empty_with_error_uses_default_value() {
        let l: Loose<Vec<u32>> =
            Loose::empty_with_error(ParseError::kind(ParseErrorKind::InvalidJson));
        assert!(l.value.is_empty());
        assert_eq!(l.errors.len(), 1);
    }

    #[test]
    fn parse_error_kind_stage_attribution() {
        assert_eq!(ParseErrorKind::InvalidJson.stage(), ParseStage::BytesToType);
        assert_eq!(
            ParseErrorKind::UnknownFinishReason.stage(),
            ParseStage::TypeToGenAi
        );
        assert_eq!(ParseErrorKind::Other.stage(), ParseStage::Other);
    }

    #[test]
    fn parse_error_kind_as_str_is_stable_snake_case() {
        // Light spot-check — these strings ARE the wire contract; changing
        // them rotates trace-backend dashboards. Add to this test rather than
        // edit it.
        assert_eq!(ParseErrorKind::InvalidJson.as_str(), "invalid_json");
        assert_eq!(
            ParseErrorKind::ToolCallArgumentsNotJson.as_str(),
            "tool_call_arguments_not_json"
        );
        assert_eq!(ParseStage::BytesToType.as_str(), "bytes_to_type");
    }
}
