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
//! `WireFormatId` to an adapter; ingress + dispatch + translate Middlewares
//! consume the adapter for their direction of traffic.

use anyhow::Result;

use crate::domain::targets::WireFormatId;
use crate::domain::unified::{UnifiedCall, UnifiedResponse};

pub trait WireFormatAdapter: Send + Sync {
    fn id(&self) -> &WireFormatId;
    fn parse_request(&self, bytes: &[u8]) -> Result<UnifiedCall>;
    fn serialize_request(&self, call: &UnifiedCall) -> Result<Vec<u8>>;
    fn parse_response(&self, bytes: &[u8]) -> Result<UnifiedResponse>;
    fn serialize_response(&self, response: &UnifiedResponse) -> Result<Vec<u8>>;
}
