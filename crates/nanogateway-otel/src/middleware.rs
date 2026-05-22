//! HTTP-trace middleware: creates the outer `kind = SERVER` span per §8.2 of
//! the design doc.
//!
//! Mounted onto the axum router via [`axum::middleware::from_fn_with_state`].
//! For every inbound request the middleware:
//!
//! 1. Extracts an incoming W3C `traceparent` / `tracestate` (§9). When the
//!    caller is OTel-instrumented, the gateway's span becomes a child of the
//!    caller's trace; when absent, the span starts a new trace.
//! 2. Synthesizes `http.route = /{provider}` from the URL path. axum's
//!    `MatchedPath` is unhelpful for nanogateway because the router uses a
//!    catch-all; the provider is parsed by [`provider_route_segment`].
//! 3. Builds a `tracing` span with the §8.1 HTTP attribute set plus
//!    `otel.kind = "server"` and `otel.name = "{METHOD} /{provider}"`.
//!    `tracing-opentelemetry` translates the `otel.*` and `http.*` fields to
//!    OTel span attributes.
//! 4. Attaches an [`InFlightOtelOnlySpan`] (a [`TaskTracker`] token wrapped
//!    for the OTel `Context`) so [`crate::ObservabilityHandle::shutdown`]
//!    waits for in-flight spans to drain before flushing the exporter
//!    (§11.3). Descendants of this span — notably the parse-and-record
//!    background task arriving in PR 8 — inherit the token via OTel Context
//!    propagation.
//! 5. Honors `nanogateway-otel-capture-content: false` (§10.1). When the
//!    header is present and `false` (case-insensitive), attaches a
//!    [`crate::capture_content::CaptureContentOptOut`] marker to the
//!    request's [`http::Extensions`] so downstream code can read it back
//!    from `parts.extensions`, and records
//!    `nanogateway.otel.content_suppressed = true` on the SERVER span.
//!    Parsers (PR 7+) consult the marker before serializing
//!    `gen_ai.{input,output}.messages` etc. All `nanogateway-otel-*` headers
//!    are stripped from the request before it reaches the proxy handler so
//!    these gateway-internal controls never leak to upstream providers.
//! 6. After `next.run`, records `http.response.status_code` and maps a 5xx
//!    response to `otel.status_code = "ERROR"` (§8.3). 4xx is left at
//!    `Status::Unset` per spec — caller-driven errors aren't gateway errors.
//!
//! Outbound `traceparent` injection onto the upstream `reqwest` request is
//! the inner CLIENT span's job (PR 5).

use crate::capture_content::{INBOUND_HEADER_PREFIX, attach_opt_out, header_opts_out};
use crate::subscriber::InFlightOtelOnlySpan;
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use opentelemetry::propagation::{Extractor, TextMapPropagator};
use opentelemetry_sdk::propagation::TraceContextPropagator;
use std::sync::Arc;
use tokio_util::task::TaskTracker;
use tracing::{Instrument, Span, field};
use tracing_opentelemetry::OpenTelemetrySpanExt;

/// `tower::Layer` shared state: the [`TaskTracker`] from
/// [`crate::ObservabilityHandle::shutdown_tracker`]. Wrap into `axum::extract::State`
/// at mount time.
pub type HttpTraceState = Arc<TaskTracker>;

