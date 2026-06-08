//! `WireFormatAdapter` — the parse/serialize contract for each vendor format.
//!
//! Per targets.md → Wire Format: *"Wire Format is the bridge between network
//! primitives (what the gateway sees on the wire) and business-domain concepts
//! (Model, Session, Tool, etc.)."*
//!
//! Each adapter knows one vendor's wire shape. The bidirectional contract:
//!
//!   * `parse_request(bytes) -> UnifiedCall` — *inbound*. Vendor JSON / SSE /
//!     gRPC bytes get translated to the gateway's canonical type.
//!   * `serialize_request(call) -> Vec<u8>` — *outbound*. Same call, vendor shape.
//!   * `parse_response(bytes) -> UnifiedResponse` — *inbound from upstream*.
//!   * `serialize_response(resp) -> Vec<u8>` — *outbound to client*.
//!
//! Same trait per Wire Format kind. The Wire Format Registry maps a
//! `WireFormatId` to an adapter; ingress + effect + translate Middlewares
//! consume the adapter for their direction of traffic.

use anyhow::Result;

use crate::domain::cost::Usage;
use crate::domain::targets::{FidelityGap, ModelId, WireFormatId};
use crate::domain::unified::{UnifiedCall, UnifiedResponse};

pub trait WireFormatAdapter: Send + Sync {
    fn id(&self) -> &WireFormatId;

    /// **Cheap field read — the light path.** Pull just the requested model out
    /// of a request body, *without* a full `parse_request` into `UnifiedCall`.
    /// The format owns this because the model lives in a vendor-specific shape;
    /// `resolve` delegates here rather than guessing the JSON layout. Best-effort:
    /// returns `None` for a body this format can't read a model from. The byte-blind
    /// Passthrough never overrides it (opaque bytes → `None`).
    fn extract_model(&self, _bytes: &[u8]) -> Option<ModelId> {
        None
    }

    /// **Cheap field WRITE — the dual of [`extract_model`](Self::extract_model).** Rewrite the
    /// body's model field to `model`, returning the new bytes. Used on a fallback/fan-out retarget
    /// so the body the upstream RECEIVES carries the same model the gateway authorized, priced, and
    /// traced — not the original request's model (R1). Same wire format only; a CROSS-format
    /// retarget is the `translate` plane's job (it re-serializes the whole body). `None` if this
    /// format can't do it (the byte-blind Passthrough, or a body it can't parse).
    fn set_model(&self, _bytes: &[u8], _model: &ModelId) -> Option<Vec<u8>> {
        None
    }

    /// **The light-path read on the RESPONSE** — token usage, the twin of
    /// `extract_model`. Pull `Usage` out of the (full) response body without a full
    /// `parse_response`. Handles both shapes: a unary JSON body, and an accumulated
    /// SSE stream where usage rides the final event(s). Best-effort `None` for a
    /// format/body that carries no usage (the byte-blind Passthrough never overrides).
    /// Called post-effect, once the response stream has been observed to completion.
    fn extract_usage(&self, _bytes: &[u8]) -> Option<Usage> {
        None
    }

    fn parse_request(&self, bytes: &[u8]) -> Result<UnifiedCall>;
    fn serialize_request(&self, call: &UnifiedCall) -> Result<Vec<u8>>;
    fn parse_response(&self, bytes: &[u8]) -> Result<UnifiedResponse>;
    fn serialize_response(&self, response: &UnifiedResponse) -> Result<Vec<u8>>;

    /// **Capability assessment.** Can THIS format (the translation *target*) express the
    /// canonical call? Returns the fidelity gaps — empty means an exact fit. The capability
    /// knowledge lives in the adapter (so it stays N, not N²): the target adapter alone knows
    /// what it can't represent. `from` is the originating format id, for the gap's provenance.
    /// Default: expresses everything (no gaps) — a format overrides only to declare its limits.
    /// The `translate` plugin turns the gaps into a `TranslationVerdict`
    /// (none → Proceed, soft → ProceedWithDegradation, any hard → RejectAndFallBack).
    fn assess(&self, _call: &UnifiedCall, _from: &WireFormatId) -> Vec<FidelityGap> {
        Vec::new()
    }
}
