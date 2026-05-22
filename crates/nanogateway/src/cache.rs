//! Inference response cache runtime.
//!
//! Three responsibilities, mirroring [`crate::rate_limiting`]:
//!
//! 1. [`init`] — wraps the Valkey backend in a [`CacheManager`] held by
//!    [`crate::proxy::AppState`]; returns `Ok(None)` when caching is
//!    disabled so the proxy hot path can skip every cache hook entirely.
//!
//! 2. [`lookup`] — runs on the request path *before* the rate-limit
//!    pre-check, so cache hits do not debit `requests_per_X` /
//!    `tokens_per_X` buckets. The caller passes a `build_key` closure
//!    that is invoked lazily, only after the cheap eligibility checks
//!    pass; the disabled-cache hot path never hashes the request body
//!    or sorts headers. Returns a [`CacheDecision`] that the caller
//!    pattern-matches on:
//!    - `Hit` short-circuits past upstream entirely.
//!    - `Miss` carries the built key and proceeds to upstream; the
//!      caller may populate the cache after the response forwards.
//!    - `Skip` proceeds to upstream and explicitly does *not* populate
//!      the cache (caching disabled for this request or globally).
//!    - `Error` is treated as `Miss` by the caller but is counted
//!      separately for alerting.
//!
//! 3. [`store`] — populated from the post-flight tee task in
//!    [`crate::upstream::commit_attempt`]. Backgrounded so cache writes
//!    never add latency to the response path.
//!
//! Cache decisions emit a single counter
//! (`nanogateway_cache_decisions_total{outcome=...}`) on every code path —
//! `hit`, `miss`, `skip`, `error` — so an operator can alert on cache-rate
//! regressions or backend availability.

use std::collections::HashSet;
use std::sync::Arc;

use axum::body::Body;
use axum::response::Response;
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use metrics::counter;
use nanogateway_cache::{CacheBackend, CacheBackendError, CacheEntry, ValkeyCacheBackend};
use nanogateway_config::{CacheConfig, SpecialRouteKind};
use thiserror::Error;

use crate::valkey::SharedValkey;

/// Inbound HTTP header a client can set to bypass caching for one request.
/// Set to `"1"` to skip both reads and writes; any other value (or absence)
/// leaves caching active.
pub const DISABLE_HEADER: &str = "nanogateway-disable-caching";

/// All `SpecialRouteKind`s that represent an inference request and are
/// therefore eligible for caching by default. Mirrors the `SpecialRoute`
/// enum variants. When `CacheConfig::special_routes` is `None`, this set
/// is used; an explicit list in TOML overrides.
const ALL_INFERENCE_KINDS: &[SpecialRouteKind] = &[
    SpecialRouteKind::AnthropicV1Messages,
    SpecialRouteKind::AwsBedrockConverse,
    SpecialRouteKind::AwsBedrockConverseStream,
    SpecialRouteKind::AwsBedrockInvokeModel,
    SpecialRouteKind::AwsBedrockInvokeModelWithResponseStream,
    SpecialRouteKind::GcpVertexV1ModelsGenerateContent,
    SpecialRouteKind::GcpVertexV1ModelsStreamGenerateContent,
    SpecialRouteKind::GcpVertexV1ModelsRawPredictAnthropic,
    SpecialRouteKind::GcpVertexV1ModelsStreamRawPredictAnthropic,
    SpecialRouteKind::GoogleV1betaModelsGenerateContent,
    SpecialRouteKind::GoogleV1betaModelsStreamGenerateContent,
    SpecialRouteKind::OpenaiV1ChatCompletions,
    SpecialRouteKind::OpenaiV1Embeddings,
    SpecialRouteKind::OpenaiV1Responses,
];

/// Runtime cache manager. Holds the Valkey backend, the resolved set of
/// cacheable special-route kinds, and the per-entry TTL.
pub struct CacheManager<B: CacheBackend> {
    backend: B,
    allowed_kinds: HashSet<SpecialRouteKind>,
    ttl_s: u64,
}

