//! Single error type for the proxy/gateway surface.

use axum::body::Body;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use http::header::CONTENT_TYPE;
use nanogateway_config::SpecialRouteKind;
use nanogateway_rate_limiting::RateLimitError;
use serde::Serialize;
use thiserror::Error;

use crate::rate_limiting;

/// One upstream attempt's contribution to the [`NanogatewayError::UpstreamEnvelope::requests`]
/// array. Serializes to the wire shape:
///
/// ```json
/// {
///     "provider": "openai",
///     "status_code": 429,
///     "response_headers": [["key", "value"], ...],
///     "response_body": "..."
/// }
/// ```
///
/// `status_code` is `null` for entries that never received an upstream response
/// (network / DNS / TLS errors, mid-stream read failures). `response_headers`
/// is an array of `[name, value]` pairs to preserve multi-value header order
/// without collapsing into a JSON object.
#[derive(Debug, Clone, Serialize)]
pub struct RequestEntry {
    pub provider: String,
    pub status_code: Option<u16>,
    pub response_headers: Vec<(String, String)>,
    pub response_body: String,
}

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
    /// The leaf resolved to a provider route whose kind has no translator
    /// from the inbound URL's kind. The pair is unsupported by today's
    /// translator registry — this is an operator-facing configuration
    /// mismatch, not a development gap. Future PRs that add direct
    /// translators (OpenAI ↔ Anthropic, etc.) shrink the set of pairs
    /// that fall into this branch.
    #[error(
        "no translator available from `{kind_in}` to `{kind_out}`",
        kind_in = kind_in.as_str(),
        kind_out = kind_out.as_str(),
    )]
    NoTranslator {
        kind_in: SpecialRouteKind,
        kind_out: SpecialRouteKind,
    },
    /// A translator is registered for the `(kind_in, kind_out)` pair but
    /// the response-side dispatch in `upstream::commit_attempt` doesn't
    /// know how to drive it yet. This is a development gap — whichever
    /// future PR lands the first non-Identity translator must replace
    /// `commit_attempt`'s short-circuit with the real Content-Type-driven
    /// dispatch into `translate_json_response` /
    /// `streaming_response_transducer`. Unreachable today; returning 501
    /// instead of panicking keeps the gateway up if it ever does fire.
    #[error(
        "translator from `{kind_in}` to `{kind_out}` is registered but not yet wired into the \
         dispatch path",
        kind_in = kind_in.as_str(),
        kind_out = kind_out.as_str(),
    )]
    TranslatorNotImplemented {
        kind_in: SpecialRouteKind,
        kind_out: SpecialRouteKind,
    },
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

    /// Failure envelope for upstream-related errors: a 503 (network/non-2xx
    /// upstream response, all-targets-failed) or 504 (routing-entry total
    /// deadline) carrying a structured list of failed upstream attempts.
    /// Constructed by both surfaces — `gateway_handler` (direct dispatch +
    /// routing entries) and `proxy_handler` (network-error path).
    #[error("{message}")]
    UpstreamEnvelope {
        status: StatusCode,
        message: String,
        requests: Vec<RequestEntry>,
    },

    #[error("invalid upstream header value")]
    InvalidUpstreamHeader,
    /// Outbound safety net: the final upstream headers carried a TensorZero
    /// gateway key in a sensitive auth slot. The auth middleware should have
    /// rejected this at inbound (see `tensorzero-auth::middleware`) and the
    /// strip/inject logic should have removed it on the way out — hitting
    /// this means a bug, not a user error.
    #[error("internal: refused to forward TensorZero gateway key in `{header}` header upstream")]
    GatewayKeyLeak { header: String },
    #[error("missing dynamic-credential header `{header_name}`")]
    MissingDynamicCredentialHeader { header_name: String },
    #[error("value of dynamic-credential header `{header_name}` is not valid HTTP-visible ASCII")]
    InvalidDynamicCredentialHeader { header_name: String },
    #[error("AWS signing failed")]
    AwsSigningFailed,
    #[error("GCP auth failed")]
    GcpAuthFailed,
    #[error("AWS region was not resolved (internal invariant)")]
    AwsRegionUnresolved,
    #[error("failed to build response")]
    ResponseBuildFailed,

    /// A [`nanogateway_translate::Translator`] failed. The inner variant
    /// decides the wire status:
    /// - [`TranslateError::MissingField`] and [`TranslateError::RequestShape`]
    ///   → 400 (the client's body didn't match the expected `kind_in`
    ///   shape).
    /// - [`TranslateError::ResponseShape`] → 502 (the upstream's 2xx
    ///   response didn't match the expected `kind_out` shape — gateway
    ///   relayed it, but the upstream gave us bytes we can't decode).
    ///
    /// The inner `TranslateError`'s `Display` impl carries the
    /// schema-specific detail, so the client/operator sees *why* the
    /// translation failed. Identity in this PR can only emit
    /// `MissingField("model")` and an unreachable
    /// `RequestShape(URL-splice-out-of-bounds)`; the remaining variants
    /// fire once real translators land.
    #[error(transparent)]
    Translate(#[from] nanogateway_translate::TranslateError),
}

