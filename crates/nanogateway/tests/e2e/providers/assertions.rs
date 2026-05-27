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

/// Concatenates `choices[0].delta.content` across every `data:` frame of
/// an OpenAI-style SSE chat-completions stream.
///
/// Substring-searching the raw body for an expected word (e.g. "Tokyo")
/// is fragile: a tokenizer can split the word across deltas (e.g.
/// `"**Tok"`, `"yo**."` when the model wraps the answer in markdown bold)
/// and the substring then never appears contiguously. Reassembling the
/// content deltas is what an OpenAI SDK client does internally; this
/// helper mirrors that so the assertion sees the same text a real client
/// would.
///
/// Returns an empty string for non-OpenAI streams (e.g. Gemini's
/// `alt=sse`) — pair with [`assert_openai_sse_stream`] to confirm the
/// stream shape before relying on the extracted content.
pub fn extract_openai_sse_content(body: &str) -> String {
    body.lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim_start)
        .filter(|line| *line != "[DONE]")
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|v| {
            v["choices"][0]["delta"]["content"]
                .as_str()
                .map(str::to_owned)
        })
        .collect()
}