impl<B: CacheBackend> CacheManager<B> {
    /// Whether a given special-route kind is configured to be cached.
    pub fn is_kind_cacheable(&self, kind: SpecialRouteKind) -> bool {
        self.allowed_kinds.contains(&kind)
    }

    /// TTL applied to every `put`.
    pub fn ttl_s(&self) -> u64 {
        self.ttl_s
    }

    /// Read a cache entry. Errors are mapped to `Ok(None)` so callers
    /// can fail open — the error itself is reflected via the
    /// `nanogateway_cache_decisions_total{outcome="error"}` counter
    /// inside [`lookup`].
    pub async fn get(&self, key: &str) -> Result<Option<CacheEntry>, CacheBackendError> {
        self.backend.get(key).await
    }

    /// Write a cache entry with the configured TTL.
    pub async fn put(&self, key: &str, entry: &CacheEntry) -> Result<(), CacheBackendError> {
        self.backend.put(key, entry, self.ttl_s).await
    }
}

/// Live runtime handle, shared with [`crate::proxy::AppState`].
pub type CacheRuntime = Arc<CacheManager<ValkeyCacheBackend>>;

#[derive(Debug, Error)]
pub enum CacheInitError {
    /// `[cache] enabled = true` but the gateway's shared Valkey connection
    /// wasn't initialized. In practice unreachable —
    /// `valkey::connect_shared` opens the connection whenever caching is
    /// enabled — but surfaced explicitly so a startup-ordering regression
    /// fails loudly instead of silently disabling caching.
    #[error(
        "`[cache] enabled = true` but no shared Valkey connection was provided; \
         this is a startup-ordering bug (call `valkey::connect_shared` first)"
    )]
    NoSharedConnection,
}

/// Build the cache runtime over the shared Valkey connection. Returns
/// `Ok(None)` when caching is disabled so the proxy hot path can skip the
/// lookup and store hooks entirely.
pub fn init(
    config: &CacheConfig,
    shared: Option<&SharedValkey>,
) -> Result<Option<CacheRuntime>, CacheInitError> {
    if !config.enabled {
        return Ok(None);
    }
    let shared = shared.ok_or(CacheInitError::NoSharedConnection)?;
    let backend = ValkeyCacheBackend::from_shared(shared.conn.clone(), shared.command_timeout_ms);

    // `None` in TOML means "every inference kind"; an explicit (possibly
    // empty) list overrides. Resolved here once at startup; the per-request
    // hot path does a single `HashSet` lookup.
    let allowed_kinds: HashSet<SpecialRouteKind> = match &config.special_routes {
        None => ALL_INFERENCE_KINDS.iter().copied().collect(),
        Some(list) => list.iter().copied().collect(),
    };

    Ok(Some(Arc::new(CacheManager {
        backend,
        allowed_kinds,
        ttl_s: config.ttl_s,
    })))
}

/// Decision returned by [`lookup`].
pub enum CacheDecision {
    /// Cache hit. Caller short-circuits the upstream send and returns the
    /// cached response. Already counted toward `outcome="hit"`.
    Hit(CacheEntry),
    /// Cache miss; caller proceeds to upstream. May still populate the
    /// cache via [`store`] after the response forwards (`should_store`).
    /// The `key` is carried here (rather than threaded separately) so it
    /// only exists when we actually built it — the `Skip` path stays
    /// allocation-free.
    Miss { key: String, should_store: bool },
    /// Caching skipped entirely (disabled globally, route not in
    /// allowlist, or bypass header). Caller proceeds to upstream and
    /// does *not* populate the cache.
    Skip,
    /// Backend error — treated as miss by the caller but counted under a
    /// distinct outcome so operators can alert on cache-backend health.
    Error,
}

/// Returns `true` when the inbound request set
/// [`DISABLE_HEADER`] to the literal value `"1"`. Any other value (including
/// absence) leaves caching active.
pub fn is_disabled_by_header(headers: &HeaderMap) -> bool {
    headers
        .get(DISABLE_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim() == "1")
        .unwrap_or(false)
}

