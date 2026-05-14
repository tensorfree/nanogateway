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
/// Split by operation kind because the available `gen_ai.request.*`
/// attributes differ: chat completions carry messages, tools, and sampling
/// parameters; embeddings carry only model + encoding format(s).
///
/// The chat-completion variant carries ~500 bytes of optional fields, so it
/// is boxed to keep the enum small. The embeddings variant stays inline.
#[derive(Debug, Clone, PartialEq)]
pub enum RequestParts {
    /// `gen_ai.operation.name = "chat"` (OpenAI Chat Completions, OpenAI
    /// Responses, Anthropic Messages, AWS Bedrock Converse/InvokeModel,
    /// Google/Vertex GenerateContent).
    ChatCompletion(Box<ChatCompletionRequestParts>),
    /// `gen_ai.operation.name = "embeddings"` (OpenAI Embeddings).
    Embeddings(EmbeddingsRequestParts),
}

impl Default for RequestParts {
    /// `ChatCompletion` with all fields unset — the fallback shape for routes
    /// that have no parser (where the §12 best-effort path still records
    /// provider/operation/model-from-URL without a body parse).
    fn default() -> Self {
        Self::ChatCompletion(Box::default())
    }
}

impl RequestParts {
    /// Convenience constructor: box the chat-completion parts and wrap in the
    /// enum. Lets call sites read `RequestParts::chat_completion(c)` instead
    /// of `RequestParts::ChatCompletion(Box::new(c))`.
    pub fn chat_completion(parts: ChatCompletionRequestParts) -> Self {
        Self::ChatCompletion(Box::new(parts))
    }

    /// Borrow the inner [`ChatCompletionRequestParts`] when this is a chat
    /// completion request; otherwise `None`.
    pub fn as_chat_completion(&self) -> Option<&ChatCompletionRequestParts> {
        match self {
            RequestParts::ChatCompletion(c) => Some(c),
            RequestParts::Embeddings(_) => None,
        }
    }

    /// Consume into the inner [`ChatCompletionRequestParts`] when this is a
    /// chat completion request; otherwise `None`.
    pub fn into_chat_completion(self) -> Option<ChatCompletionRequestParts> {
        match self {
            RequestParts::ChatCompletion(c) => Some(*c),
            RequestParts::Embeddings(_) => None,
        }
    }

    /// Borrow the inner [`EmbeddingsRequestParts`] when this is an embeddings
    /// request; otherwise `None`.
    pub fn as_embeddings(&self) -> Option<&EmbeddingsRequestParts> {
        match self {
            RequestParts::Embeddings(e) => Some(e),
            RequestParts::ChatCompletion(_) => None,
        }
    }

    /// Consume into the inner [`EmbeddingsRequestParts`] when this is an
    /// embeddings request; otherwise `None`.
    pub fn into_embeddings(self) -> Option<EmbeddingsRequestParts> {
        match self {
            RequestParts::Embeddings(e) => Some(e),
            RequestParts::ChatCompletion(_) => None,
        }
    }

    /// `gen_ai.request.model`, present in every variant. Lifted so span
    /// emission can record the model attribute without re-matching.
    pub fn model(&self) -> &Option<Fallible<String>> {
        match self {
            RequestParts::ChatCompletion(c) => &c.model,
            RequestParts::Embeddings(e) => &e.model,
        }
    }
}

/// Chat-completion-shaped request: messages, sampling, tools, etc.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct ChatCompletionRequestParts {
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

    /// `gen_ai.conversation.id` (currently only set from `X-Claude-Code-Session-Id`)
    #[serde(default, skip)]
    pub conversation_id: Option<Fallible<String>>,
}

/// Embeddings-shaped request: model + encoding format(s) only. No messages,
/// no sampling, no tools.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct EmbeddingsRequestParts {
    /// `gen_ai.request.model`.
    #[serde(default)]
    pub model: Option<Fallible<String>>,

    /// `gen_ai.request.encoding_formats`. Spec stores this as `string[]`;
    /// providers like OpenAI Embeddings pass a single value (`"float"` |
    /// `"base64"`) which the parser wraps in a one-element vec.
    #[serde(default)]
    pub encoding_formats: Option<Fallible<Vec<String>>>,
}

