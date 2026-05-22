//! Cache-key construction.
//!
//! Key = `nanogateway:cache:<sha256-hex>(method \0 url \0 sorted_filtered_headers \0 body)`.
//!
//! - `method` is the outbound HTTP method (`GET`, `POST`, ...). Included so
//!   `(url, headers, body)` triples that match across distinct methods do not
//!   collide — proxy routes accept `any(...)`, so the method is part of the
//!   request's identity.
//! - `url` is the final outbound upstream URL, including scheme, host, path,
//!   and query string.
//! - Header filtering: see [`CACHE_KEY_HEADER_DENYLIST`]. Remaining headers
//!   are lowercased, sorted by (name, value) byte order, and joined as
//!   `name:value` with `\n` between entries. Multi-valued headers contribute
//!   one entry per value.
//! - `body` is the raw outbound request body bytes (post-rewrite, post-signing).
//!
//! The `\0` separators are intentionally outside any byte that can appear
//! inside an HTTP method token, header name (RFC 7230 token), or URL, so
//! concatenation collisions cannot be engineered.

use http::{HeaderMap, Method};
use sha2::{Digest, Sha256};

/// Valkey key namespace for cache entries. Mirrors the rate-limiter's
/// `KEY_PREFIX`-style approach so an operator running `KEYS nanogateway:*`
/// sees the gateway's footprint at a glance.
pub const CACHE_KEY_PREFIX: &str = "nanogateway:cache:";

/// Headers excluded from the cache key. Two reasons to exclude a header:
///
/// 1. **Per-request dynamism kills hit rate.** `traceparent` / `x-request-id`
///    change every request; `date` is set per-request by the HTTP client;
///    SigV4-adjacent `x-amz-date` / `x-amz-content-sha256` /
///    `x-amz-security-token` are timestamped or body-derived.
/// 2. **Transport-shaped headers aren't semantic input.** `host` and
///    `content-length` are determined by the outbound URL and body.
///
/// `authorization` is intentionally **not** on this list. In the default
/// configuration (`auth.required = true`, or a provider credential is set)
/// `filter_proxy_headers` strips the inbound `authorization` before the cache
/// key is built and the gateway-injected credential lands *after* the key is
/// built, so `authorization` simply isn't present at key-build time and
/// including or excluding it yields the same hit rate. In BYO-key mode
/// (`auth.required = false` with no provider credential) the caller's
/// `authorization` passes through to the upstream, and keying on it is what
/// prevents one tenant from receiving another tenant's cached response.
/// SigV4 client-signed BYO traffic effectively becomes uncacheable as a
/// result (signatures are per-request) — the correct outcome, since pooling
/// across AWS principals would have the same cross-tenant problem.
pub const CACHE_KEY_HEADER_DENYLIST: &[&str] = &[
    // Dynamic SigV4 metadata: timestamp / body-derived / scoped to a session.
    "x-amz-date",
    "x-amz-content-sha256",
    "x-amz-security-token",
    // Per-request tracing / correlation.
    "traceparent",
    "tracestate",
    "x-request-id",
    "x-correlation-id",
    // Inbound-only bypass header — never reaches upstream, but defensively
    // exclude in case a future change starts forwarding it.
    "nanogateway-disable-caching",
    // Transport-shaped, set by the HTTP client.
    "host",
    "content-length",
    "date",
];

