//! Anthropic Messages wire format adapter.
//!
//! Real Anthropic JSON shapes — `/v1/messages` requests + SSE response streams.
//! For streaming responses, we serialize as concatenated SSE events
//! (`event: content_block_delta\ndata: {...}\n\n`) and parse the same shape.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::format::WireFormatAdapter;
use crate::domain::targets::{ModelId, WireFormatId};
use crate::domain::unified::{
    CallKind, Delta, Message, SingleResponse, UnifiedCall, UnifiedResponse,
};

pub struct AnthropicMessages {
    id: WireFormatId,
}

impl AnthropicMessages {
    pub fn new() -> Self {
        Self { id: WireFormatId("anthropic-messages".into()) }
    }
}

impl Default for AnthropicMessages {
    fn default() -> Self { Self::new() }
}

#[derive(Debug, Serialize, Deserialize)]
struct AnthropicRequest {
    model: String,
    messages: Vec<AnthropicMessage>,
    #[serde(default)]
    max_tokens: Option<u32>,
}

#[derive(Debug, Serialize, Deserialize)]
struct AnthropicMessage {
    role: String,
    content: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct AnthropicResponse {
    role: String,
    content: Vec<AnthropicContentBlock>,
    #[serde(default)]
    usage: Option<AnthropicUsage>,
}

#[derive(Debug, Serialize, Deserialize)]
struct AnthropicContentBlock {
    #[serde(rename = "type")]
    block_type: String,
    text: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct AnthropicUsage {
    input_tokens: u32,
    output_tokens: u32,
}

impl WireFormatAdapter for AnthropicMessages {
    fn id(&self) -> &WireFormatId { &self.id }

    fn parse_request(&self, bytes: &[u8]) -> Result<UnifiedCall> {
        let r: AnthropicRequest = serde_json::from_slice(bytes)
            .context("parse_request: invalid Anthropic Messages JSON")?;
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
        let r = AnthropicRequest {
            model: call.model.as_ref().map(|m| m.0.clone()).unwrap_or_default(),
            messages: call.messages.iter()
                .map(|m| AnthropicMessage { role: m.role.clone(), content: m.content.clone() })
                .collect(),
            max_tokens: call.max_tokens,
        };
        Ok(serde_json::to_vec(&r)?)
    }

    fn parse_response(&self, bytes: &[u8]) -> Result<UnifiedResponse> {
        let text = std::str::from_utf8(bytes).context("response not utf-8")?;
        // SSE stream? Detect by presence of `event:` line.
        if text.starts_with("event:") || text.contains("\nevent:") {
            let deltas = parse_sse_stream(text)?;
            return Ok(UnifiedResponse::Stream(deltas));
        }
        // Single response — vendor message object.
        let r: AnthropicResponse = serde_json::from_str(text)
            .context("parse_response: invalid Anthropic Messages JSON")?;
        let content_text: String = r.content.iter().map(|b| b.text.as_str()).collect::<Vec<_>>().join("");
        Ok(UnifiedResponse::Single(SingleResponse {
            content: serde_json::json!({ "role": r.role, "content": content_text }),
            tokens_in: r.usage.as_ref().map(|u| u.input_tokens).unwrap_or(0),
            tokens_out: r.usage.as_ref().map(|u| u.output_tokens).unwrap_or(0),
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
                let r = AnthropicResponse {
                    role: "assistant".into(),
                    content: vec![AnthropicContentBlock {
                        block_type: "text".into(),
                        text: content_text,
                    }],
                    usage: Some(AnthropicUsage {
                        input_tokens: s.tokens_in,
                        output_tokens: s.tokens_out,
                    }),
                };
                Ok(serde_json::to_vec(&r)?)
            }
        }
    }
}

fn serialize_sse_stream(deltas: &[Delta]) -> String {
    let mut out = String::new();
    for d in deltas {
        out.push_str("event: content_block_delta\n");
        out.push_str("data: ");
        out.push_str(&serde_json::to_string(&serde_json::json!({
            "type": "content_block_delta",
            "delta": { "type": "text_delta", "text": d.content }
        })).unwrap());
        out.push_str("\n\n");
    }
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
        let parsed: serde_json::Value = serde_json::from_str(payload).context("SSE data not JSON")?;
        let text = parsed
            .get("delta")
            .and_then(|d| d.get("text"))
            .and_then(|t| t.as_str())
            .unwrap_or("")
            .to_string();
        deltas.push(Delta { content: text });
    }
    Ok(deltas)
}
