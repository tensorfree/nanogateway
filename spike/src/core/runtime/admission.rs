//! AdmissionController — the **admission** control point: accept or reject a request *before it
//! enters the pipeline at all* (before identity, routing, or any dial).
//!
//! This is the one thing the `Middleware` plane structurally cannot do. A `Middleware` is
//! **fire-once** — `fn(&ActionContext) -> Vec<Action>` — so it can reject, but it cannot **hold a
//! resource across the whole request**. A global **concurrency cap** needs exactly that: acquire a
//! slot at the door, hold it across the dial, release on completion. So admission is a distinct,
//! deliberate core seam (the second after `RoutingStrategy`): `serve` runs registered controllers
//! at the very top, and an `Accepted` controller may hand back a **slot** that `serve` holds for the
//! request's lifetime — dropping it (when `serve` returns) releases the resource (RAII).
//!
//! Authority shrinks across dispatch (`block-is-pre-dispatch`): admission is the *earliest* block,
//! before even identity. It names no plugin — `concurrency` (and IP/DDoS, were it request-spanning)
//! implement this contract; the core knows only "a controller said accept/reject + maybe a slot."

use async_trait::async_trait;

use crate::domain::names::{Reason, StatusCode};
use crate::domain::request::Request;

/// An opaque RAII handle for a resource an admission controller acquired (e.g. a concurrency slot).
/// `serve` holds it for the whole request; **dropping it releases the resource**. The core treats
/// it as an opaque token — the controller's `Drop` impl does the release.
pub type AdmissionSlot = Box<dyn Send + Sync>;

/// A controller's verdict on whether to accept a request into the pipeline.
pub enum Admit {
    /// Accepted — optionally holding a slot `serve` keeps until the request finishes.
    Accepted(Option<AdmissionSlot>),
    /// Rejected at the door — the request never enters the pipeline.
    Rejected { status: StatusCode, reason: Reason },
}

/// Decide whether to admit a request *before* anything else runs. Contributed by a plugin via
/// `PluginParts::admission`; `serve` runs every registered controller at the top, before the
/// dispatch loop. The first `Rejected` short-circuits; every `Accepted` slot is held for the
/// request's lifetime.
#[async_trait]
pub trait AdmissionController: Send + Sync {
    /// A stable name for traces/diagnostics (never matched on by the core).
    fn name(&self) -> &'static str;

    /// Accept the request (optionally acquiring a slot to hold), or reject it at the door. Runs
    /// before identity — it may key only on the raw request (e.g. a concurrency gauge ignores it
    /// entirely; a request-spanning rate gate would read headers).
    async fn admit(&self, request: &Request) -> Admit;
}
