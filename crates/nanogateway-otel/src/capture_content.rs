//! Per-request content-capture opt-out (§10.1).
//!
//! Even when `[observability.otlp.traces].capture_content` is `true` globally, individual
//! requests can opt OUT of body-content recording by sending the inbound
//! header `nanogateway-otel-capture-content: false`.
//!
//! Only the literal value `false` (case-insensitive) opts out; any other
//! value — including absent — leaves the global default in effect. The
//! override is intentionally one-way: there is **no** per-request opt-IN,
//! because re-enabling capture for a single request when the global default
//! is off would let a curious caller bypass an operator's privacy posture
//! (§10.1).
//!
//! Implementation: the [`http_trace_middleware`](crate::http_trace_middleware)
//! checks the header. If present and `false`, it attaches a
//! [`CaptureContentOptOut`] marker to the OpenTelemetry `Context` of the
//! request span. Descendants inherit the marker via OTel Context propagation;
//! the parse-and-record background task arriving in PR 8 calls
//! [`is_content_suppressed`] before serializing `gen_ai.input.messages` /
//! `gen_ai.output.messages` / `gen_ai.system_instructions` /
//! `gen_ai.tool.definitions`.
//!
//! When suppressed, the request still emits a span — non-content attributes
//! (model, usage, finish_reasons, ids) are recorded — and the span carries
//! `nanogateway.otel.content_suppressed = true` so operators can grep for
//! opted-out requests in the trace backend.

use opentelemetry::Context;

/// Inbound-header prefix reserved across the design for nanogateway-driven
/// OTel controls. v1 uses only [`CAPTURE_CONTENT_HEADER`].
pub const INBOUND_HEADER_PREFIX: &str = "nanogateway-otel-";

/// `nanogateway-otel-capture-content` — header that opts out of content
/// capture for a single request. The only opt-out value is `false`
/// (case-insensitive).
pub const CAPTURE_CONTENT_HEADER: &str = "nanogateway-otel-capture-content";

/// Marker stored in the OpenTelemetry `Context` when a caller opted out of
/// content capture. Presence of the marker is the signal; the type is a
/// unit struct because the override is one-way (no opt-IN).
#[derive(Debug, Clone, Copy)]
pub struct CaptureContentOptOut;

/// Parses the request's `nanogateway-otel-capture-content` header. Returns
/// `true` only if the header is present and its value is exactly `false`
/// (case-insensitive). Any other value, including malformed bytes or
/// absence, returns `false`.
///
/// Used by the middleware to decide whether to attach the
/// [`CaptureContentOptOut`] marker.
pub fn header_opts_out(headers: &http::HeaderMap) -> bool {
    headers
        .get(CAPTURE_CONTENT_HEADER)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("false"))
}

/// Attach the [`CaptureContentOptOut`] marker to a parent `Context`.
/// Returns the new `Context` (Contexts are immutable; `with_value` clones).
pub fn with_opt_out(parent: Context) -> Context {
    parent.with_value(CaptureContentOptOut)
}

/// Returns `true` when the marker is present in the current OTel `Context`,
/// either set on the active span or propagated from an ancestor.
///
/// This is the function that PR 8's parse-and-record task will call before
/// serializing content attributes.
pub fn is_content_suppressed() -> bool {
    Context::current().get::<CaptureContentOptOut>().is_some()
}

/// Same as [`is_content_suppressed`] but operates on a specific `Context`
/// rather than the current one. Useful for tests and for callers that have
/// the request context in hand.
pub fn is_content_suppressed_in(cx: &Context) -> bool {
    cx.get::<CaptureContentOptOut>().is_some()
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn header_map(value: &str) -> http::HeaderMap {
        let mut h = http::HeaderMap::new();
        h.insert(
            CAPTURE_CONTENT_HEADER,
            http::HeaderValue::from_str(value).unwrap(),
        );
        h
    }

    #[test]
    fn header_opts_out_explicit_false() {
        assert!(header_opts_out(&header_map("false")));
        assert!(header_opts_out(&header_map("FALSE")));
        assert!(header_opts_out(&header_map("False")));
        assert!(header_opts_out(&header_map("  false  ")));
    }

    #[test]
    fn header_opts_out_rejects_other_values() {
        // Per §10.1: only "false" (case-insensitive) opts out. No opt-IN
        // exists, so "true" / "1" / etc. all return false (i.e. "no
        // override").
        for value in [
            "true",
            "TRUE",
            "1",
            "0",
            "no",
            "yes",
            "on",
            "off",
            "FALSE_",
            "false ish",
            "",
        ] {
            assert!(
                !header_opts_out(&header_map(value)),
                "header value `{value}` unexpectedly triggered opt-out"
            );
        }
    }

    #[test]
    fn header_opts_out_absent() {
        let headers = http::HeaderMap::new();
        assert!(!header_opts_out(&headers));
    }

    #[test]
    fn header_opts_out_non_ascii() {
        // Non-ASCII bytes can't be parsed as `&str`; treat as no override.
        let mut headers = http::HeaderMap::new();
        headers.insert(
            CAPTURE_CONTENT_HEADER,
            http::HeaderValue::from_bytes(&[0xff, 0xfe]).unwrap(),
        );
        assert!(!header_opts_out(&headers));
    }

    #[test]
    fn marker_round_trips_through_context() {
        let cx = with_opt_out(Context::new());
        assert!(is_content_suppressed_in(&cx));
    }

    #[test]
    fn empty_context_is_not_suppressed() {
        let cx = Context::new();
        assert!(!is_content_suppressed_in(&cx));
    }
}
