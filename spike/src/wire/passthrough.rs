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
use crate::domain::unified::{UnifiedCall, UnifiedResponse};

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

    // Byte-blind by contract: a passthrough carries opaque bytes, it does NOT parse into the
    // typed `UnifiedCall`/`UnifiedResponse` domain (module doc). Synthesizing a degenerate
    // `UnifiedCall` (a fake `role:"raw"` message, `max_tokens: None`, …) would be a LIE — it
    // would let a body-reading Middleware (translation, fidelity, capability matching) believe
    // it had a parsed call when it has raw bytes. So these bail, exactly like `openai-embeddings`.
    // In practice they're never reached: a byte-blind provider has `wire_format: None`, and every
    // body-parsing plugin guards on `wire_format` being `Some` before fetching an adapter.
    fn parse_request(&self, _bytes: &[u8]) -> Result<UnifiedCall> {
        anyhow::bail!("passthrough is byte-blind: it carries opaque bytes, not a parsed UnifiedCall")
    }
    fn serialize_request(&self, _call: &UnifiedCall) -> Result<Vec<u8>> {
        anyhow::bail!("passthrough is byte-blind: nothing to serialize from UnifiedCall")
    }
    fn parse_response(&self, _bytes: &[u8]) -> Result<UnifiedResponse> {
        anyhow::bail!("passthrough is byte-blind: it carries opaque bytes, not a parsed UnifiedResponse")
    }
    fn serialize_response(&self, _response: &UnifiedResponse) -> Result<Vec<u8>> {
        anyhow::bail!("passthrough is byte-blind: nothing to serialize from UnifiedResponse")
    }
}
