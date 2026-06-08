//! Saved LLM requests — a typed, reusable client-side call abstraction.
//!
//! The canonical test prompts ("the capital of Japan", the lighthouse story)
//! kept in ONE typed place, instead of re-spelled as raw JSON at every call
//! site. An [`LlmRequest`] is a model + an optional **system** prompt + a list
//! of role-tagged **turns**; it renders to the Anthropic Messages wire body, or
//! straight to a full proxy [`Request`] ready for the gateway.
//!
//! This is the *client* view (what a caller sends) — distinct from the gateway's
//! inbound-parsed [`crate::domain::unified::UnifiedCall`] (what it reads). Same
//! information, opposite ends of the wire.

use crate::domain::names::{MaxTokens, RoutePath};
use crate::domain::request::{Body, Headers, Method, Request};
use crate::domain::targets::ModelId;

/// A conversational turn's author. System is NOT a turn — Anthropic carries it
/// as a top-level field — so it lives on [`LlmRequest::system`], not here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

impl Role {
    fn wire(self) -> &'static str {
        match self {
            Role::User => "user",
            Role::Assistant => "assistant",
        }
    }
}

/// One turn of the conversation.
#[derive(Debug, Clone)]
pub struct Turn {
    pub role: Role,
    pub content: String,
}

/// A saveable LLM request: model + optional system prompt + turns + token cap.
/// Built fluently: `LlmRequest::to(model).system(..).user(..).max_tokens(..)`.
#[derive(Debug, Clone)]
pub struct LlmRequest {
    pub model: ModelId,
    pub system: Option<String>,
    pub turns: Vec<Turn>,
    pub max_tokens: MaxTokens,
}

impl LlmRequest {
    /// Start a request to a model. Default cap 1024 tokens.
    pub fn to(model: impl Into<String>) -> Self {
        Self {
            model: ModelId(model.into()),
            system: None,
            turns: Vec::new(),
            max_tokens: MaxTokens(1024),
        }
    }

    pub fn system(mut self, prompt: impl Into<String>) -> Self {
        self.system = Some(prompt.into());
        self
    }

    pub fn user(mut self, content: impl Into<String>) -> Self {
        self.turns.push(Turn { role: Role::User, content: content.into() });
        self
    }

    pub fn assistant(mut self, content: impl Into<String>) -> Self {
        self.turns.push(Turn { role: Role::Assistant, content: content.into() });
        self
    }

    pub fn max_tokens(mut self, n: u32) -> Self {
        self.max_tokens = MaxTokens(n);
        self
    }

    /// Render the Anthropic Messages request body. `stream` toggles SSE.
    pub fn anthropic_body(&self, stream: bool) -> Vec<u8> {
        let messages: Vec<_> = self
            .turns
            .iter()
            .map(|t| serde_json::json!({ "role": t.role.wire(), "content": t.content }))
            .collect();
        let mut body = serde_json::json!({
            "model": self.model.0,
            "max_tokens": self.max_tokens.get(),
            "stream": stream,
            "messages": messages,
        });
        if let Some(sys) = &self.system {
            body["system"] = serde_json::Value::String(sys.clone());
        }
        serde_json::to_vec(&body).expect("LlmRequest serializes")
    }

    /// A full proxy [`Request`] for the Anthropic ingress route — key relayed
    /// passthrough-style. Drop it straight into `Gateway::serve`.
    pub fn anthropic_proxy_request(&self, api_key: &str, stream: bool) -> Request {
        Request {
            method: Method::Post,
            path: RoutePath::new("/v1/proxy/anthropic/v1/messages"),
            query: None,
            headers: Headers::from_iter([
                ("x-api-key", api_key),
                ("anthropic-version", "2023-06-01"),
                ("content-type", "application/json"),
            ]),
            body: Body(self.anthropic_body(stream)),
        }
    }
}

/// A saved OpenAI embeddings request: model + the text to embed. The non-chat
/// counterpart to [`LlmRequest`], proving the passthrough isn't Messages-specific.
#[derive(Debug, Clone)]
pub struct EmbeddingRequest {
    pub model: ModelId,
    pub input: String,
}

impl EmbeddingRequest {
    pub fn to(model: impl Into<String>, input: impl Into<String>) -> Self {
        Self { model: ModelId(model.into()), input: input.into() }
    }

    /// Render the OpenAI embeddings request body (`{model, input}`).
    pub fn openai_body(&self) -> Vec<u8> {
        let body = serde_json::json!({ "model": self.model.0, "input": self.input });
        serde_json::to_vec(&body).expect("EmbeddingRequest serializes")
    }

    /// A full proxy [`Request`] for the OpenAI embeddings route — key relayed
    /// passthrough-style. Drop it straight into `Gateway::serve`.
    pub fn openai_proxy_request(&self, api_key: &str) -> Request {
        Request {
            method: Method::Post,
            path: RoutePath::new("/v1/proxy/openai/v1/embeddings"),
            query: None,
            headers: Headers::from_iter([
                ("authorization", format!("Bearer {api_key}").as_str()),
                ("content-type", "application/json"),
            ]),
            body: Body(self.openai_body()),
        }
    }
}

// ── Saved fixtures ───────────────────────────────────────────────────────────

/// The classic short probe — one-word answer, tiny token cap. Good for the
/// single-response (non-streaming) path.
pub fn capital_of_japan() -> LlmRequest {
    LlmRequest::to("claude-haiku-4-5-20251001")
        .system("You are a terse geography expert. Answer in a single word.")
        .user("What is the capital of Japan?")
        .max_tokens(16)
}

/// A tiny embeddings probe — a NON-chat OpenAI endpoint, for the passthrough
/// example that proves the relay isn't Messages/Chat-specific.
pub fn embed_greeting() -> EmbeddingRequest {
    EmbeddingRequest::to("text-embedding-3-small", "hello from the gateway")
}

/// A longer generation — worth streaming over SSE so the tokens arrive
/// incrementally instead of in one buffered blob.
pub fn lighthouse_story() -> LlmRequest {
    LlmRequest::to("claude-haiku-4-5-20251001")
        .system("You are a vivid, atmospheric short-story writer.")
        .user(
            "Write a six-sentence story about a lighthouse keeper who discovers \
             something impossible in the fog one night. Make it eerie and specific.",
        )
        .max_tokens(1024)
}