/// Run the pre-upstream cache lookup. Always emits exactly one
/// `nanogateway_cache_decisions_total` increment so the counter sum matches
/// the cache-eligible request count.
///
/// `build_key` is invoked lazily — only after the cheap eligibility checks
/// (runtime present, kind cacheable, bypass header absent) pass. This keeps
/// the disabled-cache / non-cacheable hot path near zero overhead: building
/// the key hashes the full request body and sorts every header, which would
/// otherwise be wasted work on every request when caching is off.
pub async fn lookup<F>(
    runtime: Option<&CacheRuntime>,
    kind: Option<SpecialRouteKind>,
    inbound_headers: &HeaderMap,
    build_key: F,
) -> CacheDecision
where
    F: FnOnce() -> String,
{
    let Some(manager) = runtime else {
        counter!("nanogateway_cache_decisions_total", "outcome" => "skip").increment(1);
        return CacheDecision::Skip;
    };
    // No matched special route → caching never applies. The proxy
    // catch-all and untyped routes fall here.
    let Some(kind) = kind else {
        counter!("nanogateway_cache_decisions_total", "outcome" => "skip").increment(1);
        return CacheDecision::Skip;
    };
    if !manager.is_kind_cacheable(kind) {
        counter!("nanogateway_cache_decisions_total", "outcome" => "skip").increment(1);
        return CacheDecision::Skip;
    }
    if is_disabled_by_header(inbound_headers) {
        counter!("nanogateway_cache_decisions_total", "outcome" => "skip").increment(1);
        return CacheDecision::Skip;
    }

    let key = build_key();
    match manager.get(&key).await {
        Ok(Some(entry)) => {
            counter!("nanogateway_cache_decisions_total", "outcome" => "hit").increment(1);
            CacheDecision::Hit(entry)
        }
        Ok(None) => {
            counter!("nanogateway_cache_decisions_total", "outcome" => "miss").increment(1);
            CacheDecision::Miss {
                key,
                should_store: true,
            }
        }
        Err(e) => {
            counter!("nanogateway_cache_decisions_total", "outcome" => "error").increment(1);
            tracing::warn!("cache backend GET failed; falling open to upstream: {e}");
            CacheDecision::Error
        }
    }
}

/// Background cache write. Logs and counts on failure but never propagates
/// — the response has already been forwarded to the client.
pub async fn store(runtime: Option<CacheRuntime>, key: String, entry: CacheEntry) {
    let Some(manager) = runtime else {
        return;
    };
    if let Err(e) = manager.put(&key, &entry).await {
        counter!("nanogateway_cache_decisions_total", "outcome" => "error").increment(1);
        tracing::warn!("cache backend SET failed: {e}");
    }
}

/// Headers stripped before forwarding a cached response back to the
/// client. The bearer/SigV4 headers were already filtered out before the
/// cached body was serialized (we only cache filtered outbound headers),
/// but a defensive pass here covers upstreams that surface things like
/// `set-cookie` we should never replay across requesters, and transport
/// shapes (`content-length`, hop-by-hop) that the new connection will set
/// itself.
const CACHE_HIT_HEADER_REDACT: &[&str] = &[
    "set-cookie",
    "set-cookie2",
    "content-length",
    "transfer-encoding",
    "connection",
    "keep-alive",
    "trailer",
    "upgrade",
    "proxy-authenticate",
    "proxy-authorization",
];

