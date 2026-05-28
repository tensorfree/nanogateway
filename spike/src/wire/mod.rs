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
//! The `format` + `registry` modules carry the trait + lookup. The two
//! mock modules below (`llm_stream`, `mcp_tool`) are upstream-side mocks
//! used by `dispatch-llm` / `dispatch-mcp` Middlewares.

pub mod anthropic;
pub mod format;
pub mod llm_stream;
pub mod mcp_tool;
pub mod openai;
pub mod passthrough;
pub mod registry;

use std::sync::Arc;

pub use format::WireFormatAdapter;
pub use registry::WireFormatRegistry;

/// Default-populated registry — the three real adapters + the spike's mocks.
pub fn default_registry() -> WireFormatRegistry {
    let mut r = WireFormatRegistry::new();
    r.register(Arc::new(anthropic::AnthropicMessages::new()));
    r.register(Arc::new(openai::OpenAiChatCompletions::new()));
    r.register(Arc::new(passthrough::Passthrough::new()));
    r
}