/// Axum middleware. Mount via:
/// ```ignore
/// let state: nanogateway_otel::HttpTraceState = Arc::clone(&handle.shutdown_tracker);
/// router.layer(axum::middleware::from_fn_with_state(state, http_trace_middleware))
/// ```
pub async fn http_trace_middleware(
    State(tracker): State<HttpTraceState>,
    mut request: Request,
    next: Next,
) -> Response {
    // ---- Pre-handler: extract context, synthesize route, build span ------
    let propagator = TraceContextPropagator::new();
    let extracted = propagator.extract(&HeaderExtractor(request.headers()));

    let method = request.method().clone();
    let route = synthesize_route(request.uri().path());
    let span_name = format!("{} {}", method.as_str(), route);
    let protocol_version = network_protocol_version(request.version());

    let host = request
        .headers()
        .get(http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let user_agent = request
        .headers()
        .get(http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    // §10.1 per-request opt-out: `nanogateway-otel-capture-content: false`
    // suppresses content recording for this request only. One-way — there is
    // no per-request opt-IN. The marker rides on the request's extensions
    // so downstream code can read it from `parts.extensions` wherever the
    // request is in scope; no OTel Context plumbing required.
    let suppress_content = header_opts_out(request.headers());
    if suppress_content {
        attach_opt_out(request.extensions_mut());
    }

    // Strip the gateway-internal `nanogateway-otel-*` control headers before
    // the request reaches the proxy handler — they are protocol between the
    // caller and this middleware and must not leak to upstream providers.
    strip_internal_headers(request.headers_mut());

    let span = tracing::info_span!(
        target: "nanogateway",
        "inbound_http",
        otel.kind = "server",
        otel.name = %span_name,
        otel.status_code = field::Empty,
        http.request.method = %method,
        http.route = %route,
        http.response.status_code = field::Empty,
        url.path = %request.uri().path(),
        url.query = request.uri().query().unwrap_or(""),
        url.scheme = request.uri().scheme_str().unwrap_or("http"),
        network.protocol.version = %protocol_version,
        server.address = field::Empty,
        user_agent.original = field::Empty,
        error.type = field::Empty,
        nanogateway.otel.content_suppressed = field::Empty,
    );

    if let Some(host) = host.as_deref() {
        // Strip optional port for `server.address` per HTTP semconv. Actual
        // port lives on `server.port` once we plumb it through (PR 5 — for
        // the outbound CLIENT span; the inbound port isn't useful since
        // axum already terminated TCP).
        span.record("server.address", parse_server_address(host));
    }
    if let Some(ua) = user_agent.as_deref() {
        span.record("user_agent.original", ua);
    }
    if suppress_content {
        span.record("nanogateway.otel.content_suppressed", true);
    }

    // Combine the extracted parent context with our InFlightOtelOnlySpan
    // (TaskTracker token) so descendant spans — including any background
    // task spawned during request handling — inherit the token. The
    // capture-content opt-out is *not* attached to the Context: it rides on
    // the request's extensions instead, so downstream code reads it from
    // `parts.extensions` rather than `Context::current()`.
    let token = InFlightOtelOnlySpan(tracker.token());
    let parent = extracted.with_value(token);
    // `set_parent` returns a Result on this `tracing` version (presumably
    // future-proofing for fallible parent assignment); ignore — there is no
    // recovery path if it fails, and the span just becomes a root.
    let _ = span.set_parent(parent);

    // ---- Run handler inside the span -------------------------------------
    let response = next.run(request).instrument(span.clone()).await;

    // ---- Post-handler: record status -------------------------------------
    record_response(&span, &response);

    response
}

/// Synthesize `http.route` from a request path. nanogateway's proxy router
/// uses a catch-all under `/v1/proxy/{*path}` so `MatchedPath` is empty;
/// extract the provider segment after the `/v1/proxy/` namespace prefix
/// (logic mirrored from `nanogateway::proxy::parse_provider_from_path`, not
/// shared, to avoid a nanogateway → nanogateway-otel circular dep).
///
/// Returns `/v1/proxy/{provider}` for proxy requests. For non-proxy paths
/// — the admin listener shares this middleware, so `/metrics` and the
/// `/v1/api_keys/*` family also flow through here — falls back to the
/// first path segment (`/metrics` → `/metrics`, `/v1/api_keys/...` → `/v1`)
/// so admin spans retain the same low-cardinality label they had before
/// the proxy was namespaced.
fn synthesize_route(path: &str) -> String {
    if let Some(provider) = provider_route_segment(path) {
        return format!("/v1/proxy/{provider}");
    }
    match first_path_segment(path) {
        Some(seg) => format!("/{seg}"),
        None => "/".to_owned(),
    }
}

/// Extract the provider segment from a proxy path of the form
/// `/v1/proxy/{provider}/...`. Returns `None` when the prefix is absent
/// or the provider slot is empty.
fn provider_route_segment(path: &str) -> Option<&str> {
    let trimmed = path.strip_prefix("/v1/proxy/")?;
    let provider = match trimmed.find('/') {
        Some(idx) => &trimmed[..idx],
        None => trimmed,
    };
    if provider.is_empty() {
        None
    } else {
        Some(provider)
    }
}

/// First non-empty path segment after the leading `/`. Used as the
/// non-proxy fallback for `synthesize_route` so the admin listener's
/// `/metrics` route keeps its label.
fn first_path_segment(path: &str) -> Option<&str> {
    let trimmed = path.strip_prefix('/')?;
    let seg = match trimmed.find('/') {
        Some(idx) => &trimmed[..idx],
        None => trimmed,
    };
    (!seg.is_empty()).then_some(seg)
}

/// Strip the optional port from a `Host` header value for `server.address`,
/// honoring bracketed IPv6 literals. Splitting naively on `:` corrupts
/// `[2001:db8::1]:3000` → `"[2001"` and `[::1]` → `"["`.
///
/// Bracketed IPv6: returns the address without brackets (`[::1]:3000` → `::1`).
/// Otherwise: returns the substring before the first `:` (or the whole input
/// if no port is present).
pub fn parse_server_address(host: &str) -> &str {
    if let Some(rest) = host.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            return &rest[..end];
        }
        // Malformed (no closing bracket); record as-is rather than mangle.
        return host;
    }
    match host.find(':') {
        Some(idx) => &host[..idx],
        None => host,
    }
}

