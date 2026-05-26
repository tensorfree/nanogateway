//! Shared assertion helpers for provider e2e tests.
//!
//! Kept narrow on purpose — provider wire formats differ (Anthropic
//! `/v1/messages`, Bedrock SigV4, Vertex OAuth, Gemini native SSE without
//! `[DONE]`) so most provider-specific shape checks belong in their own
//! files. The helpers here capture the two checks that genuinely repeat
//! across OpenAI-wire-format providers (OpenAI, OpenRouter, and any
//! future OpenAI-compatible host).

/// Asserts that `body` is an OpenAI-style error envelope:
/// valid JSON with a top-level `error` object.
///
/// Substring-matching the word "error" would falsely pass on bodies like
/// `"errored: ..."` or a nested `"error_code": ...`, so this parses and
/// inspects the JSON shape explicitly.
pub fn assert_openai_error_envelope(body: &str) {
    let parsed: serde_json::Value = serde_json::from_str(body)
        .unwrap_or_else(|e| panic!("error response was not valid JSON ({e}): {body}"));
    assert!(
        parsed
            .get("error")
            .is_some_and(serde_json::Value::is_object),
        "expected an `error` object in the JSON envelope, got: {body}"
    );
}

/// Asserts that `body` is an OpenAI-style SSE stream: more than one
/// `data:` frame and a terminal `[DONE]` event.
///
/// Counting `data:` prefixes is a cheap proxy for "this came over the
/// wire as SSE frames" — collecting `.text()` on a buffered 200
/// pretending to be a stream would otherwise pass an `assert_eq!(status,
/// 200)` check. The `[DONE]` terminator is an OpenAI convention and is
/// *not* emitted by Gemini's `alt=sse` stream, so this helper is
/// OpenAI-wire-format specific.
pub fn assert_openai_sse_stream(body: &str) {
    let data_frames = body.lines().filter(|l| l.starts_with("data:")).count();
    assert!(
        data_frames > 1,
        "expected >1 SSE `data:` frame in the streamed response, got {data_frames}: {body}"
    );
    assert!(
        body.contains("[DONE]"),
        "expected `[DONE]` terminator in the SSE stream, got: {body}"
    );
}
