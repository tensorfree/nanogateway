//! OTel-shaped output of the parser pipeline.
//!
//! These structs hold the post-mapping values that span emission code reads
//! when populating `gen_ai.*` attributes on the inference span. Every field
//! is wrapped with [`Fallible`] so that a per-field deserialization failure
//! in stage 1 propagates here as `Fallible::Err` rather than as a missing
//! field — that lets the OTel emission layer attach the attribute name to
//! the error via `report_fallible`.

use crate::loose::Fallible;
use nanogateway_genai_types::{
    GenAiFinishReason, GenAiInputMessage, GenAiOutputMessage, GenAiPart, GenAiToolDefinition,
};
use serde::Deserialize;
use serde_json::Value;

/// Result of parsing a request body.
///
/// Surfaces the spec-required attributes alongside the optional sampling
/// parameters and the opt-in content fields (input messages, system
/// instructions, tool definitions).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct RequestParts {
    /// `gen_ai.request.model`.
    #[serde(default)]
    pub model: Option<Fallible<String>>,

    /// `gen_ai.input.messages`. `None` means content was not captured (e.g.
    /// `capture_content = false` or the body cap was exceeded). `Some(empty)`
    /// would be unusual — preserved by the parser as-is. The whole list is
    /// wrapped in a single `Fallible` — a per-element failure inside `Vec`
    /// already gets caught by the per-field `Fallible`s on the underlying
    /// wire mirror, so element-level fallibility here would be redundant.
    #[serde(default)]
    pub messages: Option<Fallible<Vec<GenAiInputMessage>>>,

    /// `gen_ai.system_instructions`. The schema treats system instructions as
    /// a list of [`GenAiPart`]s (not full messages).
    #[serde(default)]
    pub system_instructions: Option<Fallible<Vec<GenAiPart>>>,

    /// `gen_ai.tool.definitions`.
    #[serde(default)]
    pub tool_definitions: Option<Fallible<Vec<GenAiToolDefinition>>>,

    /// Sampling parameters — flat group covering temperature, top_p, etc.
    #[serde(default)]
    pub sampling: SamplingParams,

    /// `gen_ai.request.stream`.
    #[serde(default)]
    pub stream: Option<Fallible<bool>>,

    /// `gen_ai.request.seed`.
    #[serde(default)]
    pub seed: Option<Fallible<i64>>,

    /// `gen_ai.request.stop_sequences`.
    #[serde(default)]
    pub stop_sequences: Option<Fallible<Vec<String>>>,

    /// `gen_ai.request.choice.count`. Per spec, populated only when the value
    /// is in the request and != 1.
    #[serde(default)]
    pub choice_count: Option<Fallible<u32>>,

    /// `gen_ai.output.type`. `text` | `json` | `image` | `speech` | custom.
    #[serde(default)]
    pub output_type: Option<Fallible<String>>,

    /// Tool-selection policy from the request (`tool_choice`). Provider shapes
    /// vary — OpenAI uses `"auto" | "required" | {"type":"function",...}`,
    /// Anthropic uses `{"type":"auto"|"any"|"tool"|"none", ...}` — so this is
    /// preserved as a raw JSON value rather than normalized. Not in the OTel
    /// gen_ai spec; the gateway-side emission code decides how to surface it.
    #[serde(default)]
    pub tool_choice: Option<Fallible<Value>>,

    /// Provider-supplied request metadata (e.g. Anthropic's `metadata` object,
    /// which carries `user_id`). Shape is provider-specific; preserved
    /// verbatim. Not in the OTel gen_ai spec.
    #[serde(default)]
    pub request_metadata: Option<Fallible<Value>>,

    /// Reasoning / extended-thinking config from the request (Anthropic's
    /// `thinking` field, OpenAI's `reasoning` parameter, etc.). Shape is
    /// provider-specific; preserved verbatim. Not in the OTel gen_ai spec.
    #[serde(default)]
    pub reasoning: Option<Fallible<Value>>,
}

