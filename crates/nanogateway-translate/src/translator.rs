use bytes::Bytes;
use http::HeaderMap;
use http::StatusCode;
use http::request::Parts;

use crate::ctx::TranslateCtx;
use crate::error::TranslateError;
use crate::response::{TranslatedJsonResponse, TranslatedRequest};
use crate::sse::SseResponseTransducer;

/// Translates a `(kind_in, kind_out)` request/response pair.
///
/// One trait, three methods. Request translation is buffered; response
/// translation is split into a JSON method (pure function) and an SSE
/// method (stateful transducer) so impls don't pay state-machine cost for
/// the JSON case. The dispatcher chooses between the two based on the
/// upstream Content-Type, mirroring the existing OTel parser dispatch.
///
/// Both response methods are mandatory: a translator that can't stream is
/// half-shipped for an LLM gateway, and forcing both at registration time
/// surfaces incomplete pairs at deploy rather than during a `stream:
/// true` incident. Identity satisfies both with passthrough stubs.
pub trait Translator: Send + Sync {
    /// Reshape the inbound request body into `kind_out` shape.
    ///
    /// `inbound_body_bytes` and `inbound_body` are two views of the same
    /// request body. Real translators typically work from the parsed
    /// `Value`; `Identity`'s URL-based passthrough returns the original
    /// `Bytes` verbatim to avoid a re-serialize per request.
    fn translate_request(
        &self,
        ctx: &TranslateCtx<'_>,
        inbound_parts: &Parts,
        inbound_body_bytes: &Bytes,
        inbound_body: &serde_json::Value,
    ) -> Result<TranslatedRequest, TranslateError>;

    /// Reshape a non-streaming 2xx upstream response into `kind_in` shape.
    /// Pure function — no state carried between calls.
    fn translate_json_response(
        &self,
        ctx: &TranslateCtx<'_>,
        upstream_status: StatusCode,
        upstream_headers: &HeaderMap,
        upstream_body: &[u8],
    ) -> Result<TranslatedJsonResponse, TranslateError>;

    /// Construct the per-request transducer for a streaming 2xx response.
    /// The dispatcher then drives it via
    /// [`SseResponseTransducer::feed`] / [`SseResponseTransducer::finish`].
    fn streaming_response_transducer(
        &self,
        ctx: &TranslateCtx<'_>,
        upstream_status: StatusCode,
        upstream_headers: &HeaderMap,
    ) -> Result<Box<dyn SseResponseTransducer>, TranslateError>;

    /// `true` only for the `Identity` impl (i.e. `kind_in == kind_out`
    /// passthrough). The gateway uses this as a hot-path fast check to
    /// skip translation wiring entirely; real translators always return
    /// `false` (the default).
    fn is_identity(&self) -> bool {
        false
    }
}
