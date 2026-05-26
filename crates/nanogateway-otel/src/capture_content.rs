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
//! [`CaptureContentOptOut`] marker to the request's [`http::Extensions`].
//! Downstream code (`send_attempt`, the response parse-and-record task)
//! pulls the marker out of `parts.extensions` and reads it via
//! [`is_content_suppressed_in`], OR-ing it with the gateway-wide
//! `[observability.otlp.traces].capture_content = false` default before
//! serializing `gen_ai.input.messages` / `gen_ai.output.messages` /
//! `gen_ai.system_instructions` / `gen_ai.tool.definitions`. Request
//! extensions stay attached to the request as it flows through axum, so
//! they're available wherever the request `Parts` are in scope — no
//! `Context::current()` magic, no tracing-instrument coupling, and no
//! surprise leak across unrelated spans that happen to share a context.
//!
//! When suppressed, the request still emits a span — non-content attributes
//! (model, usage, finish_reasons, ids) are recorded — and the span carries
//! `nanogateway.otel.content_suppressed = true` so operators can grep for
//! opted-out requests in the trace backend.

/// Inbound-header prefix reserved across the design for nanogateway-driven
/// OTel controls. v1 uses only [`CAPTURE_CONTENT_HEADER`].
pub const INBOUND_HEADER_PREFIX: &str = "nanogateway-otel-";

/// `nanogateway-otel-capture-content` — header that opts out of content
/// capture for a single request. The only opt-out value is `false`
/// (case-insensitive).
pub const CAPTURE_CONTENT_HEADER: &str = "nanogateway-otel-capture-content";

/// Marker stored in the request's [`http::Extensions`] when a caller opted
/// out of content capture. Presence of the marker is the signal; the type
/// is a unit struct because the override is one-way (no opt-IN).
#[derive(Debug, Clone, Copy)]
pub struct CaptureContentOptOut;

/// Parses the request's `nanogateway-otel-capture-content` header. Returns
/// `true` only if the header is present and its value is exactly `false`
/// (case-insensitive). Any other value, including malformed bytes or
/// absence, returns `false`.
///
/// Called by `proxy_handler` and `gateway_handler` to decide the
/// per-request opt-out before threading the boolean into the dispatch
/// pipeline.
pub fn header_opts_out(headers: &http::HeaderMap) -> bool {
    headers
        .get(CAPTURE_CONTENT_HEADER)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("false"))
}

/// Attach the [`CaptureContentOptOut`] marker to a request's extensions.
/// Idempotent — inserting the same unit-struct type twice leaves a single
/// marker in place.
pub fn attach_opt_out(extensions: &mut http::Extensions) {
    extensions.insert(CaptureContentOptOut);
}

/// Returns `true` when the marker is present in the supplied request
/// extensions. Callers thread `&Parts.extensions` (or
/// `&Request.extensions()`) into here from wherever the request is in
/// scope.
pub fn is_content_suppressed_in(extensions: &http::Extensions) -> bool {
    extensions.get::<CaptureContentOptOut>().is_some()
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
    fn marker_round_trips_through_extensions() {
        let mut ext = http::Extensions::new();
        attach_opt_out(&mut ext);
        assert!(is_content_suppressed_in(&ext));
    }

    #[test]
    fn empty_extensions_not_suppressed() {
        let ext = http::Extensions::new();
        assert!(!is_content_suppressed_in(&ext));
    }

    #[test]
    fn attach_is_idempotent() {
        let mut ext = http::Extensions::new();
        attach_opt_out(&mut ext);
        attach_opt_out(&mut ext);
        assert!(is_content_suppressed_in(&ext));
    }
}
