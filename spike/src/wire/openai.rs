//! OpenAI Chat Completions wire format adapter.
//!
//! Real OpenAI `/v1/chat/completions` JSON shape, including the SSE stream
//! variant (`data: {...}\n\n` per chunk, terminated by `data: [DONE]\n\n`).

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::format::WireFormatAdapter;
use crate::domain::targets::{ModelId, WireFormatId};
use crate::domain::unified::{
    CallKind, Delta, Message, SingleResponse, UnifiedCall, UnifiedResponse,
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
}

#[derive(Debug, Serialize, Deserialize)]
struct OpenAiMessage {
    role: String,
    content: String,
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
        })
    }

    fn serialize_request(&self, call: &UnifiedCall) -> Result<Vec<u8>> {
        let r = OpenAiRequest {
            model: call.model.as_ref().map(|m| m.0.clone()).unwrap_or_default(),
            messages: call.messages.iter()
                .map(|m| OpenAiMessage { role: m.role.clone(), content: m.content.clone() })
                .collect(),
            max_tokens: call.max_tokens,
        };
        Ok(serde_json::to_vec(&r)?)
    }

    fn parse_response(&self, bytes: &[u8]) -> Result<UnifiedResponse> {
        let text = std::str::from_utf8(bytes).context("response not utf-8")?;
        if text.starts_with("data: ") || text.contains("\ndata: ") {
            let deltas = parse_sse_stream(text)?;
            return Ok(UnifiedResponse::Stream(deltas));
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
            UnifiedResponse::Stream(deltas) => Ok(serialize_sse_stream(deltas).into_bytes()),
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
    for block in s.split("\n\n").filter(|b| !b.trim().is_empty()) {
        let data_line = block
            .lines()
            .find(|l| l.starts_with("data: "))
            .ok_or_else(|| anyhow::anyhow!("SSE block missing data: line"))?;
        let payload = &data_line["data: ".len()..];
        if payload == "[DONE]" { continue; }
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
