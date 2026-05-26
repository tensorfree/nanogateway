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

/// Sentinel emitted in place of a per-attribute string value whose
/// serialized byte length exceeds the caller-supplied cap. Stable across
/// crate versions — renaming is a breaking change for any consumer that
/// matches on it.
pub const TRUNCATED_ATTRIBUTE_SENTINEL: &str = "<TRUNCATED>";

/// Pure gating function: return `s` verbatim when its byte length is
/// within `max`, else return [`TRUNCATED_ATTRIBUTE_SENTINEL`]. Factored
/// out of [`record_string`] so the truncation rule can be unit-tested
/// without constructing a `tracing::Span`. The cap is exclusive on the
/// upper bound (`> max`, not `>= max`) so an exact-fit string still
/// passes through.
fn gate_record_string(s: &str, max: usize) -> &str {
    if s.len() > max {
        TRUNCATED_ATTRIBUTE_SENTINEL
    } else {
        s
    }
}

/// Record `s` against `span` under `attribute`, collapsing to
/// [`TRUNCATED_ATTRIBUTE_SENTINEL`] when `s.len()` exceeds `max_bytes`.
/// Centralized so [`report_fallible`] and [`report_fallible_redact_blobs`]
/// share the gate. `s.len()` is byte length, matching `max_bytes`'s units;
/// `tracing::Span::record` writes the `&str` straight through.
fn record_string(span: &Span, attribute: &'static str, s: &str, max_bytes: usize) {
    span.record(attribute, gate_record_string(s, max_bytes));
}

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
    max_bytes: usize,
) {
    match value {
        Some(Fallible::Ok(v)) => {
            let Ok(json) = serde_json::to_value(v) else {
                return;
            };
            match json {
                Value::String(s) => {
                    record_string(span, attribute, s.as_str(), max_bytes);
                }
                Value::Number(n) => {
                    // Numeric primitives are at most 8 bytes on the wire —
                    // they can't trip the cap, so go straight to record.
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
                    // Object / Array / Null — JSON-encode to a string,
                    // then gate through the cap.
                    if let Ok(s) = serde_json::to_string(&other) {
                        record_string(span, attribute, s.as_str(), max_bytes);
                    }
                }
            }
        }
        Some(Fallible::Err(e)) => e.set_field_name(attribute),
        None => {}
    }
}

/// Same as [`report_fallible`] but applies [`redact_blob_content`] to the
/// serialized value before recording. Use for content-bearing attributes
/// — `gen_ai.input.messages`, `gen_ai.output.messages`,
/// `gen_ai.system_instructions` — so multimodal blob payloads (base64
/// image / audio / video bytes) do not leak into the OTel export.
///
/// Non-blob parts (text, tool calls, URIs, file references) pass through
/// untouched. The blob's `modality`, `mime_type`, and structural location
/// in the messages array are preserved so operators can still see that
/// "a 512KB image was here" without storing the bytes.
pub fn report_fallible_redact_blobs<T: Serialize>(
    span: &Span,
    attribute: &'static str,
    value: &Option<Fallible<T>>,
    max_bytes: usize,
) {
    match value {
        Some(Fallible::Ok(v)) => {
            let Ok(mut json) = serde_json::to_value(v) else {
                return;
            };
            redact_blob_content(&mut json);
            // After redaction the value is always a structured container
            // (Array of messages, or Array of system-instruction parts).
            // JSON-encode for the span attribute, then gate through the
            // attribute-size cap.
            if let Ok(s) = serde_json::to_string(&json) {
                record_string(span, attribute, s.as_str(), max_bytes);
            }
        }
        Some(Fallible::Err(e)) => e.set_field_name(attribute),
        None => {}
    }
}

