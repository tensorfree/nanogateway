//! Pass-Through wire format — generic raw-bytes for vendors we don't model.
//!
//! Per targets.md → "Registry over OpenAPI": *"provides a generic Pass-Through
//! wire format for everything else."* The Pass-Through adapter doesn't parse
//! into the typed `UnifiedCall` domain — it carries opaque bytes through.
//!
//! Calls flowing as Pass-Through cannot be governed by Middlewares that read
//! the parsed body (translation, cross-Model fidelity, capability matching).
//! They CAN still be governed by Identity / Workspace / Target-keyed
//! Middlewares (rate-limit, authorize, audit) — those don't need the body.

use anyhow::Result;

use super::format::WireFormatAdapter;
use crate::domain::targets::WireFormatId;
use crate::domain::unified::{
    CallKind, Message, SingleResponse, UnifiedCall, UnifiedResponse,
};

pub struct Passthrough {
    id: WireFormatId,
}

impl Passthrough {
    pub fn new() -> Self {
        Self { id: WireFormatId("passthrough".into()) }
    }
}

impl Default for Passthrough {
    fn default() -> Self { Self::new() }
}

impl WireFormatAdapter for Passthrough {
    fn id(&self) -> &WireFormatId { &self.id }

    fn parse_request(&self, bytes: &[u8]) -> Result<UnifiedCall> {
        // Stash raw bytes as the single message content; no model parsing.
        Ok(UnifiedCall {
            kind: CallKind::LlmInference,
            model: None,
            messages: vec![Message {
                role: "raw".into(),
                content: String::from_utf8_lossy(bytes).into_owned(),
            }],
            tool: None,
            max_tokens: None,
        })
    }

    fn serialize_request(&self, call: &UnifiedCall) -> Result<Vec<u8>> {
        // Round-trip: the raw bytes live in messages[0].content.
        Ok(call.messages.first().map(|m| m.content.as_bytes().to_vec()).unwrap_or_default())
    }

    fn parse_response(&self, bytes: &[u8]) -> Result<UnifiedResponse> {
        Ok(UnifiedResponse::Single(SingleResponse {
            content: serde_json::json!({ "raw": String::from_utf8_lossy(bytes) }),
            tokens_in: 0,
            tokens_out: 0,
        }))
    }

    fn serialize_response(&self, response: &UnifiedResponse) -> Result<Vec<u8>> {
        match response {
            UnifiedResponse::Stream(deltas) => Ok(deltas
                .iter()
                .map(|d| d.content.as_bytes())
                .collect::<Vec<_>>()
                .concat()),
            UnifiedResponse::Single(s) => Ok(s
                .content
                .get("raw")
                .and_then(|v| v.as_str())
                .map(|s| s.as_bytes().to_vec())
                .unwrap_or_default()),
        }
    }
}
