//! Single error type for the proxy/gateway surface.

use axum::body::Body;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use http::header::CONTENT_TYPE;
use nanogateway_rate_limiting::RateLimitError;
use thiserror::Error;

use crate::rate_limiting;

#[derive(Debug, Error)]
pub enum NanogatewayError {
    #[error("missing provider name in path")]
    MissingProviderName,
    #[error("invalid JSON body")]
    InvalidJsonBody,
    #[error("missing `model` field in request body")]
    MissingModelInBody,
    #[error("`model` field in body must be a string")]
    ModelFieldNotString,
    #[error("empty request body")]
    EmptyRequestBody,
    #[error("invalid request body: {0}")]
    InvalidRequestBody(String),
    #[error("invalid model token: {0}")]
    InvalidModelToken(&'static str),
    #[error("unknown provider in `provider::model` token: {0}")]
    UnknownProviderInToken(String),
    #[error("provider does not declare a `special_route` of this schema's kind")]
    ProviderSchemaMismatch,
    #[error(
        "provider '{provider}' declares multiple `special_routes` of type `{kind}` but none is \
         the unnamed default; the direct gateway path has no `name` disambiguator, so configure \
         exactly one unnamed sibling of this type or dispatch via a named `routing` entry"
    )]
    AmbiguousDirectDispatch {
        provider: String,
        kind: &'static str,
    },
    #[error("unknown routing entry name: {0}")]
    UnknownRoutingEntry(String),
    #[error("routing entry's `special_route` type does not match the gateway schema")]
    RoutingEntrySchemaMismatch,
    #[error("routing entry `{entry}` timed out after {timeout_ms} ms")]
    RoutingEntryTimeout { entry: String, timeout_ms: u64 },
    #[error("AWS region mismatch: URL says '{url}', SigV4 `Authorization` header says '{header}'")]
    AwsRegionMismatch { url: String, header: String },
    #[error(
        "AWS providers require a SigV4 `Authorization: AWS4-HMAC-SHA256 ...` header on the inbound \
         request, a `region_capture_group` URL match, or a `default_region` on the provider"
    )]
    AwsRegionMissing,

    #[error("route not allowed: {method} {route}")]
    RouteNotAllowed { method: http::Method, route: String },
    #[error("workspace not allowed: {workspace}")]
    WorkspaceNotAllowed { workspace: String },
    #[error("model not allowed: {model}")]
    ModelNotAllowed { model: String },
    #[error("model not allowed: unable to extract model from URL")]
    ModelNotExtractableFromUrl,
    #[error("region not allowed: {region}")]
    RegionNotAllowed { region: String },

    #[error("unknown provider: {0}")]
    UnknownProvider(String),
    #[error("unknown gateway route; expected `/v1/gateway/<schema>/...`")]
    UnknownGatewayRoute,

    #[error("{0}")]
    NotImplemented(&'static str),

    #[error(transparent)]
    RateLimit(#[from] RateLimitError),

    #[error("upstream request failed")]
    UpstreamRequestFailed,

    #[error("invalid upstream header value")]
    InvalidUpstreamHeader,
    #[error("AWS signing failed")]
    AwsSigningFailed,
    #[error("GCP auth failed")]
    GcpAuthFailed,
    #[error("AWS region was not resolved (internal invariant)")]
    AwsRegionUnresolved,
    #[error("failed to build response")]
    ResponseBuildFailed,
}

impl NanogatewayError {
    /// Status code for the wire response. Rate-limit errors borrow their
    /// status (429 / 503) from `RateLimitError::status_code()`; everything
    /// else picks from the per-category fan-out below.
    pub fn status_code(&self) -> StatusCode {
        use NanogatewayError as E;
        match self {
            E::MissingProviderName
            | E::InvalidJsonBody
            | E::MissingModelInBody
            | E::ModelFieldNotString
            | E::EmptyRequestBody
            | E::InvalidRequestBody(_)
            | E::InvalidModelToken(_)
            | E::UnknownProviderInToken(_)
            | E::ProviderSchemaMismatch
            | E::AmbiguousDirectDispatch { .. }
            | E::UnknownRoutingEntry(_)
            | E::RoutingEntrySchemaMismatch
            | E::AwsRegionMismatch { .. }
            | E::AwsRegionMissing => StatusCode::BAD_REQUEST,
            E::RouteNotAllowed { .. }
            | E::WorkspaceNotAllowed { .. }
            | E::ModelNotAllowed { .. }
            | E::ModelNotExtractableFromUrl
            | E::RegionNotAllowed { .. } => StatusCode::FORBIDDEN,
            E::UnknownProvider(_) | E::UnknownGatewayRoute => StatusCode::NOT_FOUND,
            E::NotImplemented(_) => StatusCode::NOT_IMPLEMENTED,
            E::UpstreamRequestFailed => StatusCode::BAD_GATEWAY,
            E::RoutingEntryTimeout { .. } => StatusCode::GATEWAY_TIMEOUT,
            E::InvalidUpstreamHeader
            | E::AwsSigningFailed
            | E::GcpAuthFailed
            | E::AwsRegionUnresolved
            | E::ResponseBuildFailed => StatusCode::INTERNAL_SERVER_ERROR,
            E::RateLimit(e) => {
                StatusCode::from_u16(e.status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
            }
        }
    }
}

impl IntoResponse for NanogatewayError {
    fn into_response(self) -> Response {
        // RateLimit owns its own response shape (429 + JSON body + `Retry-After`,
        // or 503 JSON envelope). Delegate so its existing test coverage and
        // wire format remain authoritative.
        if let NanogatewayError::RateLimit(ref err) = self {
            return rate_limiting::error_response(err);
        }

        let status = self.status_code();
        // Plain-text body terminated by `\n` mirrors the legacy
        // `error_response` helpers' output so existing tests and clients
        // matching on the textual body keep working unchanged.
        let body = format!("{self}\n");
        Response::builder()
            .status(status)
            .header(CONTENT_TYPE, "text/plain; charset=utf-8")
            .body(Body::from(body))
            .unwrap_or_else(|_| {
                // Unreachable: `status` came from `StatusCode` and the body is
                // a static `String`, neither of which can fail
                // `Response::builder`. Defensive fallback matches the old
                // helper's behavior.
                let mut resp = Response::new(Body::empty());
                *resp.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
                resp
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nanogateway_config::{Interval, Resource};
    use nanogateway_rate_limiting::Exceeded;

    #[test]
    fn status_codes_map_to_expected_families() {
        assert_eq!(
            NanogatewayError::MissingProviderName.status_code(),
            StatusCode::BAD_REQUEST,
        );
        assert_eq!(
            NanogatewayError::InvalidJsonBody.status_code(),
            StatusCode::BAD_REQUEST,
        );
        assert_eq!(
            NanogatewayError::AwsRegionMismatch {
                url: "us-east-1".into(),
                header: "us-west-2".into(),
            }
            .status_code(),
            StatusCode::BAD_REQUEST,
        );
        assert_eq!(
            NanogatewayError::RouteNotAllowed {
                method: http::Method::POST,
                route: "/foo".into()
            }
            .status_code(),
            StatusCode::FORBIDDEN,
        );
        assert_eq!(
            NanogatewayError::UnknownProvider("foo".into()).status_code(),
            StatusCode::NOT_FOUND,
        );
        assert_eq!(
            NanogatewayError::UnknownGatewayRoute.status_code(),
            StatusCode::NOT_FOUND,
        );
        assert_eq!(
            NanogatewayError::NotImplemented("stub").status_code(),
            StatusCode::NOT_IMPLEMENTED,
        );
        assert_eq!(
            NanogatewayError::UpstreamRequestFailed.status_code(),
            StatusCode::BAD_GATEWAY,
        );
        assert_eq!(
            NanogatewayError::AwsSigningFailed.status_code(),
            StatusCode::INTERNAL_SERVER_ERROR,
        );
        assert_eq!(
            NanogatewayError::InvalidUpstreamHeader.status_code(),
            StatusCode::INTERNAL_SERVER_ERROR,
        );
        assert_eq!(
            NanogatewayError::RoutingEntryTimeout {
                entry: "fast".into(),
                timeout_ms: 50,
            }
            .status_code(),
            StatusCode::GATEWAY_TIMEOUT,
        );
    }

    #[tokio::test]
    async fn into_response_routing_entry_timeout_renders_504_with_entry_and_ms() {
        let err = NanogatewayError::RoutingEntryTimeout {
            entry: "fast".into(),
            timeout_ms: 50,
        };
        let resp = err.into_response();
        let (status, body, _ct) = body_bytes(resp).await;
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(body, "routing entry `fast` timed out after 50 ms\n");
    }

    async fn body_bytes(resp: Response) -> (StatusCode, String, Option<String>) {
        let status = resp.status();
        let content_type = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body collect");
        let text = String::from_utf8(bytes.to_vec()).expect("utf-8 body");
        (status, text, content_type)
    }

    #[tokio::test]
    async fn into_response_renders_plain_text_with_trailing_newline() {
        let err = NanogatewayError::UnknownProvider("openai".into());
        let resp = err.into_response();
        let (status, body, ct) = body_bytes(resp).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, "unknown provider: openai\n");
        assert_eq!(ct.as_deref(), Some("text/plain; charset=utf-8"));
    }

    #[tokio::test]
    async fn into_response_aws_region_mismatch_includes_both_values() {
        let err = NanogatewayError::AwsRegionMismatch {
            url: "us-east-1".into(),
            header: "us-west-2".into(),
        };
        let resp = err.into_response();
        let (status, body, _ct) = body_bytes(resp).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            "AWS region mismatch: URL says 'us-east-1', SigV4 `Authorization` header says 'us-west-2'\n",
        );
    }

    #[tokio::test]
    async fn into_response_rate_limit_delegates_to_rate_limiting_helper() {
        let err = NanogatewayError::RateLimit(RateLimitError::Exceeded(Box::new(Exceeded {
            path: "rules.global.inference.requests_per_minute".into(),
            resource: Resource::Requests,
            interval: Interval::Minute,
            limit: 2,
            remaining: 0,
            retry_after_secs: 42,
        })));
        let resp = err.into_response();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            resp.headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok()),
            Some("42"),
        );
        assert_eq!(
            resp.headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/json"),
        );
    }

    #[test]
    fn rate_limit_from_conversion_is_wired() {
        let rl = RateLimitError::BackendUnavailable("boom".into());
        let err: NanogatewayError = rl.into();
        assert_eq!(err.status_code(), StatusCode::SERVICE_UNAVAILABLE);
    }
}
