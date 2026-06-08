//! # Wire-format roundtrip suite — the hard rule of the translation model
//!
//! The architecture is **N adapters, not N²**: each provider format converts ONLY to/from the
//! canonical `UnifiedCall`/`UnifiedResponse`, never pairwise to other providers. The rule that
//! keeps that honest:
//!
//! > **Same-provider roundtrip must be lossless for supported fields.**
//!
//! So adding a provider is "make its roundtrip suite pass," not "thread branches through the
//! gateway." Each test takes a representative wire body, parses it to the canonical shape,
//! serializes it back, and parses AGAIN — asserting the two canonical values are identical.
//! (Cross-provider translation is *composed* from these halves and is NOT lossless — that's
//! what the `TranslationVerdict` in `chapter_8_translation.rs` is for.)
//!
//! Coverage is deliberately a small slice (messages, max_tokens, tools, response_format) — the
//! point is the discipline, not field-completeness. Unmodeled fields are out of scope by
//! design; the suite only claims losslessness for what the adapter models.

use spike::domain::targets::WireFormatId;
use spike::wire::{default_registry, WireFormatAdapter};

fn adapter(id: &str) -> std::sync::Arc<dyn WireFormatAdapter> {
    default_registry().get(&WireFormatId(id.into())).expect("adapter registered").clone()
}

/// wire → UnifiedCall → wire → UnifiedCall, asserting the two canonical calls are equal.
fn assert_request_roundtrips(format: &str, wire: &str) {
    let a = adapter(format);
    let u1 = a.parse_request(wire.as_bytes()).expect("parse 1");
    let wire2 = a.serialize_request(&u1).expect("serialize");
    let u2 = a.parse_request(&wire2).expect("parse 2");
    assert_eq!(u1, u2, "{format}: request roundtrip dropped/changed a supported field");
}

fn assert_response_roundtrips(format: &str, wire: &str) {
    let a = adapter(format);
    let u1 = a.parse_response(wire.as_bytes()).expect("parse 1");
    let wire2 = a.serialize_response(&u1).expect("serialize");
    let u2 = a.parse_response(&wire2).expect("parse 2");
    assert_eq!(u1, u2, "{format}: response roundtrip dropped/changed a supported field");
}

/// OpenAI request with the modeled fields: messages, max_tokens, a tool def, response_format.
#[test]
fn openai_request_roundtrips() {
    assert_request_roundtrips(
        "openai-chat-completions",
        r#"{
            "model": "gpt-4o",
            "messages": [{"role":"user","content":"weather?"}],
            "max_tokens": 256,
            "tools": [{"type":"function","function":{
                "name":"get_weather",
                "description":"look up weather",
                "parameters":{"type":"object","properties":{"city":{"type":"string"}}}
            }}],
            "response_format": {"type":"json-schema","name":"w","schema":{"type":"object"}}
        }"#,
    );
}

/// Anthropic request: messages, max_tokens, and a tool (its `input_schema` shape).
#[test]
fn anthropic_request_roundtrips() {
    assert_request_roundtrips(
        "anthropic-messages",
        r#"{
            "model": "claude-opus-4-8",
            "messages": [{"role":"user","content":"weather?"}],
            "max_tokens": 256,
            "tools": [{
                "name":"get_weather",
                "description":"look up weather",
                "input_schema":{"type":"object","properties":{"city":{"type":"string"}}}
            }]
        }"#,
    );
}

#[test]
fn openai_response_roundtrips() {
    assert_response_roundtrips(
        "openai-chat-completions",
        r#"{"id":"x","object":"chat.completion",
            "choices":[{"index":0,"message":{"role":"assistant","content":"Tokyo"},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":31,"completion_tokens":8}}"#,
    );
}

#[test]
fn anthropic_response_roundtrips() {
    assert_response_roundtrips(
        "anthropic-messages",
        r#"{"role":"assistant","content":[{"type":"text","text":"Tokyo"}],
            "usage":{"input_tokens":31,"output_tokens":8}}"#,
    );
}
