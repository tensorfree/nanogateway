use std::sync::Arc;

use axum::{
    Json,
    extract::{MatchedPath, Request, State},
    http::{self, HeaderName, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use chrono::Utc;
use moka::sync::Cache;
use serde_json::{Value, json};
use tracing::{Instrument, field::Empty};

use crate::{
    key::{TensorZeroApiKey, TensorZeroAuthError},
    postgres::{AuthResult, KeyInfo},
};

/// Builds an error response body in either TensorZero or OpenAI format.
///
/// When `openai_format` is true, returns `{"error": {"message": "..."}}`.
/// When `openai_format` is false, returns `{"error": "..."}`.
///
/// If `error_json` is provided, includes structured error details.
fn build_error_response_body(
    message: &str,
    openai_format: bool,
    error_json: Option<Value>,
) -> Value {
    let mut body = if openai_format {
        json!({"error": {"message": message}})
    } else {
        json!({"error": message})
    };
    if let Some(error_json) = error_json {
        if openai_format {
            body["error"]["error_json"] = error_json.clone(); // DEPRECATED (#5821 / 2026.4+)
            body["error"]["tensorzero_error_json"] = error_json;
        } else {
            body["error_json"] = error_json;
        }
    }
    body
}

fn is_openai_compatible_route(matched_path: Option<&MatchedPath>, base_path: Option<&str>) -> bool {
    matched_path.is_some_and(|p| match base_path {
        Some(base) => p.as_str().starts_with(&format!("{base}/openai/v1")),
        None => p.as_str().starts_with("/openai/v1"),
    })
}

#[derive(Clone)]
pub struct TensorzeroAuthMiddlewareState(Arc<TensorzeroAuthMiddlewareStateInner>);

impl TensorzeroAuthMiddlewareState {
    pub fn new(inner: TensorzeroAuthMiddlewareStateInner) -> Self {
        Self(Arc::new(inner))
    }
}

pub struct TensorzeroAuthMiddlewareStateInner {
    /// Routes that should not require authentication
    /// We apply authentication to all routes *except* these ones, to make it difficult
    /// to accidentally skip running authentication on a route, especially if we later refactor
    /// how we build up our router.
    pub unauthenticated_routes: &'static [&'static str],
    pub auth_cache: Option<Cache<String, AuthResult>>,
    pub pool: Option<sqlx::PgPool>,
    pub error_json: bool,
    /// Optional base path prefix for all routes (e.g., "/custom/prefix")
    pub base_path: Option<String>,
    /// Headers to read the API key from, tried in priority order. Empty list
    /// is treated as `[AUTHORIZATION]`.
    ///
    /// The first header in the list that is *present* on the request is
    /// consumed (a malformed value yields an error rather than falling
    /// through to the next slot — otherwise a user could mask a typo by
    /// having a later header succeed). Missing-on-all-slots errors name the
    /// first header in the list so the 401 body steers callers to the
    /// canonical slot.
    ///
    /// Values in `AUTHORIZATION` and `PROXY_AUTHORIZATION` must be prefixed
    /// with `Bearer `; the prefix is stripped before lookup. Values in any
    /// other header are returned verbatim.
    pub auth_headers: Vec<HeaderName>,
}

#[axum::debug_middleware]
pub async fn tensorzero_auth_middleware(
    State(state): State<TensorzeroAuthMiddlewareState>,
    mut request: Request,
    next: Next,
) -> Response {
    let state = &*state.0;
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(MatchedPath::as_str);
    if let Some(route) = route
        && state.unauthenticated_routes.contains(&route)
    {
        return next.run(request).await;
    }
    let headers = request.headers();

    let auth_span = tracing::info_span!(
        "tensorzero_auth",
        otel.name = "tensorzero_auth",
        key.public_id = Empty,
        key.organization = Empty,
        key.workspace = Empty,
    );
    // This block holds all of the actual authentication logic.
    // We use `.instrument` on this future, so that we don't include the '.next.run(request)' inside
    // of our `tensorzero_auth` OpenTelemetry span.
    let do_auth = async {
        let (raw_api_key, authed_via) = extract_raw_api_key(headers, &state.auth_headers)?;
        let parsed_key = TensorZeroApiKey::parse(raw_api_key)?;
        reject_gateway_key_in_authorization(headers, authed_via)?;
        // Capture the header the gateway-bearer arrived in so the success
        // arm below can strip it from the request before handing off to the
        // next layer. Keeping the consumed credential out of the rest of
        // the pipeline is what lets the BYO/OAuth pass-through cases reuse
        // `Authorization` for the upstream credential without colliding
        // with the gateway key.
        let consumed_header = authed_via.clone();

        // Record the public ID immediately, in case we fail to look up the key in the database/cache
        let span = tracing::Span::current();
        span.record("key.public_id", parsed_key.get_public_id());

        let Some(pool) = &state.pool else {
            return Err(TensorZeroAuthError::Middleware {
                message: "Postgres connection is disabled".to_string(),
                key_info: None,
            });
        };

        // Check cache first if available
        if let Some(cache) = &state.auth_cache {
            let cache_key = parsed_key.cache_key();
            if let Some(cached_result) = cache.get(&cache_key) {
                return match cached_result {
                    AuthResult::Success(key_info) => {
                        // The cache entry may have been stored before the key expired,
                        // so we re-check expiration here.
                        if let Some(expires_at) = key_info.expires_at
                            && expires_at <= Utc::now()
                        {
                            return Err(TensorZeroAuthError::Middleware {
                                message: format!("API key expired at: {expires_at}"),
                                key_info: Some(Box::new(key_info)),
                            });
                        }
                        Ok((parsed_key, key_info, consumed_header))
                    }
                    AuthResult::Disabled(disabled_at, key_info) => {
                        Err(TensorZeroAuthError::Middleware {
                            message: format!("API key was disabled at: {disabled_at}"),
                            key_info: Some(Box::new(key_info)),
                        })
                    }
                    AuthResult::Expired(expired_at, key_info) => {
                        Err(TensorZeroAuthError::Middleware {
                            message: format!("API key expired at: {expired_at}"),
                            key_info: Some(Box::new(key_info)),
                        })
                    }
                    AuthResult::MissingKey => Err(TensorZeroAuthError::Middleware {
                        message: "Provided API key does not exist in the database".to_string(),
                        key_info: None,
                    }),
                };
            }
        }

        // Cache miss or no cache - query database
        let postgres_key = crate::postgres::check_key(&parsed_key, pool).await?;

        // Store result in cache if available
        if let Some(cache) = &state.auth_cache {
            let cache_key = parsed_key.cache_key();
            cache.insert(cache_key, postgres_key.clone());
        }

        match postgres_key {
            AuthResult::Success(key_info) => Ok((parsed_key, key_info, consumed_header)),
            AuthResult::Disabled(disabled_at, key_info) => Err(TensorZeroAuthError::Middleware {
                message: format!("API key was disabled at: {disabled_at}"),
                key_info: Some(Box::new(key_info)),
            }),
            AuthResult::Expired(expired_at, key_info) => Err(TensorZeroAuthError::Middleware {
                message: format!("API key expired at: {expired_at}"),
                key_info: Some(Box::new(key_info)),
            }),
            AuthResult::MissingKey => Err(TensorZeroAuthError::Middleware {
                message: "Provided API key does not exist in the database".to_string(),
                key_info: None,
            }),
        }
    }
    .instrument(auth_span.clone());

    match do_auth.await {
        Ok((parsed_key, key_info, consumed_header)) => {
            auth_span.record("key.organization", &key_info.organization);
            auth_span.record("key.workspace", &key_info.workspace);
            // Strip the consumed gateway-auth header so downstream layers
            // never see (or accidentally forward) the gateway key. Without
            // this, a request that authed via `Authorization: Bearer
            // sk-t0-…` would leave the gateway key in the inbound headers
            // for the BYO pass-through path to forward upstream. Stripping
            // here is the load-bearing leak defense for the legacy
            // single-header case; `Proxy-Authorization` is additionally
            // covered by hop-by-hop stripping further downstream.
            request.headers_mut().remove(&consumed_header);
            request.extensions_mut().insert(RequestApiKeyExtension {
                api_key: Arc::new(parsed_key),
                key_info: key_info.clone(),
            });
            next.run(request).await
        }
        Err(e) => {
            if let TensorZeroAuthError::Middleware {
                key_info: Some(key_info),
                ..
            } = &e
            {
                auth_span.record("key.organization", &key_info.organization);
                auth_span.record("key.workspace", &key_info.workspace);
            }
            let message = format!("TensorZero authentication error: {e}");
            let matched_path = request.extensions().get::<MatchedPath>();
            let is_openai_format =
                is_openai_compatible_route(matched_path, state.base_path.as_deref());
            let error_json = state.error_json.then(|| json!(e.to_string()));
            let body = build_error_response_body(&message, is_openai_format, error_json);
            let mut response = (StatusCode::UNAUTHORIZED, Json(body)).into_response();
            // Attach the error to the response, so that we can set a nice message in our
            // `apply_otel_http_trace_layer` middleware
            response.extensions_mut().insert(e);
            response
        }
    }
}

/// Reads the API key from the first present header in `auth_headers`.
///
/// Walk semantics: the first header in `auth_headers` that is *present* on
/// the request is consumed. A malformed value (non-UTF-8, or missing the
/// required `Bearer ` prefix on `Authorization` / `Proxy-Authorization`)
/// is a hard error — we do not fall through to the next slot, since that
/// would let a typo in the canonical header silently route through a
/// fallback slot.
///
/// Returns the raw key plus the header it came from, so the caller can run
/// header-specific post-checks (e.g. the gateway-key-in-Authorization
/// foot-gun check when `Proxy-Authorization` authed). When `auth_headers`
/// is empty, falls back to `[AUTHORIZATION]`.
fn extract_raw_api_key<'a, 'h>(
    headers: &'a http::HeaderMap,
    auth_headers: &'h [HeaderName],
) -> Result<(&'a str, &'h HeaderName), TensorZeroAuthError> {
    static DEFAULT: [HeaderName; 1] = [http::header::AUTHORIZATION];
    let slots: &[HeaderName] = if auth_headers.is_empty() {
        &DEFAULT
    } else {
        auth_headers
    };

    // First non-absent header wins.
    for header_name in slots {
        let Some(value) = headers.get(header_name) else {
            continue;
        };
        let value_str = value
            .to_str()
            .map_err(|e| TensorZeroAuthError::Middleware {
                message: format!("Invalid {header_name} header: {e}"),
                key_info: None,
            })?;
        let raw_key = if header_name == http::header::AUTHORIZATION
            || header_name == http::header::PROXY_AUTHORIZATION
        {
            value_str
                .strip_prefix("Bearer ")
                .ok_or_else(|| TensorZeroAuthError::Middleware {
                    message: format!("{header_name} header must start with 'Bearer '"),
                    key_info: None,
                })?
        } else {
            value_str
        };
        return Ok((raw_key, header_name));
    }

    // None of the candidate headers were present. Name the first slot in
    // the error so the client knows which header to set.
    let canonical = &slots[0];
    Err(TensorZeroAuthError::Middleware {
        message: format!("{canonical} header is required"),
        key_info: None,
    })
}

/// Returns `Err` if the inbound `Authorization` header carries what looks
/// like a TensorZero gateway key (`Bearer sk-t0-…`) while authentication
/// already succeeded via a different header (e.g. `Proxy-Authorization`).
/// This catches the most likely foot-gun: a user pastes their gateway key
/// into `Authorization` while *also* setting `Proxy-Authorization`,
/// leaving the gateway key to leak upstream once `Authorization` is
/// forwarded as a BYO credential.
///
/// Returns `Ok(())` if `Authorization` is absent, malformed, or carries a
/// value that doesn't start with the gateway key prefix.
fn reject_gateway_key_in_authorization(
    headers: &http::HeaderMap,
    authed_via: &HeaderName,
) -> Result<(), TensorZeroAuthError> {
    if authed_via == http::header::AUTHORIZATION {
        return Ok(());
    }
    let Some(value) = headers.get(http::header::AUTHORIZATION) else {
        return Ok(());
    };
    let Ok(value_str) = value.to_str() else {
        return Ok(());
    };
    let bearer = value_str.strip_prefix("Bearer ").unwrap_or(value_str);
    if bearer.starts_with(crate::key::KEY_PREFIX) {
        return Err(TensorZeroAuthError::Middleware {
            message: format!(
                "Authorization header carries a TensorZero gateway key — put upstream \
                 credentials in Authorization and the gateway key in {}.",
                http::header::PROXY_AUTHORIZATION,
            ),
            key_info: None,
        });
    }
    Ok(())
}

// Our auth middleware stores this in the request extensions when auth is enabled,
// *and* the API key is valid.
// This is used to get access to the API key (e.g. for rate-limiting), *not* to require that a route is authenticated -
// the `auth` middleware itself rejects requests without API keys
#[derive(Debug, Clone)]
pub struct RequestApiKeyExtension {
    pub api_key: Arc<TensorZeroApiKey>,
    pub key_info: KeyInfo,
}

#[cfg(test)]
mod tests {
    use super::*;
    use googletest::prelude::*;
    use http::{HeaderMap, HeaderValue};

    fn headers_with(name: HeaderName, value: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(name, HeaderValue::from_str(value).unwrap());
        h
    }

    fn headers_with_many(pairs: &[(HeaderName, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (name, value) in pairs {
            h.insert(name.clone(), HeaderValue::from_str(value).unwrap());
        }
        h
    }

    /// A well-formed gateway key. Format is exercised by `TensorZeroApiKey::parse`.
    const VALID_KEY: &str = "sk-t0-123456789012-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    #[gtest]
    fn extracts_authorization_header_when_default_list_is_empty() {
        let headers = headers_with(http::header::AUTHORIZATION, "Bearer my-key");
        let (raw, from) = extract_raw_api_key(&headers, &[]).expect("should succeed");
        assert_that!(raw, eq("my-key"));
        expect_that!(from, eq(&http::header::AUTHORIZATION));
    }

    #[gtest]
    fn missing_default_header_errors_with_authorization_name() {
        let headers = HeaderMap::new();
        let err = extract_raw_api_key(&headers, &[]).expect_err("should fail");
        assert_that!(err.to_string(), contains_substring("authorization"));
    }

    #[gtest]
    fn default_header_without_bearer_prefix_errors() {
        let headers = headers_with(http::header::AUTHORIZATION, "my-key");
        let err = extract_raw_api_key(&headers, &[]).expect_err("should fail");
        assert_that!(err.to_string(), contains_substring("Bearer"));
    }

    #[gtest]
    fn explicit_authorization_header_still_requires_bearer_prefix() {
        let headers = headers_with(http::header::AUTHORIZATION, "my-key");
        let err =
            extract_raw_api_key(&headers, &[http::header::AUTHORIZATION]).expect_err("should fail");
        assert_that!(err.to_string(), contains_substring("Bearer"));
    }

    #[gtest]
    fn custom_header_returns_raw_value_without_bearer_prefix() {
        let custom = HeaderName::from_static("x-api-key");
        let headers = headers_with(custom.clone(), "my-key");
        let slots = [custom.clone()];
        let (raw, from) = extract_raw_api_key(&headers, &slots).expect("should succeed");
        assert_that!(raw, eq("my-key"));
        expect_that!(from, eq(&custom));
    }

    #[gtest]
    fn custom_header_does_not_strip_bearer_prefix() {
        let custom = HeaderName::from_static("x-api-key");
        let headers = headers_with(custom.clone(), "Bearer my-key");
        let slots = [custom];
        let (raw, _) = extract_raw_api_key(&headers, &slots).expect("should succeed");
        assert_that!(raw, eq("Bearer my-key"));
    }

    #[gtest]
    fn missing_custom_header_errors_with_custom_name() {
        let custom = HeaderName::from_static("x-api-key");
        let headers = HeaderMap::new();
        let err = extract_raw_api_key(&headers, &[custom]).expect_err("should fail");
        assert_that!(err.to_string(), contains_substring("x-api-key"));
    }

    /// Priority list: when only the second slot is populated, it's used.
    /// Mirrors the nanogateway case where a client sets only `Authorization`
    /// while the gateway is configured for `[Proxy-Authorization, Authorization]`.
    #[gtest]
    fn priority_list_falls_through_to_authorization_when_proxy_authorization_absent() {
        let headers = headers_with(http::header::AUTHORIZATION, "Bearer fallback-key");
        let (raw, from) = extract_raw_api_key(
            &headers,
            &[
                http::header::PROXY_AUTHORIZATION,
                http::header::AUTHORIZATION,
            ],
        )
        .expect("should succeed");
        assert_that!(raw, eq("fallback-key"));
        expect_that!(from, eq(&http::header::AUTHORIZATION));
    }

    /// Priority list: when the first slot is populated, it wins regardless
    /// of what's in later slots. The fallback isn't probed.
    #[gtest]
    fn priority_list_prefers_first_present_header() {
        let headers = headers_with_many(&[
            (http::header::PROXY_AUTHORIZATION, "Bearer gw-key"),
            (http::header::AUTHORIZATION, "Bearer upstream-key"),
        ]);
        let (raw, from) = extract_raw_api_key(
            &headers,
            &[
                http::header::PROXY_AUTHORIZATION,
                http::header::AUTHORIZATION,
            ],
        )
        .expect("should succeed");
        assert_that!(raw, eq("gw-key"));
        expect_that!(from, eq(&http::header::PROXY_AUTHORIZATION));
    }

    /// Priority list: a malformed value in the preferred slot is a hard
    /// error — we do NOT silently fall through to the next slot. That would
    /// hide typos in the canonical header.
    #[gtest]
    fn priority_list_malformed_preferred_slot_does_not_fall_through() {
        let headers = headers_with_many(&[
            (http::header::PROXY_AUTHORIZATION, "not-a-bearer"),
            (http::header::AUTHORIZATION, "Bearer fallback-key"),
        ]);
        let err = extract_raw_api_key(
            &headers,
            &[
                http::header::PROXY_AUTHORIZATION,
                http::header::AUTHORIZATION,
            ],
        )
        .expect_err("should fail");
        assert_that!(err.to_string(), contains_substring("proxy-authorization"));
        assert_that!(err.to_string(), contains_substring("Bearer"));
    }

    /// Priority list: when no candidate header is present, the error names
    /// the first slot in the list (the canonical one) so the 401 body
    /// steers callers to set `Proxy-Authorization`.
    #[gtest]
    fn priority_list_missing_all_slots_names_first_slot_in_error() {
        let headers = HeaderMap::new();
        let err = extract_raw_api_key(
            &headers,
            &[
                http::header::PROXY_AUTHORIZATION,
                http::header::AUTHORIZATION,
            ],
        )
        .expect_err("should fail");
        assert_that!(err.to_string(), contains_substring("proxy-authorization"));
    }

    /// Foot-gun: client authed via `Proxy-Authorization` but also pasted
    /// the gateway key into `Authorization`. Without this check, the
    /// gateway would forward `Authorization: Bearer sk-t0-…` upstream when
    /// in BYO mode, leaking the gateway key.
    #[gtest]
    fn rejects_gateway_key_in_authorization_when_authed_via_proxy_authorization() {
        let headers = headers_with_many(&[
            (
                http::header::PROXY_AUTHORIZATION,
                &format!("Bearer {VALID_KEY}"),
            ),
            (http::header::AUTHORIZATION, &format!("Bearer {VALID_KEY}")),
        ]);
        let err = reject_gateway_key_in_authorization(&headers, &http::header::PROXY_AUTHORIZATION)
            .expect_err("should fail");
        assert_that!(err.to_string(), contains_substring("gateway key"));
        // `HeaderName`'s `Display` is lowercase; the canonical slot name
        // appears in the error body that way.
        assert_that!(err.to_string(), contains_substring("proxy-authorization"));
    }

    /// Authing via `Authorization` itself is the legacy single-header case;
    /// the foot-gun check must not fire (it would mean rejecting the very
    /// request that just succeeded).
    #[gtest]
    fn foot_gun_check_skipped_when_authed_via_authorization() {
        let headers = headers_with(http::header::AUTHORIZATION, &format!("Bearer {VALID_KEY}"));
        let result = reject_gateway_key_in_authorization(&headers, &http::header::AUTHORIZATION);
        assert_that!(result, ok(anything()));
    }

    /// `Authorization` carrying an upstream credential (not `sk-t0-…`) is
    /// the BYO case and must pass through cleanly.
    #[gtest]
    fn foot_gun_check_allows_non_gateway_key_in_authorization() {
        let headers = headers_with_many(&[
            (
                http::header::PROXY_AUTHORIZATION,
                &format!("Bearer {VALID_KEY}"),
            ),
            (
                http::header::AUTHORIZATION,
                "Bearer sk-ant-oat01-real-oauth",
            ),
        ]);
        let result =
            reject_gateway_key_in_authorization(&headers, &http::header::PROXY_AUTHORIZATION);
        assert_that!(result, ok(anything()));
    }

    /// `Authorization` absent when authing via `Proxy-Authorization` is
    /// the most common case (one-header BYO setup with no client upstream
    /// cred) and must pass.
    #[gtest]
    fn foot_gun_check_allows_absent_authorization() {
        let headers = headers_with(
            http::header::PROXY_AUTHORIZATION,
            &format!("Bearer {VALID_KEY}"),
        );
        let result =
            reject_gateway_key_in_authorization(&headers, &http::header::PROXY_AUTHORIZATION);
        assert_that!(result, ok(anything()));
    }
}
