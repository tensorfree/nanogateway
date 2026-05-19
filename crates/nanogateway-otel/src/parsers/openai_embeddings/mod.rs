//! OpenAI Embeddings parser (POST /v1/embeddings).
//!
//! Mirror of [`crate::parsers::openai_chat`], minus everything embeddings
//! doesn't support: no messages, no tools, no sampling, no streaming, no
//! finish reasons. Only the request model and the response model + token
//! usage are surfaced.

pub mod types;

use crate::extractor::{IntoGenAi, loose_extract, loose_extract_from_value};
use crate::loose::{Fallible, Loose, ParseErrorScope};
use crate::parts::{
    EmbeddingsRequestParts, EmbeddingsResponseParts, RequestParts, ResponseParts, TokenUsage,
};
use serde_json::Value;
pub use types::{OpenAIEmbeddingsRequest, OpenAIEmbeddingsResponse, OpenAIEmbeddingsUsage};

impl IntoGenAi<RequestParts> for OpenAIEmbeddingsRequest {
    fn into_gen_ai(self, _scope: &ParseErrorScope) -> RequestParts {
        // Spec `gen_ai.request.encoding_formats` is string[]; OpenAI carries
        // a single value, so wrap it as a one-element vec.
        let encoding_formats: Option<Fallible<Vec<String>>> =
            self.encoding_format.map(|f| match f {
                Fallible::Ok(s) => Fallible::Ok(vec![s]),
                Fallible::Err(e) => Fallible::Err(e),
            });
        RequestParts::Embeddings(EmbeddingsRequestParts {
            model: self.model,
            encoding_formats,
        })
    }
}

impl IntoGenAi<ResponseParts> for OpenAIEmbeddingsResponse {
    fn into_gen_ai(self, _scope: &ParseErrorScope) -> ResponseParts {
        let usage: TokenUsage = match self.usage.and_then(Fallible::into_ok) {
            Some(u) => TokenUsage {
                input: u.prompt_tokens,
                // OpenAI's embeddings response carries no completion_tokens.
                output: None,
                cache_creation: None,
                cache_read: None,
                reasoning: None,
            },
            None => TokenUsage::default(),
        };
        ResponseParts::Embeddings(EmbeddingsResponseParts {
            response_model: self.model,
            usage,
        })
    }
}

/// Takes a pre-parsed [`Value`] so the proxy can share its single body
/// parse with model extraction. The `_parts` argument is unused by
/// OpenAI's embeddings parser — it exists to match the shared
/// [`crate::parsers::RequestParser`] signature.
pub fn parse_request(_parts: &http::request::Parts, value: &Value) -> Loose<RequestParts> {
    loose_extract_from_value::<OpenAIEmbeddingsRequest, RequestParts>(value)
}

pub fn parse_response(bytes: &[u8]) -> Loose<ResponseParts> {
    loose_extract::<OpenAIEmbeddingsResponse, ResponseParts>(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parsers::shared::test_helpers::{
        loose_embeddings, loose_embeddings_response, opt_ok,
    };

    /// Test helper: parse bytes into a `Value` and dispatch to
    /// [`super::parse_request`] with an empty `http::request::Parts`.
    /// The production parser takes both a request head (unused for
    /// embeddings) and a pre-parsed `Value`, so test inputs need a
    /// bytes → Value step.
    fn parse_request_from_bytes(bytes: &[u8]) -> Loose<RequestParts> {
        let v: serde_json::Value = serde_json::from_slice(bytes).expect("test json");
        let parts = http::Request::new(()).into_parts().0;
        super::parse_request(&parts, &v)
    }

    #[test]
    fn parse_request_extracts_model() {
        let bytes = br#"{"model":"text-embedding-3-small","input":"hello"}"#;
        let loose = loose_embeddings(parse_request_from_bytes(bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        assert_eq!(opt_ok(&loose.value.model), "text-embedding-3-small");
        // Without `encoding_format` in the body, the spec attribute stays unset.
        assert!(loose.value.encoding_formats.is_none());
    }

    #[test]
    fn parse_request_wraps_encoding_format_in_vec() {
        let bytes =
            br#"{"model":"text-embedding-3-small","input":"hello","encoding_format":"base64"}"#;
        let loose = loose_embeddings(parse_request_from_bytes(bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        assert_eq!(
            opt_ok(&loose.value.encoding_formats).as_slice(),
            &["base64".to_owned()]
        );
    }

    #[test]
    fn parse_request_tolerates_array_input_and_extras() {
        // `input` can be string | [string] | [int] | [[int]]; the mirror
        // drops it entirely so all shapes parse identically. Extras like
        // `dimensions` and `user` are also ignored. `encoding_format` is
        // captured into the OTel attribute.
        let bytes = br#"{"model":"text-embedding-3-large","input":["a","b"],"dimensions":512,"encoding_format":"float","user":"u-1"}"#;
        let loose = loose_embeddings(parse_request_from_bytes(bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        assert_eq!(opt_ok(&loose.value.model), "text-embedding-3-large");
        assert_eq!(
            opt_ok(&loose.value.encoding_formats).as_slice(),
            &["float".to_owned()]
        );
    }

    #[test]
    fn parse_response_populates_model_and_input_tokens() {
        let bytes = br#"{
            "object":"list",
            "data":[{"object":"embedding","index":0,"embedding":[0.1,0.2,0.3]}],
            "model":"text-embedding-3-small",
            "usage":{"prompt_tokens":5,"total_tokens":5}
        }"#;
        let loose = loose_embeddings_response(parse_response(bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        assert_eq!(
            opt_ok(&loose.value.response_model),
            "text-embedding-3-small"
        );
        assert_eq!(
            loose
                .value
                .usage
                .input
                .as_ref()
                .and_then(Fallible::as_ok)
                .copied(),
            Some(5)
        );
        assert!(loose.value.usage.output.is_none());
    }

    #[test]
    fn parse_response_handles_missing_usage() {
        let bytes = br#"{"model":"text-embedding-3-small","data":[]}"#;
        let loose = loose_embeddings_response(parse_response(bytes));
        assert!(loose.is_ok(), "errors: {:?}", loose.errors);
        assert!(loose.value.usage.is_empty());
        assert_eq!(
            opt_ok(&loose.value.response_model),
            "text-embedding-3-small"
        );
    }

    #[test]
    fn parse_response_invalid_json_surfaces_error() {
        let loose = parse_response(b"<not json>");
        assert!(!loose.errors.is_empty());
    }
}