/// Result of parsing a response body (non-streaming or post-aggregation).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct ResponseParts {
    /// `gen_ai.output.messages`. One [`GenAiOutputMessage`] per generation
    /// (choice/candidate). `None` when content was not captured.
    #[serde(default)]
    pub messages: Option<Fallible<Vec<GenAiOutputMessage>>>,

    /// `gen_ai.response.id`.
    #[serde(default)]
    pub response_id: Option<Fallible<String>>,

    /// `gen_ai.response.model` — the actual model used (may differ from the
    /// requested model when the provider does internal routing).
    #[serde(default)]
    pub response_model: Option<Fallible<String>>,

    /// `gen_ai.response.finish_reasons`. Spec stores this as `string[]`,
    /// independent of [`GenAiOutputMessage::finish_reason`].
    #[serde(default)]
    pub finish_reasons: Option<Fallible<Vec<GenAiFinishReason>>>,

    /// Token-usage breakdown.
    #[serde(default)]
    pub usage: TokenUsage,
}

/// Sampling parameters extracted from the request body.
///
/// Each field maps directly to a `gen_ai.request.*` span attribute when set.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct SamplingParams {
    /// `gen_ai.request.temperature`.
    #[serde(default)]
    pub temperature: Option<Fallible<f64>>,
    /// `gen_ai.request.top_p`.
    #[serde(default)]
    pub top_p: Option<Fallible<f64>>,
    /// `gen_ai.request.top_k`. Spec types this as a double.
    #[serde(default)]
    pub top_k: Option<Fallible<f64>>,
    /// `gen_ai.request.max_tokens`.
    #[serde(default)]
    pub max_tokens: Option<Fallible<i64>>,
    /// `gen_ai.request.frequency_penalty`.
    #[serde(default)]
    pub frequency_penalty: Option<Fallible<f64>>,
    /// `gen_ai.request.presence_penalty`.
    #[serde(default)]
    pub presence_penalty: Option<Fallible<f64>>,
}

impl SamplingParams {
    /// `true` iff every field is `None` or carries a parse error. Used by
    /// span emission to skip the sampling-attribute block entirely.
    pub fn is_empty(&self) -> bool {
        let none_or_err =
            |f: &Option<Fallible<f64>>| f.as_ref().and_then(Fallible::as_ok).is_none();
        none_or_err(&self.temperature)
            && none_or_err(&self.top_p)
            && none_or_err(&self.top_k)
            && self.max_tokens.as_ref().and_then(Fallible::as_ok).is_none()
            && none_or_err(&self.frequency_penalty)
            && none_or_err(&self.presence_penalty)
    }
}

/// Token-usage breakdown matching `gen_ai.usage.*`.
///
/// `input` SHOULD include all input-token types (per spec note); the cache
/// fields are sub-counts also included in `input`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct TokenUsage {
    /// `gen_ai.usage.input_tokens`.
    #[serde(default)]
    pub input: Option<Fallible<i64>>,
    /// `gen_ai.usage.output_tokens`.
    #[serde(default)]
    pub output: Option<Fallible<i64>>,
    /// `gen_ai.usage.cache_creation.input_tokens`. Sub-count of `input`.
    #[serde(default)]
    pub cache_creation: Option<Fallible<i64>>,
    /// `gen_ai.usage.cache_read.input_tokens`. Sub-count of `input`.
    #[serde(default)]
    pub cache_read: Option<Fallible<i64>>,
}

impl TokenUsage {
    /// `true` iff every field is `None` or carries a parse error.
    pub fn is_empty(&self) -> bool {
        self.input.as_ref().and_then(Fallible::as_ok).is_none()
            && self.output.as_ref().and_then(Fallible::as_ok).is_none()
            && self
                .cache_creation
                .as_ref()
                .and_then(Fallible::as_ok)
                .is_none()
            && self.cache_read.as_ref().and_then(Fallible::as_ok).is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_empty() {
        let r = RequestParts::default();
        assert!(r.model.is_none());
        assert!(r.messages.is_none());
        assert!(r.sampling.is_empty());

        let s = ResponseParts::default();
        assert!(s.messages.is_none());
        assert!(s.usage.is_empty());
    }

    #[test]
    fn sampling_is_empty_until_any_field_set() {
        let mut s = SamplingParams::default();
        assert!(s.is_empty());
        s.temperature = Some(Fallible::Ok(0.7));
        assert!(!s.is_empty());
    }
}
