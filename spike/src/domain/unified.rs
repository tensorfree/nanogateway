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
/// effect / respond differently downstream.
///
/// A *semantic core*, not a lowest-common-denominator toy: it models the fields a modern LLM
/// call shares so adapters can roundtrip them losslessly. The spike carries a small slice —
/// `tools` (a structured field both providers express) and `response_format` (one some express
/// and some can't, which is what makes a `TranslationVerdict` real). Richer fields (multimodal
/// parts, reasoning controls, cache hints) are the same pattern, deliberately not modeled here.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnifiedCall {
    pub kind: CallKind,
    pub model: Option<ModelId>,
    pub messages: Vec<Message>,
    pub tool: Option<ToolInvocation>,
    pub max_tokens: Option<u32>,
    /// Tool/function definitions the model may call. Empty = none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ToolDef>,
    /// The required answer shape. `None` = unconstrained. The field whose support DIVERGES:
    /// OpenAI expresses it natively, Anthropic Messages has no equivalent — so an
    /// OpenAI→Anthropic call that sets it degrades or rejects (the `TranslationVerdict`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_format: Option<ResponseFormat>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CallKind {
    LlmInference,
    ToolCall,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolInvocation {
    pub name: String,
    pub arguments: ToolArguments,
}

/// A tool call's arguments — arbitrary JSON by nature (each MCP tool defines its own schema), but
/// a NAMED type so it never appears as a naked `serde_json::Value` at a call site, and so the
/// empty default reads as intent (`ToolArguments::empty()`) rather than a bare `json!({})`.
/// Serializes transparently as its inner JSON (so `target.args.repo` CEL / audit are unaffected).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ToolArguments(pub serde_json::Value);

impl ToolArguments {
    /// No arguments — an empty JSON object (the shape a tool with no args presents).
    pub fn empty() -> Self {
        Self(serde_json::Value::Object(serde_json::Map::new()))
    }
    /// The underlying JSON, for a reader that projects it (e.g. args-level CEL).
    pub fn as_value(&self) -> &serde_json::Value {
        &self.0
    }
}

/// A function/tool the model may call — name + description + a JSON-schema parameter spec.
/// The schema is opaque JSON (the semantic core doesn't model schema dialects). This is also
/// the shape OpenAI's `function` object takes, so the OpenAI adapter reuses it directly.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDef {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub parameters: serde_json::Value,
}

/// The required answer shape. Carried directly in the OpenAI adapter's wire struct — the
/// spike's canonical repr (`{"type":"text"|"json-object"|"json-schema", …}`) is close to
/// OpenAI's `response_format`; exact field casing / nesting is a fidelity detail not modeled
/// here ("we can miss fields"). What matters is that it round-trips and that a target which
/// can't express it produces a `TranslationVerdict`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ResponseFormat {
    Text,
    JsonObject,
    JsonSchema { name: String, schema: serde_json::Value },
}

/// Canonical response. May be streamed (LLM) or single-shot (MCP tool). BOTH variants carry the
/// token counts: a streamed answer's usage is reassembled at parse time (from `message_start` +
/// the final `message_delta`), so any consumer of the canonical shape — `otel`, audit — gets
/// tokens uniformly, with no second wire-parsing path.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum UnifiedResponse {
    Stream { deltas: Vec<Delta>, tokens_in: u32, tokens_out: u32 },
    Single(SingleResponse),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Delta {
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SingleResponse {
    pub content: serde_json::Value,
    pub tokens_in: u32,
    pub tokens_out: u32,
}
