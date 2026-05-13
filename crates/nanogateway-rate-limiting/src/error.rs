//! Public error type for the manager's pre-check.
//!
//! [`RateLimitError`] is framework-agnostic: it exposes a status code, an
//! optional `Retry-After` value, and a JSON body. The proxy handler wraps
//! these into an `axum::response::Response` at the call site — keeping this
//! crate free of any HTTP framework dependency.

use crate::align::AlignError;
use crate::backend::BackendError;
use nanogateway_config::{Interval, Resource};

/// What went wrong with a `pre_check` call. The non-`Exceeded` variants all
/// translate to 503 (fail-closed) per the design decision in the plan.
#[derive(Debug, thiserror::Error)]
pub enum RateLimitError {
    /// The request would put a bucket below zero. Carries enough context to
    /// build a useful 429 body and `Retry-After` header.
    #[error("rate limit exceeded for rule `{}` ({:?} per {:?})", .0.rule, .0.resource, .0.interval)]
    Exceeded(Box<Exceeded>),

    /// The storage backend is unreachable or returned an error. Per the
    /// plan we fail closed (503) so a flaky backend can't be used to
    /// circumvent rate limits.
    #[error("rate-limit backend unavailable: {0}")]
    BackendUnavailable(String),

    /// A rule's scope required an `api_key_public_id` on the request, but
    /// the request was unauthenticated. Startup validation in
    /// `RateLimitingConfig::validate` is meant to prevent this configuration
    /// from launching; this runtime guard is defence-in-depth. Fails closed
    /// (503) rather than silently skipping the rule.
    #[error(
        "rate-limiting rule `{0}` requires an authenticated request (api_key scope), but the request had no api_key"
    )]
    MissingApiKeyForScope(String),
}

/// Details of an [`RateLimitError::Exceeded`]. Boxed because it carries
/// several owned strings and would otherwise bloat the `Err` variant.
#[derive(Debug, Clone)]
pub struct Exceeded {
    pub rule: String,
    pub resource: Resource,
    pub interval: Interval,
    pub limit: u64,
    pub remaining: u64,
    pub retry_after_secs: u64,
}

impl From<BackendError> for RateLimitError {
    fn from(e: BackendError) -> Self {
        RateLimitError::BackendUnavailable(e.to_string())
    }
}

impl From<serde_json::Error> for RateLimitError {
    fn from(e: serde_json::Error) -> Self {
        // Scope serialization is structurally infallible, but if it ever
        // does fail we treat it as an internal error and fail closed via
        // the same 503 path as a missing backend.
        RateLimitError::BackendUnavailable(format!("scope key serialization failed: {e}"))
    }
}

impl From<AlignError> for RateLimitError {
    fn from(e: AlignError) -> Self {
        // Calendar arithmetic is unreachable for real clocks, but if the
        // clock source ever feeds in something out of range we'd rather
        // fail closed than silently allow.
        RateLimitError::BackendUnavailable(format!("align: {e}"))
    }
}

/// HTTP-shaped view onto a [`RateLimitError`].
impl RateLimitError {
    pub fn status_code(&self) -> u16 {
        match self {
            RateLimitError::Exceeded(_) => 429,
            RateLimitError::BackendUnavailable(_) | RateLimitError::MissingApiKeyForScope(_) => 503,
        }
    }

    /// Value for the `Retry-After` response header, in seconds, when
    /// applicable. `None` means do not emit the header.
    pub fn retry_after_secs(&self) -> Option<u64> {
        match self {
            RateLimitError::Exceeded(e) => Some(e.retry_after_secs),
            RateLimitError::BackendUnavailable(_) | RateLimitError::MissingApiKeyForScope(_) => {
                None
            }
        }
    }

    /// JSON body emitted to the client.
    pub fn body_json(&self) -> serde_json::Value {
        match self {
            RateLimitError::Exceeded(e) => serde_json::json!({
                "error": "rate_limit_exceeded",
                "rule": e.rule,
                "resource": format!("{}_per_{}", e.resource.as_str(), e.interval.as_str()),
                "limit": e.limit,
                "remaining": e.remaining,
                "retry_after_seconds": e.retry_after_secs,
            }),
            RateLimitError::BackendUnavailable(msg) => serde_json::json!({
                "error": "rate_limit_backend_unavailable",
                "message": msg,
            }),
            RateLimitError::MissingApiKeyForScope(rule) => serde_json::json!({
                "error": "rate_limit_auth_required",
                "rule": rule,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exceeded() -> RateLimitError {
        RateLimitError::Exceeded(Box::new(Exceeded {
            rule: "my_rule".into(),
            resource: Resource::Requests,
            interval: Interval::Minute,
            limit: 100,
            remaining: 0,
            retry_after_secs: 42,
        }))
    }

    #[test]
    fn exceeded_status_and_retry_after() {
        let err = exceeded();
        assert_eq!(err.status_code(), 429);
        assert_eq!(err.retry_after_secs(), Some(42));
    }

    #[test]
    fn exceeded_body_shape() {
        let body = exceeded().body_json();
        assert_eq!(body["error"], "rate_limit_exceeded");
        assert_eq!(body["rule"], "my_rule");
        assert_eq!(body["resource"], "requests_per_minute");
        assert_eq!(body["limit"], 100);
        assert_eq!(body["remaining"], 0);
        assert_eq!(body["retry_after_seconds"], 42);
    }

    #[test]
    fn backend_unavailable_status_no_retry_after() {
        let err = RateLimitError::BackendUnavailable("boom".into());
        assert_eq!(err.status_code(), 503);
        assert_eq!(err.retry_after_secs(), None);
        let body = err.body_json();
        assert_eq!(body["error"], "rate_limit_backend_unavailable");
        assert_eq!(body["message"], "boom");
    }

    #[test]
    fn backend_error_converts_to_unavailable() {
        let be = BackendError::Unavailable("conn refused".into());
        let rl: RateLimitError = be.into();
        assert!(matches!(rl, RateLimitError::BackendUnavailable(_)));
        assert_eq!(rl.status_code(), 503);
    }

    #[test]
    fn missing_api_key_for_scope_is_503() {
        let err = RateLimitError::MissingApiKeyForScope("my_rule".into());
        assert_eq!(err.status_code(), 503);
        assert_eq!(err.retry_after_secs(), None);
        let body = err.body_json();
        assert_eq!(body["error"], "rate_limit_auth_required");
        assert_eq!(body["rule"], "my_rule");
    }

    #[test]
    fn tokens_resource_serializes_correctly() {
        let err = RateLimitError::Exceeded(Box::new(Exceeded {
            rule: "r".into(),
            resource: Resource::Tokens,
            interval: Interval::Hour,
            limit: 10,
            remaining: 0,
            retry_after_secs: 1,
        }));
        assert_eq!(err.body_json()["resource"], "tokens_per_hour");
    }
}
