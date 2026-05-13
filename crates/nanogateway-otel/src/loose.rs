//! Always-success carrier for the loose-parsing pipeline.
//!
//! `Loose<T>` is the universal output of every parser stage: it always
//! produces a `T`, with failures accumulated in a side-channel `Vec<ParseErr>`.
//! There is no `Result<>` anywhere in the pipeline — the loose-parsing invariant
//! ("parsing must never block the proxied bytes from reaching the client") is
//! captured at the type level rather than relying on every callsite to remember
//! to swallow errors.
//!
//! Two stages compose via [`Loose::and_then`]:
//! 1. [`crate::extractor::LooseParseFromBytes`] — bytes → typed Rust mirror
//! 2. [`crate::extractor::IntoGenAi`] — typed Rust mirror → OTel-shaped output
//!
//! Field-level resilience inside stage 1 is provided by [`Fallible<T>`], which
//! turns a per-field deserialization failure into a recorded error rather than
//! a top-level parse failure. The field-name slot on each [`ParseErr`] is
//! attached lazily by `report_fallible` when span attributes are emitted.

use std::cell::RefCell;
use std::sync::{Arc, Mutex};

use serde::de::DeserializeOwned;
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A value plus any non-fatal parse errors produced while constructing it.
///
/// `Loose` always carries a `T`; failures are side-data the span emission
/// code reports via `nanogateway.otel.request_parse_status` /
/// `nanogateway.otel.response_parse_status` and the
/// `nanogateway.otel.parse_errors` counter.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Loose<T> {
    pub value: T,
    pub errors: Vec<Arc<ParseErr>>,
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
    pub fn with_error(value: T, error: Arc<ParseErr>) -> Self {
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
    pub fn push_error(mut self, error: Arc<ParseErr>) -> Self {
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
    pub fn empty_with_error(error: Arc<ParseErr>) -> Self {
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
// ParseErr
// =============================================================================

/// One non-fatal failure encountered during parsing.
///
/// Errors are bounded-cardinality by the discriminant (see
/// [`ParseErrorKind`]) so they can be safely emitted as the
/// `nanogateway.otel.{request,response}_parse_error_kind` span attributes
/// and as the `kind` dimension of the parse-error counter.
///
/// `ParseErr` is held by [`Arc`] everywhere it appears — inside
/// [`Fallible::Err`] values embedded in `RequestParts`/`ResponseParts` AND
/// inside [`Loose::errors`]. Mutating the `field_name` slot via
/// `report_fallible` is therefore visible to both: the OTel emission
/// layer attaches an attribute name to a deserialization failure after
/// the fact and the same value surfaces in the end-of-span error payload.
#[derive(Debug)]
pub struct ParseErr {
    pub kind: ParseErrorKind,
    /// Optional human-readable detail (e.g. the JSON pointer of a missing
    /// field, or the unrecognized enum variant). Not bounded-cardinality;
    /// kept off all metric dimensions.
    pub context: Option<String>,
    /// Attribute name attached lazily by `report_fallible`. The `Mutex`
    /// gives interior mutability; sharing happens via the surrounding
    /// `Arc<ParseErr>`.
    pub field_name: Mutex<Option<String>>,
}

impl ParseErr {
    /// Construct a shared `ParseErr` with a kind and no context.
    /// Pushes the error to the active `ParseErrorScope`
    pub fn capture_with_kind(kind: ParseErrorKind) -> Arc<Self> {
        let this = Arc::new(Self {
            kind,
            context: None,
            field_name: Mutex::new(None),
        });
        push_parse_err(Arc::clone(&this));
        this
    }

    /// Construct a shared `ParseErr` with a kind and a context string.
    /// Pushes the error to the active `ParseErrorScope`
    pub fn capture_with_context(kind: ParseErrorKind, context: impl Into<String>) -> Arc<Self> {
        let this = Arc::new(Self {
            kind,
            context: Some(context.into()),
            field_name: Mutex::new(None),
        });
        push_parse_err(Arc::clone(&this));
        this
    }

    /// Read the lazily-attached field name. Cheap; clones the inner `String`
    /// (typically <40 bytes) under the mutex.
    pub fn field_name(&self) -> Option<String> {
        self.field_name.lock().ok().and_then(|g| g.clone())
    }

    /// Set the field name. Used by `report_fallible` when an OTel attribute
    /// is being emitted for the field this error belongs to.
    pub fn set_field_name(&self, name: impl Into<String>) {
        if let Ok(mut g) = self.field_name.lock() {
            *g = Some(name.into());
        }
    }
}

impl PartialEq for ParseErr {
    fn eq(&self, other: &Self) -> bool {
        // `field_name` is mutable side data — not part of identity.
        self.kind == other.kind && self.context == other.context
    }
}

impl Eq for ParseErr {}

impl Serialize for ParseErr {
    fn serialize<S: Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        let field = self.field_name();
        let len = 1 + usize::from(self.context.is_some()) + usize::from(field.is_some());
        let mut m = ser.serialize_map(Some(len))?;
        m.serialize_entry("kind", &self.kind)?;
        if let Some(c) = &self.context {
            m.serialize_entry("context", c)?;
        }
        if let Some(f) = &field {
            m.serialize_entry("field", f)?;
        }
        m.end()
    }
}

impl<'de> Deserialize<'de> for ParseErr {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct ParseErrShape {
            kind: ParseErrorKind,
            #[serde(default)]
            context: Option<String>,
            #[serde(default)]
            field: Option<String>,
        }
        let s = ParseErrShape::deserialize(d)?;
        Ok(Self {
            kind: s.kind,
            context: s.context,
            field_name: Mutex::new(s.field),
        })
    }
}

/// Bounded-cardinality enum used as the `kind` dimension on every
/// parse-failure observation. New variants MUST be added here (rather than
/// passed as ad-hoc strings) so the counter cardinality stays bounded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParseErrorKind {
    // -- bytes-stage failures --
    /// Top-level JSON parse failed.
    InvalidJson,
    /// JSON parsed but the structural shape (object vs array, etc.) didn't
    /// match what the typed mirror expected.
    UnexpectedShape,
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
            Self::InvalidJson | Self::UnexpectedShape | Self::MissingRequiredField => {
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

    /// The string used for the
    /// `nanogateway.otel.{request,response}_parse_error_kind` span
    /// attributes and the `kind` metric dimension. Stable across crate
    /// versions — renaming is a breaking change.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidJson => "invalid_json",
            Self::UnexpectedShape => "unexpected_shape",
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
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
// Fallible<T>
// =============================================================================

/// Wrapper around a single field in the OpenAI/Anthropic wire mirrors that
/// captures per-field deserialization failures without sinking the rest of
/// the parse.
///
/// On `Deserialize`, the value is first decoded into a `serde_json::Value`
/// (cheap; the gateway only accepts JSON inbound) and then `T::from_value`
/// is attempted. Success yields [`Fallible::Ok`]; failure yields
/// [`Fallible::Err(Arc<ParseErr>)`] AND pushes a clone of the same `Arc`
/// to the active [`ParseErrorScope`]'s thread-local list. Because the
/// `ParseErr` is held by `Arc`, mutating its `field_name` via
/// `report_fallible` is visible to both the embedded `Fallible::Err` and
/// the thread-local entry.
#[derive(Debug, Clone)]
pub enum Fallible<T> {
    Ok(T),
    Err(Arc<ParseErr>),
}

impl<T> Fallible<T> {
    pub fn as_ok(&self) -> Option<&T> {
        match self {
            Self::Ok(v) => Some(v),
            Self::Err(_) => None,
        }
    }

    pub fn into_ok(self) -> Option<T> {
        match self {
            Self::Ok(v) => Some(v),
            Self::Err(_) => None,
        }
    }

    pub fn err(&self) -> Option<&Arc<ParseErr>> {
        match self {
            Self::Err(e) => Some(e),
            Self::Ok(_) => None,
        }
    }

    pub fn is_ok(&self) -> bool {
        matches!(self, Self::Ok(_))
    }

    pub fn is_err(&self) -> bool {
        matches!(self, Self::Err(_))
    }

    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> Fallible<U> {
        match self {
            Self::Ok(v) => Fallible::Ok(f(v)),
            Self::Err(e) => Fallible::Err(e),
        }
    }
}

impl<T: Default> Default for Fallible<T> {
    fn default() -> Self {
        Self::Ok(T::default())
    }
}

impl<T: PartialEq> PartialEq for Fallible<T> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Ok(a), Self::Ok(b)) => a == b,
            (Self::Err(a), Self::Err(b)) => a == b,
            _ => false,
        }
    }
}

