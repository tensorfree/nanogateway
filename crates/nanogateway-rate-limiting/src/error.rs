//! Public error type for the manager's pre-check.
//!
//! [`RateLimitError`] is framework-agnostic: it exposes a status code, an
//! optional `Retry-After` value, and a JSON body. The proxy handler wraps
//! these into an `axum::response::Response` at the call site — keeping this
//! crate free of any HTTP framework dependency.

use crate::align::AlignError;
use crate::backend::BackendError;
use nanogateway_config::Interval;
use nanogateway_core::Resource;

/// What went wrong with a `pre_check` call. Non-`Exceeded` variants
/// translate to 503 (fail-closed) per the design decision in the plan.
///
/// Inner errors are stored as typed values (not stringified) so the
/// "rate-limit backend unavailable: ..." prefix lives in exactly one
/// `Display` impl. Round-tripping through `String` is what produced the
/// double-prefixed messages in earlier revisions.
#[derive(Debug, thiserror::Error)]
pub enum RateLimitError {
    /// The request would put a bucket below zero. Carries enough context to
    /// build a useful 429 body and `Retry-After` header.
    #[error("rate limit exceeded at `{}` ({:?} per {:?})", .0.path, .0.resource, .0.interval)]
    Exceeded(Box<Exceeded>),

    /// The storage backend is unreachable or returned an error. Fail-closed
    /// (503) so a flaky backend can't be used to circumvent rate limits.
    #[error(transparent)]
    BackendUnavailable(#[from] BackendError),

    /// Clock-alignment math failed. Unreachable for real clocks, but if the
    /// clock source ever feeds in something out of range we'd rather fail
    /// closed than silently allow.
    #[error("rate-limit clock alignment error: {0}")]
    Align(#[from] AlignError),
}

/// Details of an [`RateLimitError::Exceeded`]. Boxed because it carries
/// owned strings and would otherwise bloat the `Err` variant.
#[derive(Debug, Clone)]
pub struct Exceeded {
    /// Tree path of the bucket that tripped (e.g.
    /// `"rules.workspaces.acme.inference.providers.openai.requests_per_minute"`).
    pub path: String,
    pub resource: Resource,
    pub interval: Interval,
    pub limit: u64,
    pub remaining: u64,
    pub retry_after_secs: u64,
}

/// HTTP-shaped view onto a [`RateLimitError`].
impl RateLimitError {
    pub fn status_code(&self) -> u16 {
        match self {
            RateLimitError::Exceeded(_) => 429,
            RateLimitError::BackendUnavailable(_) | RateLimitError::Align(_) => 503,
        }
    }

    /// Value for the `Retry-After` response header, in seconds, when
    /// applicable. `None` means do not emit the header.
    pub fn retry_after_secs(&self) -> Option<u64> {
        match self {
            RateLimitError::Exceeded(e) => Some(e.retry_after_secs),
            RateLimitError::BackendUnavailable(_) | RateLimitError::Align(_) => None,
        }
    }

    /// JSON body emitted to the client. Nested `{error: {message, ...}}`
    /// shape so every error from the gateway parses the same way regardless
    /// of source (rate-limit, upstream-failure envelope, self-generated).
    /// Structured fields for `Exceeded` (path/resource/limit/remaining/
    /// retry_after_seconds) live alongside `message` inside the `error`
    /// object so clients can branch on them programmatically.
    pub fn body_json(&self) -> serde_json::Value {
        match self {
            RateLimitError::Exceeded(e) => {
                let resource = format!("{}_per_{}", e.resource.as_str(), e.interval.as_str());
                serde_json::json!({
                    "error": {
                        "message": format!("rate limit exceeded for `{}`", e.path),
                        "path": e.path,
                        "resource": resource,
                        "limit": e.limit,
                        "remaining": e.remaining,
                        "retry_after_seconds": e.retry_after_secs,
                    }
                })
            }
            // Both fail-closed variants delegate to the inner Display so the
            // user-facing message has the prefix exactly once. Anything that
            // re-formats `self` here would double-prefix backend strings.
            other @ (RateLimitError::BackendUnavailable(_) | RateLimitError::Align(_)) => {
                serde_json::json!({
                    "error": {
                        "message": other.to_string(),
                    }
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exceeded() -> RateLimitError {
        RateLimitError::Exceeded(Box::new(Exceeded {
            path: "rules.global.inference.requests_per_minute".into(),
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
        let err = &body["error"];
        assert_eq!(
            err["message"],
            "rate limit exceeded for `rules.global.inference.requests_per_minute`",
        );
        assert_eq!(err["path"], "rules.global.inference.requests_per_minute");
        assert_eq!(err["resource"], "requests_per_minute");
        assert_eq!(err["limit"], 100);
        assert_eq!(err["remaining"], 0);
        assert_eq!(err["retry_after_seconds"], 42);
    }

    #[test]
    fn backend_unavailable_status_no_retry_after() {
        let err = RateLimitError::BackendUnavailable(BackendError::Unavailable("boom".into()));
        assert_eq!(err.status_code(), 503);
        assert_eq!(err.retry_after_secs(), None);
        let body = err.body_json();
        assert_eq!(
            body["error"]["message"],
            "rate-limit backend unavailable: boom",
        );
    }

    #[test]
    fn backend_unavailable_message_is_not_double_prefixed() {
        // Regression: storing the typed BackendError (not its stringified
        // form) means body_json delegates to the inner Display, which
        // prefixes "rate-limit backend unavailable: " exactly once.
        let err = RateLimitError::BackendUnavailable(BackendError::Unavailable("boom".into()));
        let msg = err.body_json()["error"]["message"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(msg.matches("rate-limit backend unavailable").count(), 1);
    }

    #[test]
    fn backend_error_converts_to_unavailable() {
        let be = BackendError::Unavailable("conn refused".into());
        let rl: RateLimitError = be.into();
        assert!(matches!(rl, RateLimitError::BackendUnavailable(_)));
        assert_eq!(rl.status_code(), 503);
    }

    #[test]
    fn tokens_resource_serializes_correctly() {
        let err = RateLimitError::Exceeded(Box::new(Exceeded {
            path: "rules.global.inference.tokens_per_hour".into(),
            resource: Resource::LlmTokens,
            interval: Interval::Hour,
            limit: 10,
            remaining: 0,
            retry_after_secs: 1,
        }));
        assert_eq!(err.body_json()["error"]["resource"], "tokens_per_hour");
    }
}
