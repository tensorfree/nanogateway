//! OpenAI Chat Completions wire format adapter.
//!
//! Real OpenAI `/v1/chat/completions` JSON shape, including the SSE stream
//! variant (`data: {...}\n\n` per chunk, terminated by `data: [DONE]\n\n`).

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::format::WireFormatAdapter;
use crate::domain::targets::{ModelId, WireFormatId};
use crate::domain::unified::{
    CallKind, Delta, Message, ResponseFormat, SingleResponse, ToolDef, UnifiedCall,
    UnifiedResponse,
};

pub struct OpenAiChatCompletions {
    id: WireFormatId,
}

impl OpenAiChatCompletions {
    pub fn new() -> Self {
        Self { id: WireFormatId("openai-chat-completions".into()) }
    }
}

impl Default for OpenAiChatCompletions {
    fn default() -> Self { Self::new() }
}

#[derive(Debug, Serialize, Deserialize)]
struct OpenAiRequest {
    model: String,
    messages: Vec<OpenAiMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tools: Vec<OpenAiTool>,
    // `ResponseFormat`'s serde repr matches OpenAI's `response_format` shape, so it rides here
    // directly — no conversion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    response_format: Option<ResponseFormat>,
}

#[derive(Debug, Serialize, Deserialize)]
struct OpenAiMessage {
    role: String,
    content: String,
}

/// OpenAI's tool wrapper: `{"type":"function","function":{name,description,parameters}}`. The
/// `function` object IS our `ToolDef`, so we reuse it directly.
#[derive(Debug, Serialize, Deserialize)]
struct OpenAiTool {
    #[serde(rename = "type")]
    tool_type: String,
    function: ToolDef,
}

#[derive(Debug, Serialize, Deserialize)]
struct OpenAiResponse {
    id: String,
    object: String,
    choices: Vec<OpenAiChoice>,
    usage: OpenAiUsage,
}

#[derive(Debug, Serialize, Deserialize)]
struct OpenAiChoice {
    index: u32,
    message: OpenAiMessage,
    finish_reason: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct OpenAiUsage {
    prompt_tokens: u32,
    completion_tokens: u32,
}

impl WireFormatAdapter for OpenAiChatCompletions {
    fn id(&self) -> &WireFormatId { &self.id }

    /// OpenAI Chat Completions carries the model at the top-level `"model"` field
    /// — a cheap read, no full `parse_request`.
    fn extract_model(&self, bytes: &[u8]) -> Option<ModelId> {
        let v: serde_json::Value = serde_json::from_slice(bytes).ok()?;
        v.get("model")?.as_str().map(|s| ModelId(s.to_string()))
    }

    /// Rewrite the top-level `"model"` to the retargeted model — the dual of the read above (R1).
    fn set_model(&self, bytes: &[u8], model: &ModelId) -> Option<Vec<u8>> {
        let mut v: serde_json::Value = serde_json::from_slice(bytes).ok()?;
        v.as_object_mut()?.insert("model".to_string(), serde_json::Value::String(model.0.clone()));
        serde_json::to_vec(&v).ok()
    }