/// Extract the explicit port from a `Host` header value, honoring bracketed
/// IPv6 literals. Returns `None` when no port is present (the caller is
/// expected to apply the scheme default — `80` / `443`).
///
/// Mirrors [`parse_server_address`]'s splitting rules: for non-bracketed
/// inputs, the first `:` is the host/port boundary.
pub fn parse_server_port(host: &str) -> Option<u16> {
    if let Some(rest) = host.strip_prefix('[') {
        let end = rest.find(']')?;
        return rest[end + 1..]
            .strip_prefix(':')
            .and_then(|p| p.parse::<u16>().ok());
    }
    host.split_once(':')
        .and_then(|(_, p)| p.parse::<u16>().ok())
}

/// Remove all headers whose name starts with [`INBOUND_HEADER_PREFIX`]
/// (`nanogateway-otel-`). These are gateway-internal controls and must not
/// be forwarded upstream. Header names are ASCII-case-insensitive per RFC
/// 7230 §3.2; `HeaderName::as_str` returns lowercase, so a `starts_with`
/// check is safe.
fn strip_internal_headers(headers: &mut http::HeaderMap) {
    let to_remove: Vec<http::HeaderName> = headers
        .keys()
        .filter(|name| name.as_str().starts_with(INBOUND_HEADER_PREFIX))
        .cloned()
        .collect();
    for name in to_remove {
        headers.remove(&name);
    }
}

/// Map `http::Version` to the OTel `network.protocol.version` format
/// (`1.1`, `2`, `3`, …) — the `Debug` impl produces `HTTP/1.1`, which the
/// semconv does not accept.
fn network_protocol_version(version: http::Version) -> &'static str {
    match version {
        http::Version::HTTP_09 => "0.9",
        http::Version::HTTP_10 => "1.0",
        http::Version::HTTP_11 => "1.1",
        http::Version::HTTP_2 => "2",
        http::Version::HTTP_3 => "3",
        // `http::Version` is non-exhaustive; fall back to Debug for any
        // future variant rather than silently mislabeling.
        _ => "unknown",
    }
}

/// Map response status onto the span. Per §8.3:
/// - 5xx → `otel.status_code = "ERROR"`, `error.type = "{status_code}"`
/// - 4xx → leave `Status::Unset` (caller error, not gateway error)
/// - else → leave `Status::Unset` (PR 3b's exporter wrapper rewrites to `Ok`
///   immediately before export, see §8.3)
fn record_response(span: &Span, response: &Response) {
    let status = response.status();
    span.record("http.response.status_code", status.as_u16());
    if status.is_server_error() {
        span.record("otel.status_code", "ERROR");
        span.record("error.type", status.as_str());
    }
}

// =============================================================================
// HeaderExtractor — adapts `http::HeaderMap` to OTel's `Extractor` trait.
// =============================================================================

struct HeaderExtractor<'a>(&'a http::HeaderMap);

