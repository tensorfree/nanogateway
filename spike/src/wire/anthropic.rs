//! Anthropic Messages wire format adapter.
//!
//! Real Anthropic JSON shapes — `/v1/messages` requests + SSE response streams.
//! For streaming responses, we serialize as concatenated SSE events
//! (`event: content_block_delta\ndata: {...}\n\n`) and parse the same shape.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::format::WireFormatAdapter;
use crate::domain::targets::{FidelityGap, ModelId, Severity, WireFormatId};
use crate::domain::unified::{
    CallKind, Delta, Message, ResponseFormat, SingleResponse, ToolDef, UnifiedCall,
    UnifiedResponse,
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tools: Vec<AnthropicTool>,
}

#[derive(Debug, Serialize, Deserialize)]
struct AnthropicMessage {
    role: String,
    content: String,
}

/// Anthropic's tool shape — same fields as `ToolDef` but the schema key is `input_schema`,
/// not `parameters`. A thin rename on the way in/out is the whole adapter difference.
#[derive(Debug, Serialize, Deserialize)]
struct AnthropicTool {
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    input_schema: serde_json::Value,
}

impl AnthropicTool {
    fn into_unified(self) -> ToolDef {
        ToolDef { name: self.name, description: self.description, parameters: self.input_schema }
    }
    fn from_unified(t: ToolDef) -> Self {
        AnthropicTool { name: t.name, description: t.description, input_schema: t.parameters }
    }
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

    /// Anthropic Messages carries the model at the top-level `"model"` field — a
    /// cheap read, no full `parse_request`; the relay still forwards bytes intact.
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