impl From<nanogateway_config::Denied> for NanogatewayError {
    fn from(denied: nanogateway_config::Denied) -> Self {
        use nanogateway_config::Denied;
        match denied {
            Denied::Workspace(workspace) => Self::WorkspaceNotAllowed { workspace },
            Denied::Model(model) => Self::ModelNotAllowed { model },
            Denied::Region(region) => Self::RegionNotAllowed { region },
            Denied::Route { method, path } => Self::RouteNotAllowed {
                method,
                route: path,
            },
        }
    }
}

impl NanogatewayError {
    /// Status code for the wire response. Rate-limit errors borrow their
    /// status (429 / 503) from `RateLimitError::status_code()`; everything
    /// else picks from the per-category fan-out below.
    pub fn status_code(&self) -> StatusCode {
        use NanogatewayError as E;
        use nanogateway_translate::TranslateError;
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
            | E::NoTranslator { .. }
            | E::AwsRegionMismatch { .. }
            | E::AwsRegionMissing
            | E::InvalidDynamicCredentialHeader { .. } => StatusCode::BAD_REQUEST,
            // Client input failed translation → 400. Upstream's 2xx body
            // failed translation → 502 (we got a response, but the
            // upstream's shape is wrong, so the gateway can't honor it).
            E::Translate(te) => match te {
                TranslateError::MissingField(_) | TranslateError::RequestShape(_) => {
                    StatusCode::BAD_REQUEST
                }
                TranslateError::ResponseShape(_) => StatusCode::BAD_GATEWAY,
            },
            E::RouteNotAllowed { .. }
            | E::WorkspaceNotAllowed { .. }
            | E::ModelNotAllowed { .. }
            | E::ModelNotExtractableFromUrl
            | E::RegionNotAllowed { .. } => StatusCode::FORBIDDEN,
            E::UnknownProvider(_) | E::UnknownGatewayRoute => StatusCode::NOT_FOUND,
            E::MissingDynamicCredentialHeader { .. } => StatusCode::UNAUTHORIZED,
            E::NotImplemented(_) | E::TranslatorNotImplemented { .. } => {
                StatusCode::NOT_IMPLEMENTED
            }
            E::UpstreamEnvelope { status, .. } => *status,
            E::RoutingEntryTimeout { .. } => StatusCode::GATEWAY_TIMEOUT,
            E::InvalidUpstreamHeader
            | E::GatewayKeyLeak { .. }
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
        match self {
            // RateLimit owns its own response shape (429 + JSON body +
            // `Retry-After`, or 503 JSON envelope). Delegate so its existing
            // test coverage and wire format remain authoritative.
            NanogatewayError::RateLimit(err) => rate_limiting::error_response(&err),

            // Upstream-failure envelope: 503 or 504 carrying a `requests[]`
            // array of failed upstream attempts.
            NanogatewayError::UpstreamEnvelope {
                status,
                message,
                requests,
            } => json_response(
                status,
                serde_json::json!({
                    "error": {
                        "message": message,
                        "requests": requests,
                    }
                }),
            ),

            // Default: uniform JSON shape `{"error": {"message": "<display>"}}`
            // for self-generated errors (validation, allowlist denial, schema
            // mismatch, AWS/GCP credential failures, unknown routes, etc.).
            // The status code stays the variant-specific value from
            // `status_code()`. Upstream responses (any status) still forward
            // verbatim via `commit_attempt` — this envelope only fires for
            // errors the gateway generates itself.
            other => {
                let status = other.status_code();
                let message = other.to_string();
                json_response(
                    status,
                    serde_json::json!({ "error": { "message": message } }),
                )
            }
        }
    }
}