    /// OpenAI reports usage as `{prompt_tokens, completion_tokens, (prompt_tokens_details.cached_tokens)}`
    /// — a DIFFERENT shape from Anthropic's `input_tokens`/`output_tokens`, which is exactly why this
    /// lives in the adapter (the read-capability twin of `extract_model`): the `usage` plugin stays
    /// vendor-agnostic, and a second provider "slots in" by implementing this one method. Unary: a
    /// top-level `usage` object. Stream (`stream_options.include_usage`): a trailing chunk whose
    /// `usage` is non-null while `choices` is empty. Best-effort — no usage shape → `None`.
    fn extract_usage(&self, bytes: &[u8]) -> Option<crate::domain::cost::Usage> {
        use crate::domain::cost::Usage;
        let text = std::str::from_utf8(bytes).ok()?;
        let read = |u: &serde_json::Value| -> Option<Usage> {
            // Saturating, not truncating — a count past u32 (never real) clamps, never wraps.
            let tin = u32::try_from(u.get("prompt_tokens")?.as_u64()?).unwrap_or(u32::MAX);
            let tout = u32::try_from(u.get("completion_tokens")?.as_u64()?).unwrap_or(u32::MAX);
            let cached = u
                .get("prompt_tokens_details")
                .and_then(|d| d.get("cached_tokens"))
                .and_then(|c| c.as_u64())
                .map(|c| u32::try_from(c).unwrap_or(u32::MAX))
                .unwrap_or(0);
            Some(Usage { tokens_in: tin, tokens_out: tout, tokens_cached: cached })
        };
        // SSE stream — scan for the trailing chunk that carries `usage` (include_usage).
        if text.starts_with("data: ") || text.contains("\ndata: ") {
            for data in crate::wire::sse_data_payloads(text) {
                let Ok(v) = serde_json::from_str::<serde_json::Value>(data) else { continue };
                if let Some(u) = v.get("usage").filter(|u| !u.is_null()) {
                    if let Some(usage) = read(u) {
                        return Some(usage);
                    }
                }
            }
            return None;
        }
        // Unary — a top-level `usage` object.
        let v: serde_json::Value = serde_json::from_str(text).ok()?;
        read(v.get("usage")?)
    }

    fn parse_request(&self, bytes: &[u8]) -> Result<UnifiedCall> {
        let r: OpenAiRequest = serde_json::from_slice(bytes)
            .context("parse_request: invalid OpenAI Chat Completions JSON")?;
        Ok(UnifiedCall {
            kind: CallKind::LlmInference,
            model: Some(ModelId(r.model)),
            messages: r.messages.into_iter()
                .map(|m| Message { role: m.role, content: m.content })
                .collect(),
            tool: None,
            max_tokens: r.max_tokens,
            tools: r.tools.into_iter().map(|t| t.function).collect(),
            response_format: r.response_format,
        })
    }

    fn serialize_request(&self, call: &UnifiedCall) -> Result<Vec<u8>> {
        let r = OpenAiRequest {
            model: call.model.as_ref().map(|m| m.0.clone()).unwrap_or_default(),
            messages: call.messages.iter()
                .map(|m| OpenAiMessage { role: m.role.clone(), content: m.content.clone() })
                .collect(),
            max_tokens: call.max_tokens,
            tools: call.tools.iter().cloned().map(OpenAiTool::wrap).collect(),
            response_format: call.response_format.clone(),
        };
        Ok(serde_json::to_vec(&r)?)
    }

    fn parse_response(&self, bytes: &[u8]) -> Result<UnifiedResponse> {
        let text = std::str::from_utf8(bytes).context("response not utf-8")?;
        if text.starts_with("data: ") || text.contains("\ndata: ") {
            let deltas = parse_sse_stream(text)?;
            // Reassemble usage from the stream so the canonical response carries tokens too.
            let usage = self.extract_usage(bytes).unwrap_or_default();
            return Ok(UnifiedResponse::Stream {
                deltas,
                tokens_in: usage.tokens_in,
                tokens_out: usage.tokens_out,
            });
        }
        let r: OpenAiResponse = serde_json::from_str(text)
            .context("parse_response: invalid OpenAI Chat Completions JSON")?;
        let content = r.choices.first()
            .map(|c| c.message.content.clone())
            .unwrap_or_default();
        Ok(UnifiedResponse::Single(SingleResponse {
            content: serde_json::json!({ "role": "assistant", "content": content }),
            tokens_in: r.usage.prompt_tokens,
            tokens_out: r.usage.completion_tokens,
        }))
    }

