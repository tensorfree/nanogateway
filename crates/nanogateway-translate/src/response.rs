use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};

/// Output of [`Translator::translate_request`](crate::Translator::translate_request).
///
/// `body` and `parsed_body` represent the rewritten request bytes that
/// should be forwarded to the upstream. `path_override`, when `Some`, tells
/// the dispatcher to use the given path instead of deriving one from the
/// inbound URL — required when `kind_out` carries the model in the URL
/// (e.g. Gemini `:generateContent`) and the inbound path can't be
/// strip-and-substituted. Identity sets `path_override` only when
/// `url_model_range` is `Some` (URL-based kind_in passthrough); body-based
/// passthroughs leave it `None` and the dispatcher's existing path logic
/// takes over.
#[derive(Debug)]
pub struct TranslatedRequest {
    pub body: Bytes,
    pub parsed_body: serde_json::Value,
    pub path_override: Option<String>,
    pub extra_headers: Vec<(HeaderName, HeaderValue)>,
    pub strip_headers: Vec<HeaderName>,
}

/// Output of [`Translator::translate_json_response`](crate::Translator::translate_json_response).
///
/// Carries fully-buffered response bytes shaped for `kind_in`. The
/// dispatcher uses `status` and `headers` to construct the client-facing
/// response. Identity returns the upstream values unchanged.
#[derive(Debug)]
pub struct TranslatedJsonResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}
