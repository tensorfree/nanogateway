//! Wire — vendor protocol adapters + the format registry.
//!
//! Per targets.md → Wire Format: the bridge between network primitives
//! (bytes) and business-domain concepts (UnifiedCall + UnifiedResponse).
//!
//! Three real adapters demonstrate the WireFormatAdapter contract:
//!   * `anthropic` — Anthropic Messages JSON + SSE stream
//!   * `openai`    — OpenAI Chat Completions JSON + SSE stream
//!   * `passthrough` — generic raw-bytes carrier (per `targets.md`'s
//!     Registry-over-OpenAPI escape hatch)
//!
//! The `format` + `registry` modules carry the trait + lookup. (There is deliberately
//! NO MCP wire adapter: a tool call rides the byte-blind `Forwarder` like any other
//! transport — see the `mcp` plugin and Chapter 13 — so the gateway needs no
//! MCP-specific wire translation layer.)

pub mod anthropic;
pub mod format;
pub mod openai;
pub mod passthrough;
pub mod registry;

use std::sync::Arc;

pub use format::WireFormatAdapter;
pub use registry::WireFormatRegistry;

/// Iterate the `data:` payloads of an SSE stream — the shared framing both wire adapters parse.
/// Splits on blank-line block boundaries, yields each block's `data: ` payload (ignoring any
/// `event:` line, and skipping blank blocks + the `[DONE]` sentinel). The per-vendor JSON shape
/// *inside* each payload is the caller's concern; this framing must agree byte-for-byte across
/// adapters for record/replay faithfulness, so it lives in ONE place rather than copy-pasted.
pub(crate) fn sse_data_payloads(text: &str) -> impl Iterator<Item = &str> {
    text.split("\n\n")
        .filter_map(|block| block.lines().find_map(|l| l.strip_prefix("data: ")))
        .map(str::trim)
        .filter(|p| !p.is_empty() && *p != "[DONE]")
}

/// Default-populated registry — the three real adapters + the spike's mocks.
pub fn default_registry() -> WireFormatRegistry {
    let mut r = WireFormatRegistry::new();
    r.register(Arc::new(anthropic::AnthropicMessages::new()));
    r.register(Arc::new(openai::OpenAiChatCompletions::new()));
    r.register(Arc::new(openai::OpenAiEmbeddings::new()));
    r.register(Arc::new(passthrough::Passthrough::new()));
    r
}

#[cfg(test)]
mod tests {
    //! Model extraction is the format's job (F43): each modeled adapter reads the
    //! model from ITS shape; the byte-blind Passthrough reads nothing.
    use super::*;
    use crate::domain::targets::WireFormatId;

    fn adapter(id: &str) -> Arc<dyn WireFormatAdapter> {
        default_registry().get(&WireFormatId(id.into())).unwrap().clone()
    }

    #[test]
    fn each_format_extracts_its_own_model() {
        // Anthropic Messages → top-level model.
        let anthropic = adapter("anthropic-messages");
        let body = br#"{"model":"claude-haiku-4-5","messages":[]}"#;
        assert_eq!(anthropic.extract_model(body).unwrap().0, "claude-haiku-4-5");

        // OpenAI Chat Completions.
        let openai = adapter("openai-chat-completions");
        let chat = br#"{"model":"gpt-5","messages":[]}"#;
        assert_eq!(openai.extract_model(chat).unwrap().0, "gpt-5");

        // OpenAI EMBEDDINGS is its OWN format — it reads the model from the
        // embeddings body shape (a different format, not the chat adapter).
        let embeddings = adapter("openai-embeddings");
        let embed = br#"{"model":"text-embedding-3-small","input":"hi"}"#;
        assert_eq!(embeddings.extract_model(embed).unwrap().0, "text-embedding-3-small");

        // Byte-blind Passthrough never reads a model — opaque bytes.
        assert!(adapter("passthrough").extract_model(body).is_none());

        // Best-effort: non-JSON or a missing/non-string model → None, never an error.
        assert!(anthropic.extract_model(b"not json at all").is_none());
        assert!(anthropic.extract_model(br#"{"messages":[]}"#).is_none());
        assert!(anthropic.extract_model(br#"{"model":123}"#).is_none());
    }

    #[test]
    fn set_model_is_the_dual_of_extract_model() {
        // R1: rewrite the body's model (a retarget) and read it back — round-trips, other fields kept.
        use crate::domain::targets::ModelId;
        for id in ["anthropic-messages", "openai-chat-completions", "openai-embeddings"] {
            let a = adapter(id);
            let rewritten = a.set_model(br#"{"model":"old-model","extra":"keep-me"}"#, &ModelId("gpt-5".into())).unwrap();
            assert_eq!(a.extract_model(&rewritten).unwrap().0, "gpt-5", "{id}: model should round-trip");
            let v: serde_json::Value = serde_json::from_slice(&rewritten).unwrap();
            assert_eq!(v.get("extra").and_then(|x| x.as_str()), Some("keep-me"), "{id}: other fields preserved");
        }
        // Byte-blind Passthrough can't rewrite — opaque bytes.
        assert!(adapter("passthrough").set_model(br#"{"model":"x"}"#, &ModelId("y".into())).is_none());
    }
}