/// Recursively walk a `serde_json::Value` and replace the `content` field
/// of any object whose `type == "blob"` with `"<redacted: N bytes>"`,
/// where `N` is the byte length of the original (base64) string.
///
/// Matches [`nanogateway_genai_types::GenAiPart::Blob`]'s on-the-wire
/// shape (`{"type":"blob","modality":...,"mime_type":...,"content":...}`).
/// `modality` and `mime_type` are left alone so the redacted span still
/// carries the "what kind of blob" signal.
///
/// Non-blob objects, arrays, and scalars pass through unchanged. The walk
/// visits every node so blobs nested at any depth (top-level message
/// parts, system instructions, or future containers) are caught.
pub fn redact_blob_content(value: &mut Value) {
    match value {
        Value::Object(map) => {
            let is_blob = matches!(map.get("type"), Some(Value::String(s)) if s == "blob");
            if is_blob && let Some(Value::String(content)) = map.get("content") {
                let len = content.len();
                map.insert(
                    "content".to_owned(),
                    Value::String(format!("<redacted: {len} bytes>")),
                );
            }
            for (_, v) in map.iter_mut() {
                redact_blob_content(v);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                redact_blob_content(item);
            }
        }
        _ => {}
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

    /// Cap value the tests below pass when they don't care about the
    /// gating path — picked well above any string the cases construct,
    /// so `gate_record_string` always returns the original.
    const UNCAPPED: usize = usize::MAX;

    #[test]
    fn err_field_name_is_attached_by_report_fallible() {
        let scope = crate::loose::ParseErrorScope::enter();
        let err = ParseErr::capture_with_context(ParseErrorKind::UnexpectedShape, "bad");

        let v: Option<Fallible<String>> = Some(Fallible::Err(err));

        let span = tracing::Span::none();
        report_fallible(&span, "gen_ai.request.temperature", &v, UNCAPPED);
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
        report_fallible(&span, "gen_ai.request.temperature", &v, UNCAPPED);
    }

    #[test]
    fn report_fallible_records_string_value() {
        let span = tracing::Span::none();
        let v: Option<Fallible<String>> = Some(Fallible::Ok("gpt-4o".into()));
        report_fallible(&span, "gen_ai.request.model", &v, UNCAPPED);
    }

    #[test]
    fn report_fallible_records_vec_value() {
        let span = tracing::Span::none();
        let v: Option<Fallible<Vec<String>>> = Some(Fallible::Ok(vec!["a".into(), "b".into()]));
        report_fallible(&span, "gen_ai.request.stop_sequences", &v, UNCAPPED);
    }

    // ---------- attribute cap ----------

    #[test]
    fn gate_record_string_passes_through_at_or_below_cap() {
        // At and below the cap, the original string flows through.
        assert_eq!(gate_record_string("hello", 5), "hello");
        assert_eq!(gate_record_string("hello", 100), "hello");
        assert_eq!(gate_record_string("", 0), "");
    }

    #[test]
    fn gate_record_string_truncates_above_cap() {
        // One byte over the cap is enough to trip the sentinel — the cap
        // is exclusive on the upper bound (`> max`, not `>= max`) so an
        // exact-fit string still passes through.
        assert_eq!(
            gate_record_string("hello!", 5),
            TRUNCATED_ATTRIBUTE_SENTINEL
        );
        assert_eq!(
            gate_record_string(&"x".repeat(1_000_000), 1024),
            TRUNCATED_ATTRIBUTE_SENTINEL,
        );
    }

    #[test]
    fn gate_record_string_handles_multibyte_chars() {
        // The cap is on byte length, not char count — a single 4-byte
        // emoji is over a `max = 3` cap even though it's one `char`.
        assert_eq!(gate_record_string("🦀", 3), TRUNCATED_ATTRIBUTE_SENTINEL);
        assert_eq!(gate_record_string("🦀", 4), "🦀");
    }

    #[test]
    fn truncated_sentinel_is_short() {
        // The sentinel itself must fit under any reasonable cap a user
        // might configure (down to a few dozen bytes) — otherwise a
        // truncated attribute would itself trip a smaller downstream
        // limit. Twelve bytes leaves ample headroom.
        assert!(
            TRUNCATED_ATTRIBUTE_SENTINEL.len() < 32,
            "sentinel `{TRUNCATED_ATTRIBUTE_SENTINEL}` is too long",
        );
    }

    #[test]
    fn finish_parse_errors_skips_when_empty() {
        let span = tracing::Span::none();
        finish_parse_errors(&span, &[], ParseSide::Request);
    }

    #[test]
    fn finish_parse_errors_serializes_when_nonempty() {
        let span = tracing::Span::none();
        let errors = vec![ParseErr::capture_with_context(
            ParseErrorKind::UnexpectedShape,
            "expected number",
        )];
        finish_parse_errors(&span, &errors, ParseSide::Request);
    }

    // ---------- redact_blob_content ----------

    #[test]
    fn redact_blob_content_swaps_content_with_size_marker() {
        let mut v = json!({
            "type": "blob",
            "modality": "image",
            "mime_type": "image/png",
            "content": "AAAABBBBCCCC"
        });
        redact_blob_content(&mut v);
        assert_eq!(v["modality"], "image");
        assert_eq!(v["mime_type"], "image/png");
        assert_eq!(v["content"], "<redacted: 12 bytes>");
    }

    #[test]
    fn redact_blob_content_walks_messages_array() {
        // Realistic shape: a `gen_ai.input.messages` payload — array of
        // messages, each with a `parts` array mixing text and blob.
        let mut v = json!([
            {
                "role": "user",
                "parts": [
                    {"type": "text", "content": "what's in this image?"},
                    {
                        "type": "blob",
                        "modality": "image",
                        "mime_type": "image/jpeg",
                        "content": "iVBORw0KGgo..."
                    }
                ]
            }
        ]);
        redact_blob_content(&mut v);
        let parts = &v[0]["parts"];
        // Text part untouched.
        assert_eq!(parts[0]["type"], "text");
        assert_eq!(parts[0]["content"], "what's in this image?");
        // Blob part: content swapped, structural fields preserved.
        assert_eq!(parts[1]["type"], "blob");
        assert_eq!(parts[1]["modality"], "image");
        assert_eq!(parts[1]["mime_type"], "image/jpeg");
        assert_eq!(parts[1]["content"], "<redacted: 14 bytes>");
    }

    #[test]
    fn redact_blob_content_leaves_non_blob_parts_untouched() {
        // Tool calls, URIs, file refs, and arbitrary objects with a
        // `content` field that aren't blobs must pass through unchanged.
        let mut v = json!([
            {"type": "text", "content": "hello"},
            {"type": "uri", "modality": "image", "uri": "https://example.com/cat.png"},
            {"type": "tool_call", "name": "lookup", "arguments": {"q": "x"}},
            {"type": "reasoning", "content": "step 1: ..."}
        ]);
        let before = v.clone();
        redact_blob_content(&mut v);
        assert_eq!(v, before);
    }

    #[test]
    fn redact_blob_content_handles_nested_blobs() {
        // Blob nested inside a custom wrapper — the walk must still find
        // it. Future-proofs the redactor against parts shapes that wrap
        // blobs in additional structure.
        let mut v = json!({
            "outer": {
                "items": [
                    {"type": "blob", "modality": "audio", "content": "ZGF0YQ=="}
                ]
            }
        });
        redact_blob_content(&mut v);
        assert_eq!(v["outer"]["items"][0]["content"], "<redacted: 8 bytes>");
    }

    #[test]
    fn redact_blob_content_blob_without_content_field_left_alone() {
        // Malformed blob (no `content`) — redactor must not panic and
        // must not invent the field.
        let mut v = json!({"type": "blob", "modality": "image"});
        redact_blob_content(&mut v);
        assert!(v.as_object().expect("object").get("content").is_none());
    }

    #[test]
    fn report_fallible_redact_blobs_strips_blob_payload_before_record() {
        // End-to-end: the wrapper used in proxy.rs serializes the input,
        // redacts blobs, and records the JSON string. We can't easily
        // assert on the recorded span here (tracing::Span::none() is a
        // no-op), but we can at least confirm the call path compiles and
        // runs without panicking on a representative payload.
        let span = tracing::Span::none();
        let v: Option<Fallible<Value>> = Some(Fallible::Ok(json!([
            {"role": "user", "parts": [
                {"type": "blob", "modality": "image", "content": "AAAA"}
            ]}
        ])));
        report_fallible_redact_blobs(&span, "gen_ai.input.messages", &v, UNCAPPED);
    }
}
