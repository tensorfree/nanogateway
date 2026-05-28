//! Unified — the **translation intermediate**.
//!
//! Important framing (corrected during design review): `UnifiedCall` is NOT
//! the universal call object the whole pipeline operates on. It is the
//! *translation intermediate* — the canonical form that exists ONLY when the
//! gateway needs to convert between wire formats or models.
//!
//! The default path is **native call + enrichment**: the customer's bytes
//! flow through in their own wire format, and the pipeline attaches metadata
//! (requested model, token usage, cost) by *observing* the call — not by
//! transforming it into `UnifiedCall`. A passthrough never materializes a
//! `UnifiedCall` at all (Chapter 1).
//!
//! `UnifiedCall` earns its place only at the translation boundary
//! (`tour/08-cross-format.md`): when inbound wire format ≠ outbound, a
//! Converter parses native → Unified → re-serializes to the target format.
//! That's the one place the canonical shape avoids N×M adapter explosion:
//! N parsers + M serializers, all pivoting through Unified.
//!
//! **Spike simplification:** the spike currently materializes `UnifiedCall`
//! on every scenario for convenience (fixtures are authored in Unified shape).
//! A faithful implementation would carry the native body by default and only
//! cross into `UnifiedCall` when a Converter runs. Flagged as a known gap.

use serde::{Deserialize, Serialize};

use crate::domain::targets::ModelId;

/// A canonical request — Wire-Format-agnostic. Both LLM calls and MCP tool
/// calls flow through this shape, with `kind` distinguishing which Middlewares
/// dispatch / respond differently downstream.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnifiedCall {
    pub kind: CallKind,
    pub model: Option<ModelId>,
    pub messages: Vec<Message>,
    pub tool: Option<ToolInvocation>,
    pub max_tokens: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CallKind {
    LlmInference,
    ToolCall,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolInvocation {
    pub name: String,
    pub arguments: serde_json::Value,
}

/// Canonical response. May be streamed (LLM) or single-shot (MCP tool).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum UnifiedResponse {
    Stream(Vec<Delta>),
    Single(SingleResponse),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Delta {
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SingleResponse {
    pub content: serde_json::Value,
    pub tokens_in: u32,
    pub tokens_out: u32,
}