/// Compute the Valkey key for an outbound upstream request.
///
/// `method` is the outbound HTTP method. `url` is the final outbound URL.
/// `headers` is the final outbound `HeaderMap` (post-filter,
/// post-credential-injection, post-SigV4-signing). `body` is the outbound
/// request body bytes.
pub fn build_cache_key(method: &Method, url: &str, headers: &HeaderMap, body: &[u8]) -> String {
    let mut entries: Vec<(String, &[u8])> = Vec::with_capacity(headers.len());
    for (name, value) in headers {
        let lower = name.as_str().to_ascii_lowercase();
        if CACHE_KEY_HEADER_DENYLIST.iter().any(|d| *d == lower) {
            continue;
        }
        entries.push((lower, value.as_bytes()));
    }
    // Stable sort by name only. Sorting by `(name, value)` would reorder
    // values within a multi-valued header (e.g. multiple `set-cookie` or
    // `accept` entries), which can be semantically meaningful and would
    // make the key sensitive to value ordering that the upstream actually
    // sees in `HeaderMap` insertion order.
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut hasher = Sha256::new();
    hasher.update(method.as_str().as_bytes());
    hasher.update(b"\0");
    hasher.update(url.as_bytes());
    hasher.update(b"\0");
    for (name, value) in &entries {
        hasher.update(name.as_bytes());
        hasher.update(b"\0");
        hasher.update(value);
        hasher.update(b"\0");
    }
    hasher.update(body);

    let digest = hasher.finalize();
    let mut out = String::with_capacity(CACHE_KEY_PREFIX.len() + digest.len() * 2);
    out.push_str(CACHE_KEY_PREFIX);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::header::HeaderValue;

    fn hm(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (k, v) in pairs {
            map.append(
                http::HeaderName::from_bytes(k.as_bytes()).expect("valid header name"),
                HeaderValue::from_bytes(v.as_bytes()).expect("valid header value"),
            );
        }
        map
    }

    #[test]
    fn same_input_yields_same_key() {
        let url = "https://api.openai.com/v1/chat/completions";
        let h = hm(&[("content-type", "application/json"), ("accept", "*/*")]);
        let body = br#"{"model":"gpt-5","messages":[]}"#;
        assert_eq!(
            build_cache_key(&Method::POST, url, &h, body),
            build_cache_key(&Method::POST, url, &h, body)
        );
    }

    #[test]
    fn key_starts_with_namespace_and_has_sha256_length() {
        let key = build_cache_key(&Method::POST, "https://x", &HeaderMap::new(), b"");
        assert!(key.starts_with(CACHE_KEY_PREFIX));
        assert_eq!(key.len(), CACHE_KEY_PREFIX.len() + 64);
    }

    #[test]
    fn different_body_changes_key() {
        let url = "https://api.openai.com/v1/chat/completions";
        let h = HeaderMap::new();
        assert_ne!(
            build_cache_key(&Method::POST, url, &h, b"{\"a\":1}"),
            build_cache_key(&Method::POST, url, &h, b"{\"a\":2}"),
        );
    }

    #[test]
    fn different_url_changes_key() {
        let h = HeaderMap::new();
        assert_ne!(
            build_cache_key(
                &Method::POST,
                "https://api.openai.com/v1/chat/completions",
                &h,
                b""
            ),
            build_cache_key(
                &Method::POST,
                "https://api.anthropic.com/v1/messages",
                &h,
                b""
            ),
        );
    }

    #[test]
    fn different_method_changes_key() {
        let url = "https://api.openai.com/v1/chat/completions";
        let h = HeaderMap::new();
        let body = b"{}";
        assert_ne!(
            build_cache_key(&Method::GET, url, &h, body),
            build_cache_key(&Method::POST, url, &h, body),
        );
    }

    #[test]
    fn authorization_header_difference_changes_key() {
        let url = "https://api.openai.com/v1/chat/completions";
        let body = b"{}";
        let h1 = hm(&[("authorization", "Bearer sk-aaaa")]);
        let h2 = hm(&[("authorization", "Bearer sk-bbbb")]);
        assert_ne!(
            build_cache_key(&Method::POST, url, &h1, body),
            build_cache_key(&Method::POST, url, &h2, body)
        );
    }

    #[test]
    fn traceparent_difference_does_not_change_key() {
        let url = "https://api.openai.com/v1/chat/completions";
        let body = b"{}";
        let h1 = hm(&[("traceparent", "00-aaaa-bbbb-01")]);
        let h2 = hm(&[("traceparent", "00-cccc-dddd-01")]);
        assert_eq!(
            build_cache_key(&Method::POST, url, &h1, body),
            build_cache_key(&Method::POST, url, &h2, body)
        );
    }

    #[test]
    fn aws_sigv4_dynamic_headers_excluded() {
        let url = "https://bedrock-runtime.us-east-1.amazonaws.com/model/foo/converse";
        let body = b"{}";
        let h1 = hm(&[
            ("x-amz-date", "20260101T000000Z"),
            ("x-amz-content-sha256", "abc"),
        ]);
        let h2 = hm(&[
            ("x-amz-date", "20260102T000000Z"),
            ("x-amz-content-sha256", "def"),
        ]);
        assert_eq!(
            build_cache_key(&Method::POST, url, &h1, body),
            build_cache_key(&Method::POST, url, &h2, body)
        );
    }

    #[test]
    fn semantic_header_difference_changes_key() {
        let url = "https://api.anthropic.com/v1/messages";
        let body = b"{}";
        let h1 = hm(&[("anthropic-version", "2023-06-01")]);
        let h2 = hm(&[("anthropic-version", "2024-10-01")]);
        assert_ne!(
            build_cache_key(&Method::POST, url, &h1, body),
            build_cache_key(&Method::POST, url, &h2, body)
        );
    }

    #[test]
    fn header_order_does_not_change_key() {
        let url = "https://x";
        let body = b"{}";
        let h1 = hm(&[("a", "1"), ("b", "2")]);
        let h2 = hm(&[("b", "2"), ("a", "1")]);
        assert_eq!(
            build_cache_key(&Method::POST, url, &h1, body),
            build_cache_key(&Method::POST, url, &h2, body)
        );
    }

    #[test]
    fn multi_valued_header_order_changes_key() {
        // Two entries with the same name, in opposite insertion order,
        // must hash to different keys: the underlying upstream sees the
        // values in HeaderMap insertion order, so the key has to reflect
        // that. (A `(name, value)` sort would have collapsed them.)
        let url = "https://x";
        let body = b"{}";
        let h1 = hm(&[("accept", "text/plain"), ("accept", "application/json")]);
        let h2 = hm(&[("accept", "application/json"), ("accept", "text/plain")]);
        assert_ne!(
            build_cache_key(&Method::POST, url, &h1, body),
            build_cache_key(&Method::POST, url, &h2, body)
        );
    }

    #[test]
    fn header_name_case_does_not_change_key() {
        let url = "https://x";
        let body = b"{}";
        let h1 = hm(&[("Content-Type", "application/json")]);
        let h2 = hm(&[("content-type", "application/json")]);
        assert_eq!(
            build_cache_key(&Method::POST, url, &h1, body),
            build_cache_key(&Method::POST, url, &h2, body)
        );
    }
}