/// Serialize `body` to `application/json` and emit at the given status.
/// If `serde_json::to_vec` fails (effectively impossible for the shapes we
/// build), bail with a 500 rather than emitting a misleading
/// success-shaped status with an empty body.
fn json_response(status: StatusCode, body: serde_json::Value) -> Response {
    let bytes = match serde_json::to_vec(&body) {
        Ok(bytes) => bytes,
        Err(_) => {
            let mut resp = Response::new(Body::empty());
            *resp.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
            return resp;
        }
    };
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(bytes))
        .unwrap_or_else(|_| {
            let mut resp = Response::new(Body::empty());
            *resp.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
            resp
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nanogateway_config::Interval;
    use nanogateway_core::Resource;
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
            NanogatewayError::UpstreamEnvelope {
                status: StatusCode::SERVICE_UNAVAILABLE,
                message: "boom".into(),
                requests: Vec::new(),
            }
            .status_code(),
            StatusCode::SERVICE_UNAVAILABLE,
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
        let (status, body, ct) = body_bytes(resp).await;
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(ct.as_deref(), Some("application/json"));
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("json body");
        assert_eq!(
            parsed["error"]["message"].as_str(),
            Some("routing entry `fast` timed out after 50 ms"),
        );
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
    async fn into_response_renders_json_envelope_with_message_field() {
        let err = NanogatewayError::UnknownProvider("openai".into());
        let resp = err.into_response();
        let (status, body, ct) = body_bytes(resp).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(ct.as_deref(), Some("application/json"));
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("json body");
        assert_eq!(
            parsed["error"]["message"].as_str(),
            Some("unknown provider: openai"),
        );
    }

    #[tokio::test]
    async fn into_response_upstream_envelope_renders_503_json_with_requests() {
        let err = NanogatewayError::UpstreamEnvelope {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: "upstream `openai` request failed: dns lookup failed".to_owned(),
            requests: vec![RequestEntry {
                provider: "openai".to_owned(),
                status_code: None,
                response_headers: Vec::new(),
                response_body: "dns lookup failed".to_owned(),
            }],
        };
        let resp = err.into_response();
        let (status, body, ct) = body_bytes(resp).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(ct.as_deref(), Some("application/json"));
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert!(
            parsed["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("dns lookup failed"),
        );
        let requests = parsed["error"]["requests"]
            .as_array()
            .expect("requests array");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["provider"], "openai");
        assert!(
            requests[0]["status_code"].is_null(),
            "network-error entries must serialize `status_code` as JSON null",
        );
    }

    #[tokio::test]
    async fn into_response_upstream_envelope_504_status_is_preserved() {
        let err = NanogatewayError::UpstreamEnvelope {
            status: StatusCode::GATEWAY_TIMEOUT,
            message: "routing entry `fast` timed out after 50 ms".to_owned(),
            requests: Vec::new(),
        };
        let resp = err.into_response();
        let (status, body, _) = body_bytes(resp).await;
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert_eq!(
            parsed["error"]["message"],
            "routing entry `fast` timed out after 50 ms",
        );
    }

    #[tokio::test]
    async fn into_response_aws_region_mismatch_includes_both_values() {
        let err = NanogatewayError::AwsRegionMismatch {
            url: "us-east-1".into(),
            header: "us-west-2".into(),
        };
        let resp = err.into_response();
        let (status, body, ct) = body_bytes(resp).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(ct.as_deref(), Some("application/json"));
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("json body");
        let message = parsed["error"]["message"]
            .as_str()
            .expect("error.message string");
        assert!(
            message.contains("us-east-1") && message.contains("us-west-2"),
            "both region values must appear in error.message, got `{message}`",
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

    #[tokio::test]
    async fn into_response_upstream_envelope_serializes_null_status_for_network_entry() {
        let err = NanogatewayError::UpstreamEnvelope {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: "upstream `openai` request failed".to_owned(),
            requests: vec![RequestEntry {
                provider: "openai".to_owned(),
                status_code: None,
                response_headers: Vec::new(),
                response_body: "dns lookup failed".to_owned(),
            }],
        };
        let resp = err.into_response();
        let (_, body, _) = body_bytes(resp).await;
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("json");
        // `null`, not 0 or missing. `serde_json::Value::Null` is the literal
        // expected by the wire contract for network-error entries.
        assert!(parsed["error"]["requests"][0]["status_code"].is_null());
    }

    #[tokio::test]
    async fn into_response_upstream_envelope_preserves_request_order() {
        let err = NanogatewayError::UpstreamEnvelope {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: "all targets failed".to_owned(),
            requests: vec![
                RequestEntry {
                    provider: "a".to_owned(),
                    status_code: Some(500),
                    response_headers: Vec::new(),
                    response_body: String::new(),
                },
                RequestEntry {
                    provider: "b".to_owned(),
                    status_code: Some(503),
                    response_headers: Vec::new(),
                    response_body: String::new(),
                },
                RequestEntry {
                    provider: "c".to_owned(),
                    status_code: None,
                    response_headers: Vec::new(),
                    response_body: String::new(),
                },
            ],
        };
        let resp = err.into_response();
        let (_, body, _) = body_bytes(resp).await;
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("json");
        let providers: Vec<&str> = parsed["error"]["requests"]
            .as_array()
            .expect("array")
            .iter()
            .map(|e| e["provider"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(providers, vec!["a", "b", "c"]);
    }

    #[test]
    fn rate_limit_from_conversion_is_wired() {
        let rl = RateLimitError::BackendUnavailable(
            nanogateway_rate_limiting::BackendError::Unavailable("boom".into()),
        );
        let err: NanogatewayError = rl.into();
        assert_eq!(err.status_code(), StatusCode::SERVICE_UNAVAILABLE);
    }
}