/// Result of parsing a response body (non-streaming or post-aggregation).
///
/// Split by operation kind to match [`RequestParts`]: chat completions carry
/// per-choice output messages and finish reasons; embeddings carry only the
/// response model and token usage.
///
/// The chat-completion variant is boxed to keep the enum size in line with
/// the much-smaller embeddings variant.
#[derive(Debug, Clone, PartialEq)]
pub enum ResponseParts {
    /// `gen_ai.operation.name = "chat"` response shape.
    ChatCompletion(Box<ChatCompletionResponseParts>),
    /// `gen_ai.operation.name = "embeddings"` response shape — no output
    /// messages, no finish reasons, and `output_tokens` is always unset (per
    /// the OpenAI embeddings response).
    Embeddings(EmbeddingsResponseParts),
}

impl Default for ResponseParts {
    /// `ChatCompletion` with all fields unset — the fallback shape for routes
    /// that have no parser.
    fn default() -> Self {
        Self::ChatCompletion(Box::default())
    }
}

impl ResponseParts {
    /// Convenience constructor: box the chat-completion parts and wrap in the
    /// enum.
    pub fn chat_completion(parts: ChatCompletionResponseParts) -> Self {
        Self::ChatCompletion(Box::new(parts))
    }

    /// Borrow the inner [`ChatCompletionResponseParts`] when this is a chat
    /// completion response; otherwise `None`.
    pub fn as_chat_completion(&self) -> Option<&ChatCompletionResponseParts> {
        match self {
            ResponseParts::ChatCompletion(c) => Some(c),
            ResponseParts::Embeddings(_) => None,
        }
    }

    /// Consume into the inner [`ChatCompletionResponseParts`] when this is a
    /// chat completion response; otherwise `None`.
    pub fn into_chat_completion(self) -> Option<ChatCompletionResponseParts> {
        match self {
            ResponseParts::ChatCompletion(c) => Some(*c),
            ResponseParts::Embeddings(_) => None,
        }
    }

    /// Borrow the inner [`EmbeddingsResponseParts`] when this is an embeddings
    /// response; otherwise `None`.
    pub fn as_embeddings(&self) -> Option<&EmbeddingsResponseParts> {
        match self {
            ResponseParts::Embeddings(e) => Some(e),
            ResponseParts::ChatCompletion(_) => None,
        }
    }

    /// Consume into the inner [`EmbeddingsResponseParts`] when this is an
    /// embeddings response; otherwise `None`.
    pub fn into_embeddings(self) -> Option<EmbeddingsResponseParts> {
        match self {
            ResponseParts::Embeddings(e) => Some(e),
            ResponseParts::ChatCompletion(_) => None,
        }
    }

    /// `gen_ai.response.model`, present in every variant.
    pub fn response_model(&self) -> &Option<Fallible<String>> {
        match self {
            ResponseParts::ChatCompletion(c) => &c.response_model,
            ResponseParts::Embeddings(e) => &e.response_model,
        }
    }

    /// Token usage, present in every variant.
    pub fn usage(&self) -> &TokenUsage {
        match self {
            ResponseParts::ChatCompletion(c) => &c.usage,
            ResponseParts::Embeddings(e) => &e.usage,
        }
    }
}

/// Chat-completion-shaped response: output messages, response id, finish
/// reasons, and token usage.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct ChatCompletionResponseParts {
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