/// Build the axum `Response` that fronts a cache hit. Strips
/// session-carrying / transport-shaped headers from the cached entry and
/// reconstructs the original status.
pub fn response_from_hit(entry: CacheEntry) -> Response {
    let CacheEntry {
        status,
        headers,
        body,
    } = entry;

    let mut builder = Response::builder().status(status);

    for (name, value) in &headers {
        if CACHE_HIT_HEADER_REDACT
            .iter()
            .any(|h| h.eq_ignore_ascii_case(name))
        {
            continue;
        }
        let Ok(header_name) = HeaderName::from_bytes(name.as_bytes()) else {
            continue;
        };
        let Ok(header_value) = HeaderValue::from_bytes(value) else {
            continue;
        };
        builder = builder.header(header_name, header_value);
    }

    builder.body(Body::from(body)).unwrap_or_else(|_| {
        // Constructing the response only fails on invalid header bytes,
        // which we already filtered for above. Fall through to an empty
        // 500 rather than panicking.
        let mut resp = Response::new(Body::empty());
        *resp.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
        resp
    })
}

/// Re-export the key builder so call sites can `use crate::cache::build_cache_key`
/// rather than threading the cache crate everywhere.
pub use nanogateway_cache::build_cache_key as build_key;

#[cfg(test)]
mod tests {
    use super::*;

    fn hm(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (k, v) in pairs {
            map.append(
                HeaderName::from_bytes(k.as_bytes()).expect("valid"),
                HeaderValue::from_bytes(v.as_bytes()).expect("valid"),
            );
        }
        map
    }

    #[test]
    fn is_disabled_by_header_true_only_on_literal_one() {
        assert!(is_disabled_by_header(&hm(&[(DISABLE_HEADER, "1")])));
        assert!(is_disabled_by_header(&hm(&[(DISABLE_HEADER, " 1 ")])));
        assert!(!is_disabled_by_header(&hm(&[(DISABLE_HEADER, "true")])));
        assert!(!is_disabled_by_header(&hm(&[(DISABLE_HEADER, "0")])));
        assert!(!is_disabled_by_header(&hm(&[])));
    }

    #[test]
    fn response_from_hit_renders_status_and_filtered_headers() {
        let entry = CacheEntry {
            status: 200,
            headers: vec![
                ("content-type".to_owned(), b"application/json".to_vec()),
                ("x-vendor".to_owned(), b"openai".to_vec()),
                ("set-cookie".to_owned(), b"sess=abc".to_vec()),
            ],
            body: b"{}".to_vec(),
        };
        let resp = response_from_hit(entry);
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get("content-type").unwrap(),
            "application/json",
        );
        assert_eq!(resp.headers().get("x-vendor").unwrap(), "openai");
        // Cookies are not replayed on cache hits.
        assert!(resp.headers().get("set-cookie").is_none());
    }

    #[tokio::test]
    async fn lookup_no_runtime_returns_skip() {
        let called = std::sync::atomic::AtomicBool::new(false);
        let decision = lookup(
            None,
            Some(SpecialRouteKind::OpenaiV1ChatCompletions),
            &hm(&[]),
            || {
                called.store(true, std::sync::atomic::Ordering::SeqCst);
                "nanogateway:cache:x".to_owned()
            },
        )
        .await;
        assert!(matches!(decision, CacheDecision::Skip));
        // The whole point of the closure: don't pay key construction cost
        // when caching is globally disabled.
        assert!(
            !called.load(std::sync::atomic::Ordering::SeqCst),
            "build_key must not run on the Skip path"
        );
    }

    #[tokio::test]
    async fn lookup_no_kind_returns_skip_without_building_key() {
        let called = std::sync::atomic::AtomicBool::new(false);
        let decision = lookup(None, None, &hm(&[]), || {
            called.store(true, std::sync::atomic::Ordering::SeqCst);
            String::new()
        })
        .await;
        assert!(matches!(decision, CacheDecision::Skip));
        assert!(!called.load(std::sync::atomic::Ordering::SeqCst));
    }

    // `build_cache_key` lives in the `nanogateway-cache` crate and is
    // already unit-tested there; this re-export here is exercised by the
    // call sites in `crate::upstream`.
    #[test]
    fn build_key_is_reachable_via_reexport() {
        let _ = build_key(&http::Method::POST, "https://x", &HeaderMap::new(), b"");
    }
}
