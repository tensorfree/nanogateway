use bytes::Bytes;
use http::{HeaderMap, StatusCode, request::Parts};

use crate::ctx::TranslateCtx;
use crate::error::TranslateError;
use crate::response::{TranslatedJsonResponse, TranslatedRequest};
use crate::rewrite::{rewrite_body_model, rewrite_url_model_in_path, strip_gateway_prefix};
use crate::sse::SseResponseTransducer;
use crate::translator::Translator;

/// The `kind_in == kind_out` passthrough translator.
///
/// On the request side it absorbs the gateway's existing model-rewrite
/// step: body-based schemas get the JSON `"model"` field replaced; URL-
/// based schemas get the captured model token spliced in the path. On the
/// response side it is a true passthrough, but the gateway's hot path
/// short-circuits `Identity` before invoking the response methods so the
/// stub allocations are never paid in production. The response stubs
/// exist for direct unit testing and for future compositional use (v3).
///
/// Reachable only via [`crate::resolve`] — there is no construct-it-
/// yourself API surface, since a leaked `Identity` whose `kind_in` and
/// `kind_out` disagree would be a meaningless object.
pub struct Identity;

pub(crate) static IDENTITY: Identity = Identity;

impl Translator for Identity {
    fn translate_request(
        &self,
        ctx: &TranslateCtx<'_>,
        inbound_parts: &Parts,
        inbound_body_bytes: &Bytes,
        inbound_body: &serde_json::Value,
    ) -> Result<TranslatedRequest, TranslateError> {
        match ctx.url_model_range.clone() {
            // URL-based kind_in: the model lives in the URL, not the body.
            // Forward the body verbatim. Build `path_override` as the
            // *upstream-direct* path: splice the resolved model into the
            // inbound URL, then strip the `/v1/gateway/<schema>/` prefix
            // so the dispatcher can use the result verbatim without
            // re-running its own derivation. This matches the doc's
            // contract that translators "fully own path construction" for
            // URL-based `kind_out`.
            Some(range) => {
                let spliced = rewrite_url_model_in_path(inbound_parts.uri.path(), range, ctx.model)
                    .ok_or_else(|| {
                        TranslateError::RequestShape(
                            "URL model-token range is out of bounds or non-UTF-8 aligned"
                                .to_owned(),
                        )
                    })?;
                let path_override = strip_gateway_prefix(&spliced).ok_or_else(|| {
                    TranslateError::RequestShape(format!(
                        "inbound URL `{spliced}` did not start with `/v1/gateway/<schema>/`"
                    ))
                })?;
                Ok(TranslatedRequest {
                    body: inbound_body_bytes.clone(),
                    parsed_body: inbound_body.clone(),
                    path_override: Some(path_override),
                    extra_headers: Vec::new(),
                    strip_headers: Vec::new(),
                })
            }
            // Body-based kind_in: splice the resolved model into the JSON
            // `"model"` field and re-serialize.
            None => {
                let (body, parsed_body) = rewrite_body_model(inbound_body.clone(), ctx.model)?;
                Ok(TranslatedRequest {
                    body,
                    parsed_body,
                    path_override: None,
                    extra_headers: Vec::new(),
                    strip_headers: Vec::new(),
                })
            }
        }
    }

    fn translate_json_response(
        &self,
        _ctx: &TranslateCtx<'_>,
        upstream_status: StatusCode,
        upstream_headers: &HeaderMap,
        upstream_body: &[u8],
    ) -> Result<TranslatedJsonResponse, TranslateError> {
        Ok(TranslatedJsonResponse {
            status: upstream_status,
            headers: upstream_headers.clone(),
            body: Bytes::copy_from_slice(upstream_body),
        })
    }

    fn streaming_response_transducer(
        &self,
        _ctx: &TranslateCtx<'_>,
        _upstream_status: StatusCode,
        _upstream_headers: &HeaderMap,
    ) -> Result<Box<dyn SseResponseTransducer>, TranslateError> {
        Ok(Box::new(IdentitySseTransducer))
    }

    fn is_identity(&self) -> bool {
        true
    }
}

struct IdentitySseTransducer;

impl SseResponseTransducer for IdentitySseTransducer {
    fn feed(&mut self, chunk: &[u8]) -> Result<Vec<Bytes>, TranslateError> {
        if chunk.is_empty() {
            Ok(Vec::new())
        } else {
            Ok(vec![Bytes::copy_from_slice(chunk)])
        }
    }

    fn finish(&mut self) -> Result<Vec<Bytes>, TranslateError> {
        Ok(Vec::new())
    }
}