/// Embeddings-shaped response: response model + token usage only. No output
/// messages, no finish reasons.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct EmbeddingsResponseParts {
    /// `gen_ai.response.model`.
    #[serde(default)]
    pub response_model: Option<Fallible<String>>,

    /// Token-usage breakdown. OpenAI's embeddings response includes only
    /// `prompt_tokens` / `total_tokens`; `output` stays unset.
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
/// fields are sub-counts also included in `input`. `reasoning` is similarly
/// a sub-count of `output` — providers that emit a reasoning breakdown (e.g.
/// OpenAI Chat Completions `usage.completion_tokens_details.reasoning_tokens`
/// or the Responses API `usage.output_tokens_details.reasoning_tokens`)
/// surface it here without double-counting against `output`.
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
    /// `gen_ai.usage.reasoning.output_tokens` (spec name; development
    /// stability as of 2026-05). Sub-count of `output`.
    #[serde(default)]
    pub reasoning: Option<Fallible<i64>>,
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
            && self.reasoning.as_ref().and_then(Fallible::as_ok).is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_request_parts_is_empty_chat_completion() {
        let r = RequestParts::default();
        let chat = r.as_chat_completion().expect("default is ChatCompletion");
        assert!(chat.model.is_none());
        assert!(chat.messages.is_none());
        assert!(chat.sampling.is_empty());
    }

    #[test]
    fn default_response_parts_is_empty_chat_completion() {
        let s = ResponseParts::default();
        let chat = s.as_chat_completion().expect("default is ChatCompletion");
        assert!(chat.messages.is_none());
        assert!(chat.usage.is_empty());
    }

    #[test]
    fn response_parts_accessors_round_trip() {
        let chat = ResponseParts::chat_completion(ChatCompletionResponseParts {
            response_id: Some(Fallible::Ok("chatcmpl-1".into())),
            response_model: Some(Fallible::Ok("gpt-4o".into())),
            ..ChatCompletionResponseParts::default()
        });
        assert!(chat.as_chat_completion().is_some());
        assert!(chat.as_embeddings().is_none());
        assert_eq!(
            chat.response_model()
                .as_ref()
                .and_then(Fallible::as_ok)
                .map(String::as_str),
            Some("gpt-4o")
        );

        let emb = ResponseParts::Embeddings(EmbeddingsResponseParts {
            response_model: Some(Fallible::Ok("text-embedding-3-small".into())),
            usage: TokenUsage {
                input: Some(Fallible::Ok(5)),
                ..TokenUsage::default()
            },
        });
        assert!(emb.as_embeddings().is_some());
        assert!(emb.as_chat_completion().is_none());
        assert_eq!(
            emb.response_model()
                .as_ref()
                .and_then(Fallible::as_ok)
                .map(String::as_str),
            Some("text-embedding-3-small")
        );
        assert_eq!(
            emb.usage()
                .input
                .as_ref()
                .and_then(Fallible::as_ok)
                .copied(),
            Some(5)
        );
    }

    #[test]
    fn request_parts_accessors_round_trip() {
        let chat = RequestParts::chat_completion(ChatCompletionRequestParts {
            model: Some(Fallible::Ok("gpt-4o".into())),
            ..ChatCompletionRequestParts::default()
        });
        assert!(chat.as_chat_completion().is_some());
        assert!(chat.as_embeddings().is_none());
        assert_eq!(
            chat.model()
                .as_ref()
                .and_then(Fallible::as_ok)
                .map(String::as_str),
            Some("gpt-4o")
        );

        let emb = RequestParts::Embeddings(EmbeddingsRequestParts {
            model: Some(Fallible::Ok("text-embedding-3-small".into())),
            encoding_formats: None,
        });
        assert!(emb.as_chat_completion().is_none());
        assert!(emb.as_embeddings().is_some());
        assert_eq!(
            emb.model()
                .as_ref()
                .and_then(Fallible::as_ok)
                .map(String::as_str),
            Some("text-embedding-3-small")
        );
    }

    #[test]
    fn sampling_is_empty_until_any_field_set() {
        let mut s = SamplingParams::default();
        assert!(s.is_empty());
        s.temperature = Some(Fallible::Ok(0.7));
        assert!(!s.is_empty());
    }
}