    fn serialize_response(&self, response: &UnifiedResponse) -> Result<Vec<u8>> {
        match response {
            UnifiedResponse::Stream { deltas, .. } => Ok(serialize_sse_stream(deltas).into_bytes()),
            UnifiedResponse::Single(s) => {
                let content_text = s
                    .content
                    .get("content")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let r = OpenAiResponse {
                    id: "chatcmpl-mock".into(),
                    object: "chat.completion".into(),
                    choices: vec![OpenAiChoice {
                        index: 0,
                        message: OpenAiMessage { role: "assistant".into(), content: content_text },
                        finish_reason: "stop".into(),
                    }],
                    usage: OpenAiUsage {
                        prompt_tokens: s.tokens_in,
                        completion_tokens: s.tokens_out,
                    },
                };
                Ok(serde_json::to_vec(&r)?)
            }
        }
    }
}

impl OpenAiTool {
    /// Wrap a `ToolDef` as OpenAI's `{type:"function", function:{…}}`.
    fn wrap(function: ToolDef) -> Self {
        OpenAiTool { tool_type: "function".into(), function }
    }
}

fn serialize_sse_stream(deltas: &[Delta]) -> String {
    let mut out = String::new();
    for d in deltas {
        out.push_str("data: ");
        out.push_str(&serde_json::to_string(&serde_json::json!({
            "choices": [{ "delta": { "content": d.content } }]
        })).unwrap());
        out.push_str("\n\n");
    }
    out.push_str("data: [DONE]\n\n");
    out
}

fn parse_sse_stream(s: &str) -> Result<Vec<Delta>> {
    let mut deltas = Vec::new();
    for payload in crate::wire::sse_data_payloads(s) {
        let parsed: serde_json::Value = serde_json::from_str(payload).context("SSE data not JSON")?;
        let text = parsed
            .get("choices")
            .and_then(|c| c.as_array())
            .and_then(|arr| arr.first())
            .and_then(|first| first.get("delta"))
            .and_then(|d| d.get("content"))
            .and_then(|t| t.as_str())
            .unwrap_or("")
            .to_string();
        deltas.push(Delta { content: text });
    }
    Ok(deltas)
}

/// OpenAI **Embeddings** (`/v1/embeddings`) — a DISTINCT Wire Format from Chat
/// Completions (different request/response shapes). Chapter 1 needs only the cheap
/// `extract_model` read (the embeddings body carries a top-level `"model"`); full
/// translation to/from `UnifiedCall` is a later chapter, so the heavy path bails
/// rather than pretend a chat shape.
pub struct OpenAiEmbeddings {
    id: WireFormatId,
}

impl OpenAiEmbeddings {
    pub fn new() -> Self {
        Self { id: WireFormatId("openai-embeddings".into()) }
    }
}

impl Default for OpenAiEmbeddings {
    fn default() -> Self { Self::new() }
}

impl WireFormatAdapter for OpenAiEmbeddings {
    fn id(&self) -> &WireFormatId { &self.id }

    fn extract_model(&self, bytes: &[u8]) -> Option<ModelId> {
        let v: serde_json::Value = serde_json::from_slice(bytes).ok()?;
        v.get("model")?.as_str().map(|s| ModelId(s.to_string()))
    }

    /// Rewrite the top-level `"model"` to the retargeted model — the dual of the read above (R1).
    fn set_model(&self, bytes: &[u8], model: &ModelId) -> Option<Vec<u8>> {
        let mut v: serde_json::Value = serde_json::from_slice(bytes).ok()?;
        v.as_object_mut()?.insert("model".to_string(), serde_json::Value::String(model.0.clone()));
        serde_json::to_vec(&v).ok()
    }

    fn parse_request(&self, _bytes: &[u8]) -> Result<UnifiedCall> {
        anyhow::bail!("openai-embeddings: translation not modeled (Chapter 1 reads model only)")
    }
    fn serialize_request(&self, _call: &UnifiedCall) -> Result<Vec<u8>> {
        anyhow::bail!("openai-embeddings: translation not modeled")
    }
    fn parse_response(&self, _bytes: &[u8]) -> Result<UnifiedResponse> {
        anyhow::bail!("openai-embeddings: translation not modeled")
    }
    fn serialize_response(&self, _response: &UnifiedResponse) -> Result<Vec<u8>> {
        anyhow::bail!("openai-embeddings: translation not modeled")
    }
}