impl<T: Eq> Eq for Fallible<T> {}

impl<'de, T: DeserializeOwned> Deserialize<'de> for Fallible<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(d)?;
        match serde_json::from_value::<T>(value) {
            Ok(v) => Ok(Self::Ok(v)),
            Err(e) => {
                let err =
                    ParseErr::capture_with_context(ParseErrorKind::UnexpectedShape, e.to_string());
                Ok(Self::Err(err))
            }
        }
    }
}

// =============================================================================
// Thread-local error scope
// =============================================================================

thread_local! {
    /// Stack of active error collectors. Each [`ParseErrorScope::enter`]
    /// pushes; each `drain` (or implicit `Drop`) pops. `push_parse_err`
    /// targets the topmost frame.
    static PARSE_ERRORS: RefCell<Vec<Vec<Arc<ParseErr>>>> = const { RefCell::new(Vec::new()) };
}

/// RAII guard that collects [`ParseErr`]s pushed during deserialization.
///
/// While in scope, every `Fallible<T>::deserialize` failure (and any
/// explicit `push_parse_err` call) appends to this scope. Dispatch sites
/// install one scope per parse pipeline; `drain` returns the collected
/// errors and pops the frame.
pub struct ParseErrorScope {
    drained: bool,
}

impl ParseErrorScope {
    /// Push a fresh collector onto the stack. Always paired with `drain`
    /// (or `Drop`).
    pub fn enter() -> Self {
        PARSE_ERRORS.with(|cell| cell.borrow_mut().push(Vec::new()));
        Self { drained: false }
    }

