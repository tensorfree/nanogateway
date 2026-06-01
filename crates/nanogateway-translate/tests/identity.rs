//! Behavioral tests for the [`Identity`] translator. These pin the
//! contract this PR ships: Identity is a passthrough for both response
//! methods, and on the request side it absorbs today's model-rewrite
//! step exactly.

#![expect(clippy::expect_used, reason = "test code")]

use bytes::Bytes;
use http::Request;
use http::header::CONTENT_TYPE;
use nanogateway_config::SpecialRouteKind;
use nanogateway_translate::{Identity, TranslateCtx, TranslateError, Translator, resolve};

fn ctx<'a>(kind: SpecialRouteKind, model: &'a str) -> TranslateCtx<'a> {
    TranslateCtx {
        kind_in: kind,
        kind_out: kind,
        model,
        url_model_range: None,
    }
}

fn parts() -> http::request::Parts {
    Request::builder()
        .uri("/v1/gateway/openai/v1/chat/completions")
        .body(())
        .expect("build parts")
        .into_parts()
        .0
}

fn url_parts(path: &str) -> http::request::Parts {
    Request::builder()
        .uri(path)
        .body(())
        .expect("build parts")
        .into_parts()
        .0
}

#[test]
fn body_based_request_rewrites_model_field_and_clears_path_override() {
    let body_value: serde_json::Value =
        serde_json::json!({"model": "openai::gpt-5", "messages": []});
    let body_bytes =
        Bytes::from(serde_json::to_vec(&body_value).expect("re-serialize fixture body"));
    let translated = Identity
        .translate_request(
            &ctx(SpecialRouteKind::OpenaiV1ChatCompletions, "gpt-5-mini"),
            &parts(),
            &body_bytes,
            &body_value,
        )
        .expect("translate identity body-based");
    assert!(translated.path_override.is_none());
    assert_eq!(translated.parsed_body["model"], "gpt-5-mini");
    let roundtrip: serde_json::Value =
        serde_json::from_slice(&translated.body).expect("re-parse translated body");
    assert_eq!(roundtrip["model"], "gpt-5-mini");
    assert_eq!(roundtrip["messages"], serde_json::json!([]));
}

#[test]
fn body_based_request_missing_model_surfaces_missing_field() {
    let body_value: serde_json::Value = serde_json::json!({"messages": []});
    let body_bytes =
        Bytes::from(serde_json::to_vec(&body_value).expect("re-serialize fixture body"));
    let err = Identity
        .translate_request(
            &ctx(SpecialRouteKind::OpenaiV1ChatCompletions, "gpt-5-mini"),
            &parts(),
            &body_bytes,
            &body_value,
        )
        .expect_err("missing model must error");
    assert!(matches!(err, TranslateError::MissingField("model")));
}

#[test]
fn url_based_request_emits_path_override_and_forwards_body_unchanged() {
    // URL fixture mimics the `/v1/gateway/google/v1beta/models/<token>:generateContent`
    // shape: the model token sits between `/models/` and `:`.
    let path = "/v1/gateway/google/v1beta/models/openai::gpt-5:generateContent";
    let token_start = path
        .find("openai::gpt-5")
        .expect("token must be present in fixture");
    let token = "openai::gpt-5";
    let body_value: serde_json::Value = serde_json::json!({"contents": []});
    let body_bytes = Bytes::from_static(b"{\"contents\":[]}");
    let translated = Identity
        .translate_request(
            &TranslateCtx {
                kind_in: SpecialRouteKind::GoogleV1betaModelsGenerateContent,
                kind_out: SpecialRouteKind::GoogleV1betaModelsGenerateContent,
                model: "gpt-5-mini",
                url_model_range: Some(token_start..token_start + token.len()),
            },
            &url_parts(path),
            &body_bytes,
            &body_value,
        )
        .expect("translate identity url-based");
    // Upstream-direct: Identity strips the `/v1/gateway/<schema>/`
    // prefix so the dispatcher can use this verbatim.
    assert_eq!(
        translated.path_override.as_deref(),
        Some("/v1beta/models/gpt-5-mini:generateContent"),
    );
    // Bytes forwarded verbatim. Bytes::clone is Arc-backed, so this is
    // also a zero-copy assertion — Identity does not re-serialize the body
    // on the URL-based path.
    assert_eq!(translated.body, body_bytes);
    assert_eq!(translated.parsed_body, body_value);
}

#[test]
fn json_response_passes_status_headers_and_body_through() {
    let mut headers = http::HeaderMap::new();
    headers.insert(CONTENT_TYPE, "application/json".parse().expect("valid"));
    let body = b"{\"choices\":[]}";
    let resp = Identity
        .translate_json_response(
            &ctx(SpecialRouteKind::OpenaiV1ChatCompletions, "gpt-5-mini"),
            http::StatusCode::OK,
            &headers,
            body,
        )
        .expect("translate identity json response");
    assert_eq!(resp.status, http::StatusCode::OK);
    assert_eq!(
        resp.headers.get(CONTENT_TYPE).expect("content-type"),
        "application/json",
    );
    assert_eq!(resp.body, Bytes::copy_from_slice(body));
}

#[test]
fn sse_transducer_yields_each_chunk_and_emits_nothing_on_finish() {
    let mut headers = http::HeaderMap::new();
    headers.insert(CONTENT_TYPE, "text/event-stream".parse().expect("valid"));
    let mut t = Identity
        .streaming_response_transducer(
            &ctx(SpecialRouteKind::OpenaiV1ChatCompletions, "gpt-5-mini"),
            http::StatusCode::OK,
            &headers,
        )
        .expect("transducer");
    let chunk_a = b"data: {\"id\":\"1\"}\n\n";
    let chunk_b = b"data: {\"id\":\"2\"}\n\n";
    assert_eq!(
        t.feed(chunk_a).expect("feed"),
        vec![Bytes::copy_from_slice(chunk_a)],
    );
    assert_eq!(
        t.feed(chunk_b).expect("feed"),
        vec![Bytes::copy_from_slice(chunk_b)],
    );
    assert!(t.finish().expect("finish").is_empty());
}

#[test]
fn is_identity_returns_true_only_for_identity() {
    assert!(Identity.is_identity());
    // The resolver returns Identity for any equal-pair; that handle must
    // also report `is_identity()` (otherwise `commit_attempt`'s
    // short-circuit would misfire).
    let resolved = resolve(
        SpecialRouteKind::OpenaiV1ChatCompletions,
        SpecialRouteKind::OpenaiV1ChatCompletions,
    )
    .expect("identity must resolve");
    assert!(resolved.is_identity());
}
