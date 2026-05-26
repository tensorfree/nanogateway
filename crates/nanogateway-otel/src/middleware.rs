//! Tracing/OTel utilities consumed by the gateway router and dispatch
//! handlers: header sanitization, `http.route` synthesis, and `server.*`
//! parsing helpers.
//!
//! SERVER-span creation is provided by `tensorzero-otel`'s
//! `apply_top_level_otel_http_trace_layer`; the §10.1 capture-content
//! marker + outbound header strip live in the gateway binary's
//! `proxy_request_middleware`. This module only owns the primitives
//! those layers compose.

use crate::capture_content::INBOUND_HEADER_PREFIX;

/// Synthesize `http.route` from a request path. nanogateway's proxy router
/// uses catch-alls under `/v1/proxy/{*path}` and `/v1/gateway/{*path}` so
/// `MatchedPath` is the uninformative template; extract the provider (or
/// schema) segment after the namespace prefix.
///
/// Returns `/v1/proxy/{provider}` for proxy passthrough requests and
/// `/v1/gateway/{provider}` for gateway-schema requests. For non-proxy
/// paths — the admin listener shares this middleware, so `/metrics` and
/// the `/v1/api_keys/*` family also flow through here — falls back to
/// the first path segment (`/metrics` → `/metrics`, `/v1/api_keys/...` →
/// `/v1`) so admin spans retain a low-cardinality label.
pub fn synthesize_route(path: &str) -> String {
    if let Some(provider) = namespace_provider_segment(path, "/v1/proxy/") {
        return format!("/v1/proxy/{provider}");
    }
    if let Some(provider) = namespace_provider_segment(path, "/v1/gateway/") {
        return format!("/v1/gateway/{provider}");
    }
    match first_path_segment(path) {
        Some(seg) => format!("/{seg}"),
        None => "/".to_owned(),
    }
}

/// Extract the provider/schema segment from a path of the form
/// `{prefix}{segment}/...`. Returns `None` when the prefix is absent
/// or the segment slot is empty.
fn namespace_provider_segment<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    let trimmed = path.strip_prefix(prefix)?;
    let segment = match trimmed.find('/') {
        Some(idx) => &trimmed[..idx],
        None => trimmed,
    };
    if segment.is_empty() {
        None
    } else {
        Some(segment)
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
/// (`nanogateway-otel-`). These are gateway-internal controls and must not be
/// forwarded upstream. Header names are ASCII-case-insensitive per RFC 7230
/// §3.2; `HeaderName::as_str` returns lowercase, so a `starts_with` check is
/// safe.
pub fn strip_internal_headers(headers: &mut http::HeaderMap) {
    let to_remove: Vec<http::HeaderName> = headers
        .keys()
        .filter(|name| name.as_str().starts_with(INBOUND_HEADER_PREFIX))
        .cloned()
        .collect();
    for name in to_remove {
        headers.remove(&name);
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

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
    fn synthesize_route_proxy_examples() {
        assert_eq!(
            synthesize_route("/v1/proxy/openai/v1/chat/completions"),
            "/v1/proxy/openai",
        );
        assert_eq!(
            synthesize_route("/v1/proxy/anthropic/v1/messages"),
            "/v1/proxy/anthropic",
        );
        // No trailing segment after the provider.
        assert_eq!(synthesize_route("/v1/proxy/openai"), "/v1/proxy/openai");
    }

    #[test]
    fn synthesize_route_gateway_examples() {
        assert_eq!(
            synthesize_route("/v1/gateway/openai/v1/chat/completions"),
            "/v1/gateway/openai",
        );
        assert_eq!(
            synthesize_route("/v1/gateway/anthropic/v1/messages"),
            "/v1/gateway/anthropic",
        );
        assert_eq!(
            synthesize_route("/v1/gateway/aws_bedrock/model/foo/converse"),
            "/v1/gateway/aws_bedrock",
        );
        // No trailing segment after the schema.
        assert_eq!(synthesize_route("/v1/gateway/openai"), "/v1/gateway/openai");
    }

    #[test]
    fn synthesize_route_admin_fallback() {
        assert_eq!(synthesize_route("/metrics"), "/metrics");
        assert_eq!(synthesize_route("/v1/api_keys/list"), "/v1");
        assert_eq!(synthesize_route("/"), "/");
        assert_eq!(synthesize_route(""), "/");
    }

    #[test]
    fn synthesize_route_empty_provider_falls_back() {
        // `/v1/proxy/` and `/v1/gateway/` with no segment — both fall
        // through to the first-path-segment branch.
        assert_eq!(synthesize_route("/v1/proxy/"), "/v1");
        assert_eq!(synthesize_route("/v1/gateway/"), "/v1");
    }
}