    /// Read token usage off the response — unary JSON or an accumulated SSE stream.
    /// Unary: `usage:{input_tokens, output_tokens, cache_read_input_tokens?}`.
    /// SSE: `message_start` carries `message.usage.input_tokens`; `message_delta`
    /// carries the (cumulative) `usage.output_tokens` — so we scan all events and take
    /// the last seen of each.
    fn extract_usage(&self, bytes: &[u8]) -> Option<crate::domain::cost::Usage> {
        use crate::domain::cost::Usage;
        let text = std::str::from_utf8(bytes).ok()?;
        let usage_from = |u: &serde_json::Value, acc: &mut Usage, found: &mut bool| {
            // Saturating, not a truncating `as` cast — a value past u32 (never real for
            // token counts, but unsound to wrap silently) clamps instead of overflowing.
            if let Some(i) = u.get("input_tokens").and_then(|x| x.as_u64()) {
                acc.tokens_in = u32::try_from(i).unwrap_or(u32::MAX);
                *found = true;
            }
            if let Some(o) = u.get("output_tokens").and_then(|x| x.as_u64()) {
                acc.tokens_out = u32::try_from(o).unwrap_or(u32::MAX);
                *found = true;
            }
            if let Some(c) = u.get("cache_read_input_tokens").and_then(|x| x.as_u64()) {
                acc.tokens_cached = u32::try_from(c).unwrap_or(u32::MAX);
            }
        };
        // SSE stream — combine `message_start` (input) + final `message_delta` (output).
        // TODO(wire): classify by `content-type` (`text/event-stream` vs `application/json`,
        // which the gateway already preserves on `Response.headers`), not by body-sniffing
        // — a unary body that happens to contain `\nevent:` would be misread as a stream.
        // Body-sniffing should be the fallback, not the primary signal.
        if text.starts_with("event:") || text.contains("\nevent:") {
            let mut acc = Usage::default();
            let mut found = false;
            for data in crate::wire::sse_data_payloads(text) {
                let Ok(v) = serde_json::from_str::<serde_json::Value>(data) else { continue };
                if let Some(u) = v.get("message").and_then(|m| m.get("usage")) {
                    usage_from(u, &mut acc, &mut found);
                }
                if let Some(u) = v.get("usage") {
                    usage_from(u, &mut acc, &mut found);
                }
            }
            return found.then_some(acc);
        }
        // Unary JSON body.
        let v: serde_json::Value = serde_json::from_slice(bytes).ok()?;
        let u = v.get("usage")?;
        let mut acc = Usage::default();
        let mut found = false;
        usage_from(u, &mut acc, &mut found);
        found.then_some(acc)
    }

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
            tools: r.tools.into_iter().map(AnthropicTool::into_unified).collect(),
            // Anthropic Messages has no `response_format` field — an Anthropic-origin call
            // never sets it, so the roundtrip is faithful. (Translating one TO Anthropic that
            // DOES set it is what `assess` flags.)
            response_format: None,
        })
    }

    fn serialize_request(&self, call: &UnifiedCall) -> Result<Vec<u8>> {
        let r = AnthropicRequest {
            model: call.model.as_ref().map(|m| m.0.clone()).unwrap_or_default(),
            messages: call.messages.iter()
                .map(|m| AnthropicMessage { role: m.role.clone(), content: m.content.clone() })
                .collect(),
            max_tokens: call.max_tokens,
            tools: call.tools.iter().cloned().map(AnthropicTool::from_unified).collect(),
        };
        Ok(serde_json::to_vec(&r)?)
    }

    fn parse_response(&self, bytes: &[u8]) -> Result<UnifiedResponse> {
        let text = std::str::from_utf8(bytes).context("response not utf-8")?;
        // SSE stream? Detect by presence of `event:` line.
        if text.starts_with("event:") || text.contains("\nevent:") {
            let deltas = parse_sse_stream(text)?;
            // Reassemble usage from the stream (the SSE-aware path), so the canonical response is
            // COMPLETE — a consumer reads tokens off `Stream` the same as off `Single`.
            let usage = self.extract_usage(bytes).unwrap_or_default();
            return Ok(UnifiedResponse::Stream {
                deltas,
                tokens_in: usage.tokens_in,
                tokens_out: usage.tokens_out,
            });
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
            UnifiedResponse::Stream { deltas, .. } => Ok(serialize_sse_stream(deltas).into_bytes()),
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

    /// Anthropic Messages has no `response_format` field. So a call that asks for one can't be
    /// expressed natively: a JSON *object* can be emulated by prompting (a SOFT gap — degrade),
    /// but a strict JSON *schema* can't be enforced at all (a HARD gap — reject before dialing).
    /// `tools`/text round-trip exactly, so they produce no gap.
    fn assess(&self, call: &UnifiedCall, from: &WireFormatId) -> Vec<FidelityGap> {
        let gap = |feature: &str, severity| FidelityGap {
            feature: feature.to_string(),
            source: from.0.clone(),
            target: self.id.0.clone(),
            severity,
        };
        match &call.response_format {
            None | Some(ResponseFormat::Text) => vec![],
            Some(ResponseFormat::JsonObject) => vec![gap("response_format=json-object", Severity::Soft)],
            Some(ResponseFormat::JsonSchema { .. }) => {
                vec![gap("response_format=json-schema", Severity::Hard)]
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
    for payload in crate::wire::sse_data_payloads(s) {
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

#[cfg(test)]
mod usage_tests {
    //! Tier-1: read token usage off the Anthropic response — unary AND streaming.
    use super::*;

    fn adapter() -> AnthropicMessages {
        AnthropicMessages { id: WireFormatId("anthropic-messages".into()) }
    }

    #[test]
    fn unary_body_usage() {
        let body = br#"{"role":"assistant","content":[{"type":"text","text":"Tokyo"}],
            "usage":{"input_tokens":17,"output_tokens":5,"cache_read_input_tokens":2}}"#;
        let u = adapter().extract_usage(body).expect("usage");
        assert_eq!(u.tokens_in, 17);
        assert_eq!(u.tokens_out, 5);
        assert_eq!(u.tokens_cached, 2);
    }

    #[test]
    fn sse_stream_usage_combines_start_and_final_delta() {
        // Real Anthropic shape: input in `message_start`, output (cumulative) in the
        // final `message_delta`. The chunks-as-text the gateway will have teed.
        let sse = "\
event: message_start\n\
data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":17,\"output_tokens\":1}}}\n\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"Tok\"}}\n\n\
event: message_delta\n\
data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":5}}\n\n";
        let u = adapter().extract_usage(sse.as_bytes()).expect("usage");
        assert_eq!(u.tokens_in, 17, "input from message_start");
        assert_eq!(u.tokens_out, 5, "output from the final message_delta");
    }

    #[test]
    fn no_usage_is_none() {
        assert!(adapter().extract_usage(br#"{"role":"assistant","content":[]}"#).is_none());
        assert!(adapter().extract_usage(b"not json").is_none());
    }

    /// The **realistic** Anthropic stream: usage is buried in a full event soup
    /// (`ping`, `content_block_start/stop`, multiple deltas, `message_stop`). Proves
    /// `extract_usage` picks it out of the noise — not just the minimal 3-event case.
    /// AND proves chunk-boundary independence: the events are delivered as arbitrary
    /// network chunks (one even splits mid-event), then **concatenated** the way the
    /// gateway's tee will accumulate them before extraction.
    #[test]
    fn realistic_sse_soup_split_across_chunks() {
        let events = "\
event: message_start\n\
data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":42,\"output_tokens\":1}}}\n\n\
event: ping\n\
data: {\"type\":\"ping\"}\n\n\
event: content_block_start\n\
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"To\"}}\n\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"kyo\"}}\n\n\
event: content_block_stop\n\
data: {\"type\":\"content_block_stop\",\"index\":0}\n\n\
event: message_delta\n\
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":9}}\n\n\
event: message_stop\n\
data: {\"type\":\"message_stop\"}\n\n";

        // Deliver as arbitrary network chunks — boundaries that do NOT align with SSE
        // events (one splits the message_start event in two) — then reassemble (the tee).
        let bytes = events.as_bytes();
        let chunks: Vec<&[u8]> = vec![&bytes[..30], &bytes[30..200], &bytes[200..]];
        let reassembled: Vec<u8> = chunks.concat();
        assert_eq!(reassembled, bytes, "concat is faithful");

        let u = adapter().extract_usage(&reassembled).expect("usage from the soup");
        assert_eq!(u.tokens_in, 42, "input from message_start, amid the noise");
        assert_eq!(u.tokens_out, 9, "output from the final message_delta");
    }
}
