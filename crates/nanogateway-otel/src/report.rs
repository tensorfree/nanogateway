//! Helpers for emitting `gen_ai.*` span attributes from `Fallible`-wrapped
//! `RequestParts` / `ResponseParts` fields.
//!
//! Two responsibilities:
//!
//! 1. **Per-field recording.** [`report_fallible`] reads an
//!    `Option<Fallible<T>>` field, records the OTel attribute on
//!    `Fallible::Ok`, and — on `Fallible::Err` — attaches the OTel
//!    attribute name to the embedded [`crate::ParseErr`]'s lazy
//!    field-name slot. The error's `Arc<ParseErr>` is shared with the
//!    corresponding entry in `Loose<T>.errors`, so the attribute name
//!    surfaces in the end-of-span error payload.
//!
//! 2. **End-of-span error serialization.** [`finish_parse_errors`] emits
//!    the structured `nanogateway.otel.{request,response}_parse_errors`
//!    attribute — a JSON list of `{kind, stage, field, context}` objects.
//!    The field names attached above land here.

use crate::loose::{Fallible, ParseErr};
use serde::Serialize;
use serde_json::{Value, json};
use std::sync::Arc;
use tracing::Span;

/// Which side of the request/response cycle an error belongs to. Selects
/// the attribute name [`finish_parse_errors`] writes to.
#[derive(Debug, Clone, Copy)]
pub enum ParseSide {
    Request,
    Response,
}

impl ParseSide {
    fn attribute(self) -> &'static str {
        match self {
            Self::Request => "nanogateway.otel.request_parse_errors",
            Self::Response => "nanogateway.otel.response_parse_errors",
        }
    }
}

/// Record the `Ok` value of an `Option<Fallible<T>>` as the OTel attribute
/// `attribute`; on `Err`, attach `attribute` to the error's lazy
/// field-name slot (no attribute is recorded). On `None`, no-op.
///
/// Generic over [`Serialize`]: the value is converted to a
/// [`serde_json::Value`] once, then dispatched onto the appropriate
/// `tracing::Span::record` primitive overload (string / i64 / f64 / bool).
/// Structured types (`Vec<_>`, `Object`, `Null`) JSON-encode to a string.
/// One uniform path covers `String`, `f64`, `i64`, `u32`, `bool`,
/// `serde_json::Value`, and any `Vec<T: Serialize>`.
pub fn report_fallible<T: Serialize>(
    span: &Span,
    attribute: &'static str,
    value: &Option<Fallible<T>>,
) {
    match value {
        Some(Fallible::Ok(v)) => {
            let Ok(json) = serde_json::to_value(v) else {
                return;
            };
            match json {
                Value::String(s) => {
                    span.record(attribute, s.as_str());
                }
                Value::Number(n) => {
                    if let Some(i) = n.as_i64() {
                        span.record(attribute, i);
                    } else if let Some(u) = n.as_u64() {
                        // tracing's primitive set tops out at i64; widen.
                        span.record(attribute, u as i64);
                    } else if let Some(f) = n.as_f64() {
                        span.record(attribute, f);
                    }
                }
                Value::Bool(b) => {
                    span.record(attribute, b);
                }
                other => {
                    // Object / Array / Null — JSON-encode to a string.
                    if let Ok(s) = serde_json::to_string(&other) {
                        span.record(attribute, s.as_str());
                    }
                }
            }
        }
        Some(Fallible::Err(e)) => e.set_field_name(attribute),
        None => {}
    }
}

/// Emit the structured parse-error payload as a single attribute. Called
/// once per side (request/response) at the end of span population.
pub fn finish_parse_errors(span: &Span, errors: &[Arc<ParseErr>], side: ParseSide) {
    if errors.is_empty() {
        return;
    }
    let payload: Vec<_> = errors
        .iter()
        .map(|e| {
            json!({
                "kind": e.kind.as_str(),
                "stage": e.kind.stage().as_str(),
                "field": e.field_name(),
                "context": e.context,
            })
        })
        .collect();
    if let Ok(encoded) = serde_json::to_string(&payload) {
        span.record(side.attribute(), encoded.as_str());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loose::{ParseErr, ParseErrorKind};

    #[test]
    fn err_field_name_is_attached_by_report_fallible() {
        let scope = crate::loose::ParseErrorScope::enter();
        let err = ParseErr::with_context(ParseErrorKind::UnexpectedShape, "bad");
        crate::loose::push_parse_err(Arc::clone(&err));
        let v: Option<Fallible<String>> = Some(Fallible::Err(err));

        let span = tracing::Span::none();
        report_fallible(&span, "gen_ai.request.temperature", &v);
        let errors = scope.drain();
        assert_eq!(errors.len(), 1);
        assert_eq!(
            errors[0].field_name(),
            Some("gen_ai.request.temperature".to_owned())
        );
    }

    #[test]
    fn report_fallible_records_primitive_value() {
        let span = tracing::Span::none();
        let v: Option<Fallible<f64>> = Some(Fallible::Ok(0.7));
        report_fallible(&span, "gen_ai.request.temperature", &v);
    }

    #[test]
    fn report_fallible_records_string_value() {
        let span = tracing::Span::none();
        let v: Option<Fallible<String>> = Some(Fallible::Ok("gpt-4o".into()));
        report_fallible(&span, "gen_ai.request.model", &v);
    }

    #[test]
    fn report_fallible_records_vec_value() {
        let span = tracing::Span::none();
        let v: Option<Fallible<Vec<String>>> = Some(Fallible::Ok(vec!["a".into(), "b".into()]));
        report_fallible(&span, "gen_ai.request.stop_sequences", &v);
    }

    #[test]
    fn finish_parse_errors_skips_when_empty() {
        let span = tracing::Span::none();
        finish_parse_errors(&span, &[], ParseSide::Request);
    }

    #[test]
    fn finish_parse_errors_serializes_when_nonempty() {
        let span = tracing::Span::none();
        let errors = vec![ParseErr::with_context(
            ParseErrorKind::UnexpectedShape,
            "expected number",
        )];
        finish_parse_errors(&span, &errors, ParseSide::Request);
    }
}
