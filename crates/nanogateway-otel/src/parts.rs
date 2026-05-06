//! OTel-shaped output of the parser pipeline.
//!
//! These structs hold the post-mapping values that span emission code reads
//! when populating `gen_ai.*` attributes on the inference span. Every field is
//! optional or has a sensible default; loose-parsing failures leave fields as
//! `None` rather than raising an error.

use nanogateway_genai_types::{
    GenAiFinishReason, GenAiInputMessage, GenAiOutputMessage, GenAiPart, GenAiToolDefinition,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Result of parsing a request body.
///
/// Surfaces the spec-required attributes alongside the optional sampling
/// parameters and the opt-in content fields (input messages, system
/// instructions, tool definitions).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RequestParts {
    /// `gen_ai.request.model`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,

    /// `gen_ai.input.messages`. `None` means content was not captured (e.g.
    /// `capture_content = false` or the body cap was exceeded). `Some(empty)`
    /// would be unusual — preserved by the parser as-is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub messages: Option<Vec<GenAiInputMessage>>,

    /// `gen_ai.system_instructions`. The schema treats system instructions as
    /// a list of [`GenAiPart`]s (not full messages).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_instructions: Option<Vec<GenAiPart>>,

    /// `gen_ai.tool.definitions`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_definitions: Option<Vec<GenAiToolDefinition>>,

    /// Sampling parameters — flat group covering temperature, top_p, etc.
    #[serde(default)]
    pub sampling: SamplingParams,

    /// `gen_ai.request.stream`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,

    /// `gen_ai.request.seed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<i64>,

    /// `gen_ai.request.stop_sequences`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_sequences: Option<Vec<String>>,

    /// `gen_ai.request.choice.count`. Per spec, populated only when the value
    /// is in the request and != 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choice_count: Option<u32>,

    /// `gen_ai.output.type`. `text` | `json` | `image` | `speech` | custom.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_type: Option<String>,

    /// Tool-selection policy from the request (`tool_choice`). Provider shapes
    /// vary — OpenAI uses `"auto" | "required" | {"type":"function",...}`,
    /// Anthropic uses `{"type":"auto"|"any"|"tool"|"none", ...}` — so this is
    /// preserved as a raw JSON value rather than normalized. Not in the OTel
    /// gen_ai spec; the gateway-side emission code decides how to surface it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<Value>,

    /// Provider-supplied request metadata (e.g. Anthropic's `metadata` object,
    /// which carries `user_id`). Shape is provider-specific; preserved
    /// verbatim. Not in the OTel gen_ai spec.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_metadata: Option<Value>,

    /// Reasoning / extended-thinking config from the request (Anthropic's
    /// `thinking` field, OpenAI's `reasoning` parameter, etc.). Shape is
    /// provider-specific; preserved verbatim. Not in the OTel gen_ai spec.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<Value>,
}

/// Result of parsing a response body (non-streaming or post-aggregation).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ResponseParts {
    /// `gen_ai.output.messages`. One [`GenAiOutputMessage`] per generation
    /// (choice/candidate). `None` when content was not captured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub messages: Option<Vec<GenAiOutputMessage>>,

    /// `gen_ai.response.id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,

    /// `gen_ai.response.model` — the actual model used (may differ from the
    /// requested model when the provider does internal routing).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_model: Option<String>,

    /// `gen_ai.response.finish_reasons`. Spec stores this as `string[]`,
    /// independent of [`GenAiOutputMessage::finish_reason`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_reasons: Option<Vec<GenAiFinishReason>>,

    /// Token-usage breakdown.
    #[serde(default)]
    pub usage: TokenUsage,
}

/// Sampling parameters extracted from the request body.
///
/// Each field maps directly to a `gen_ai.request.*` span attribute when set.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SamplingParams {
    /// `gen_ai.request.temperature`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    /// `gen_ai.request.top_p`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    /// `gen_ai.request.top_k`. Spec types this as a double.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_k: Option<f64>,
    /// `gen_ai.request.max_tokens`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<i64>,
    /// `gen_ai.request.frequency_penalty`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frequency_penalty: Option<f64>,
    /// `gen_ai.request.presence_penalty`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence_penalty: Option<f64>,
}

impl SamplingParams {
    /// `true` iff every field is `None`. Used by the span emission code to
    /// skip the sampling-attribute block entirely.
    pub fn is_empty(&self) -> bool {
        self.temperature.is_none()
            && self.top_p.is_none()
            && self.top_k.is_none()
            && self.max_tokens.is_none()
            && self.frequency_penalty.is_none()
            && self.presence_penalty.is_none()
    }
}

/// Token-usage breakdown matching `gen_ai.usage.*`.
///
/// `input` SHOULD include all input-token types (per spec note); the cache
/// fields are sub-counts also included in `input`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    /// `gen_ai.usage.input_tokens`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<i64>,
    /// `gen_ai.usage.output_tokens`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<i64>,
    /// `gen_ai.usage.cache_creation.input_tokens`. Sub-count of `input`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation: Option<i64>,
    /// `gen_ai.usage.cache_read.input_tokens`. Sub-count of `input`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<i64>,
}

impl TokenUsage {
    /// `true` iff every field is `None`.
    pub fn is_empty(&self) -> bool {
        self.input.is_none()
            && self.output.is_none()
            && self.cache_creation.is_none()
            && self.cache_read.is_none()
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
        s.temperature = Some(0.7);
        assert!(!s.is_empty());
    }

    #[test]
    fn token_usage_round_trips() {
        let u = TokenUsage {
            input: Some(120),
            output: Some(45),
            cache_creation: Some(20),
            cache_read: Some(80),
        };
        let json = serde_json::to_value(&u).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "input": 120,
                "output": 45,
                "cache_creation": 20,
                "cache_read": 80
            })
        );
        let back: TokenUsage = serde_json::from_value(json).unwrap();
        assert_eq!(back, u);
    }

    #[test]
    fn empty_token_usage_serializes_to_empty_object() {
        let u = TokenUsage::default();
        let json = serde_json::to_value(&u).unwrap();
        assert_eq!(json, serde_json::json!({}));
    }
}