impl Extractor for HeaderExtractor<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|v| v.to_str().ok())
    }

    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(http::HeaderName::as_str).collect()
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_segment_extracted() {
        assert_eq!(
            provider_route_segment("/v1/proxy/openai/v1/chat"),
            Some("openai")
        );
        assert_eq!(
            provider_route_segment("/v1/proxy/anthropic"),
            Some("anthropic")
        );
        assert_eq!(
            provider_route_segment("/v1/proxy/aws_bedrock/model/foo/converse"),
            Some("aws_bedrock")
        );
    }

    #[test]
    fn provider_segment_none_for_root() {
        assert_eq!(provider_route_segment("/v1/proxy/"), None);
        assert_eq!(provider_route_segment("/"), None);
        assert_eq!(provider_route_segment(""), None);
        assert_eq!(provider_route_segment("///"), None);
    }

    #[test]
    fn provider_segment_none_without_prefix() {
        // Legacy unprefixed paths are no longer recognized as proxy routes.
        assert_eq!(provider_route_segment("/openai/v1/chat"), None);
        assert_eq!(provider_route_segment("/anthropic"), None);
    }

    #[test]
    fn synthesize_route_proxy_examples() {
        assert_eq!(
            synthesize_route("/v1/proxy/openai/v1/chat/completions"),
            "/v1/proxy/openai"
        );
        assert_eq!(
            synthesize_route("/v1/proxy/anthropic/v1/messages"),
            "/v1/proxy/anthropic"
        );
    }

    #[test]
    fn synthesize_route_admin_fallback() {
        // Admin listener shares this middleware; non-proxy paths keep their
        // first-segment label so /metrics renders as /metrics.
        assert_eq!(synthesize_route("/metrics"), "/metrics");
        assert_eq!(synthesize_route("/v1/api_keys/list"), "/v1");
        assert_eq!(synthesize_route("/"), "/");
        assert_eq!(synthesize_route(""), "/");
    }

    #[test]
    fn header_extractor_returns_value() {
        let mut headers = http::HeaderMap::new();
        headers.insert(
            "traceparent",
            http::HeaderValue::from_static(
                "00-aabbccddeeff00112233445566778899-0011223344556677-01",
            ),
        );
        let extractor = HeaderExtractor(&headers);
        assert_eq!(
            extractor.get("traceparent"),
            Some("00-aabbccddeeff00112233445566778899-0011223344556677-01")
        );
        assert!(extractor.get("missing").is_none());
        assert!(extractor.keys().contains(&"traceparent"));
    }

    #[test]
    fn parse_server_address_strips_ipv4_port() {
        assert_eq!(parse_server_address("example.com:8080"), "example.com");
        assert_eq!(parse_server_address("example.com"), "example.com");
        assert_eq!(parse_server_address("10.1.2.80:443"), "10.1.2.80");
        assert_eq!(parse_server_address("10.1.2.80"), "10.1.2.80");
    }

    #[test]
    fn parse_server_address_handles_ipv6() {
        assert_eq!(parse_server_address("[2001:db8::1]:3000"), "2001:db8::1");
        assert_eq!(parse_server_address("[2001:db8::1]"), "2001:db8::1");
        assert_eq!(parse_server_address("[::1]:8080"), "::1");
        assert_eq!(parse_server_address("[::1]"), "::1");
    }

    #[test]
    fn parse_server_address_malformed_ipv6_unchanged() {
        // No closing bracket — record verbatim rather than slice into bytes.
        assert_eq!(parse_server_address("[2001:db8::1"), "[2001:db8::1");
    }

    #[test]
    fn parse_server_port_extracts_ipv4_port() {
        assert_eq!(parse_server_port("example.com:8080"), Some(8080));
        assert_eq!(parse_server_port("example.com"), None);
        assert_eq!(parse_server_port("10.1.2.80:443"), Some(443));
        assert_eq!(parse_server_port("10.1.2.80"), None);
    }

    #[test]
    fn parse_server_port_handles_ipv6() {
        assert_eq!(parse_server_port("[2001:db8::1]:3000"), Some(3000));
        assert_eq!(parse_server_port("[2001:db8::1]"), None);
        assert_eq!(parse_server_port("[::1]:8080"), Some(8080));
        assert_eq!(parse_server_port("[::1]"), None);
    }

    #[test]
    fn parse_server_port_malformed_or_unparseable_returns_none() {
        assert_eq!(parse_server_port("[2001:db8::1"), None);
        assert_eq!(parse_server_port("example.com:not-a-port"), None);
    }

    #[test]
    fn network_protocol_version_matches_semconv() {
        assert_eq!(network_protocol_version(http::Version::HTTP_09), "0.9");
        assert_eq!(network_protocol_version(http::Version::HTTP_10), "1.0");
        assert_eq!(network_protocol_version(http::Version::HTTP_11), "1.1");
        assert_eq!(network_protocol_version(http::Version::HTTP_2), "2");
        assert_eq!(network_protocol_version(http::Version::HTTP_3), "3");
    }

    #[test]
    fn strip_internal_headers_removes_prefixed_only() {
        let mut headers = http::HeaderMap::new();
        headers.insert(
            "nanogateway-otel-capture-content",
            http::HeaderValue::from_static("false"),
        );
        headers.insert(
            "Nanogateway-Otel-Future-Knob",
            http::HeaderValue::from_static("x"),
        );
        headers.insert("authorization", http::HeaderValue::from_static("Bearer x"));
        headers.insert("content-type", http::HeaderValue::from_static("text/plain"));

        strip_internal_headers(&mut headers);

        assert!(!headers.contains_key("nanogateway-otel-capture-content"));
        assert!(!headers.contains_key("nanogateway-otel-future-knob"));
        assert!(headers.contains_key("authorization"));
        assert!(headers.contains_key("content-type"));
    }

    #[test]
    fn header_extractor_skips_non_ascii() {
        let mut headers = http::HeaderMap::new();
        headers.insert(
            "x-binary",
            http::HeaderValue::from_bytes(&[0xff, 0xfe]).unwrap(),
        );
        let extractor = HeaderExtractor(&headers);
        assert!(extractor.get("x-binary").is_none());
    }
}