    /// Pop and return the collected errors.
    pub fn drain(mut self) -> Vec<Arc<ParseErr>> {
        self.drained = true;
        PARSE_ERRORS.with(|cell| cell.borrow_mut().pop().unwrap_or_default())
    }
}

impl Drop for ParseErrorScope {
    fn drop(&mut self) {
        if !self.drained {
            PARSE_ERRORS.with(|cell| {
                cell.borrow_mut().pop();
            });
        }
    }
}

fn push_parse_err(err: Arc<ParseErr>) {
    PARSE_ERRORS.with(|cell| {
        if let Some(top) = cell.borrow_mut().last_mut() {
            top.push(err);
        }
    });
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

    fn err(kind: ParseErrorKind) -> Arc<ParseErr> {
        Arc::new(ParseErr {
            kind,
            context: None,
            field_name: Mutex::new(None),
        })
    }

    fn err_with_context(kind: ParseErrorKind, context: &str) -> Arc<ParseErr> {
        Arc::new(ParseErr {
            kind,
            context: Some(context.to_owned()),
            field_name: Mutex::new(None),
        })
    }

    #[test]
    fn map_preserves_errors() {
        let l = Loose::with_error(1u32, err(ParseErrorKind::Other));
        let mapped = l.map(|x| x + 1);
        assert_eq!(mapped.value, 2);
        assert_eq!(mapped.errors.len(), 1);
        assert_eq!(mapped.errors[0].kind, ParseErrorKind::Other);
    }

    #[test]
    fn and_then_merges_errors_in_order() {
        let l = Loose::with_error(1u32, err_with_context(ParseErrorKind::InvalidJson, "first"));
        let chained = l.and_then(|x| {
            Loose::with_error(
                x.to_string(),
                err_with_context(ParseErrorKind::UnknownRole, "second"),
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
        let l: Loose<u32> = Loose::empty_with_error(err(ParseErrorKind::InvalidJson));
        let chained = l.and_then(|x| Loose::ok(x + 100));
        assert_eq!(chained.value, 100);
        assert_eq!(chained.errors.len(), 1);
        assert_eq!(chained.errors[0].kind, ParseErrorKind::InvalidJson);
    }

    #[test]
    fn push_error_appends() {
        let l = Loose::ok(0u32)
            .push_error(err(ParseErrorKind::Other))
            .push_error(err(ParseErrorKind::UnknownRole));
        assert_eq!(l.errors.len(), 2);
        assert!(!l.is_ok());
    }

    #[test]
    fn empty_with_error_uses_default_value() {
        let l: Loose<Vec<u32>> = Loose::empty_with_error(err(ParseErrorKind::InvalidJson));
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
        assert_eq!(ParseErrorKind::InvalidJson.as_str(), "invalid_json");
        assert_eq!(
            ParseErrorKind::ToolCallArgumentsNotJson.as_str(),
            "tool_call_arguments_not_json"
        );
        assert_eq!(ParseStage::BytesToType.as_str(), "bytes_to_type");
    }

    // ---- Fallible ----------------------------------------------------------

    #[test]
    fn fallible_deserializes_valid_value_to_ok() {
        let _scope = ParseErrorScope::enter();
        let v: Fallible<f64> = serde_json::from_str("0.7").unwrap();
        assert!(matches!(v, Fallible::Ok(x) if (x - 0.7).abs() < 1e-12));
    }

    #[test]
    fn fallible_deserializes_wrong_shape_to_err() {
        let scope = ParseErrorScope::enter();
        let v: Fallible<f64> = serde_json::from_str(r#""hot""#).unwrap();
        let errors = scope.drain();
        assert!(matches!(v, Fallible::Err(_)));
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].kind, ParseErrorKind::UnexpectedShape);
    }

    #[test]
    fn fallible_field_name_is_shared_via_arc() {
        let scope = ParseErrorScope::enter();
        let v: Fallible<f64> = serde_json::from_str(r#""hot""#).unwrap();
        let errors = scope.drain();
        let Fallible::Err(embedded) = &v else {
            panic!()
        };
        // Same `Arc<ParseErr>` lives in `errors` and `embedded`; mutating
        // through one is observed via the other.
        assert!(Arc::ptr_eq(embedded, &errors[0]));
        embedded.set_field_name("gen_ai.request.temperature");
        assert_eq!(
            errors[0].field_name(),
            Some("gen_ai.request.temperature".to_owned())
        );
    }

    #[test]
    fn fallible_default_is_ok_default() {
        let v: Fallible<u32> = Fallible::default();
        assert_eq!(v.into_ok(), Some(0));
    }

    #[test]
    fn push_outside_scope_is_noop() {
        // No scope active; pushing must not panic.
        push_parse_err(err(ParseErrorKind::Other));
    }

    #[test]
    fn nested_scopes_route_to_innermost() {
        let outer = ParseErrorScope::enter();
        push_parse_err(err(ParseErrorKind::Other));
        {
            let inner = ParseErrorScope::enter();
            push_parse_err(err(ParseErrorKind::InvalidJson));
            let inner_errs = inner.drain();
            assert_eq!(inner_errs.len(), 1);
            assert_eq!(inner_errs[0].kind, ParseErrorKind::InvalidJson);
        }
        let outer_errs = outer.drain();
        assert_eq!(outer_errs.len(), 1);
        assert_eq!(outer_errs[0].kind, ParseErrorKind::Other);
    }
}
