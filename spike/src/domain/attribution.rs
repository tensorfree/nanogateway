//! `Attribution` — the resolved provenance of ONE governed attempt, carried verbatim on every
//! accounting/audit row.
//!
//! Usage, cost, and audit rows all answer the same "who / what / which call" question. Before this
//! they each *re-listed* the fields — `call_id`, `attempt`, `identity`, `tenant`, `model` — and
//! every plugin re-extracted them from the context. So adding one provenance dimension meant editing
//! every record struct AND every plugin that builds one: a change that ripples through all plugins is
//! the code smell this type removes.
//!
//! Now the cluster is named ONCE. A record embeds `Attribution` (`#[serde(flatten)]`, so the wire
//! shape stays flat) and adds only its own payload (the tokens / the cost / the chains). Built in one
//! place — [`ActionContext::attribution`](crate::core::runtime::context::ActionContext::attribution)
//! — so a new dimension lands there and flows to every row without touching a single plugin.
//!
//! It is the per-attempt projection of the call's resolved [`ExecutionContext`](super::auth::
//! ExecutionContext) (the WHO seam) plus the call coordinates (`call_id`/`attempt`, which can't live
//! on the *cached* ExecutionContext). The same growth seam ExecutionContext is, applied to rows.

use serde::Serialize;

use super::auth::IdentityId;
use super::names::CallId;
use super::targets::ModelId;

/// The provenance every accounting/audit row carries — see the module doc. Grown in one place.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Attribution {
    /// The logical call id — SHARED across every attempt of one request (the correlation key).
    pub call_id: CallId,
    /// The per-attempt index under `call_id` (`0` = primary, `1..` = fallback/fan-out). Distinguishes
    /// rows that share a `call_id`; `attempt_id()` = `call_id#attempt`.
    pub attempt: u32,
    /// The resolved caller (when an auth plugin ran); `None` for an anonymous call.
    pub identity: Option<IdentityId>,
    /// The caller's tenant, when resolved.
    pub tenant: Option<String>,
    /// The model the call requested (extracted/forced by `resolve`); `None` for a byte-blind
    /// passthrough with no modeled format.
    pub model: Option<ModelId>,
}

impl Attribution {
    /// The per-attempt id — `call_id#attempt`. Trace/billing/audit stitching keys on this.
    pub fn attempt_id(&self) -> String {
        format!("{}#{}", self.call_id, self.attempt)
    }
}
