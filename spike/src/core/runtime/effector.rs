//! Effector — the **execution plane** (FINDING F33).
//!
//! The Pipeline *decides* (middlewares produce `Action` values); the executor
//! *performs*. `serve` performs the two built-in terminals itself — `Forward`
//! (via the `Forwarder`) and `Reject` — but everything else is an **effector** a
//! plugin registers. A plugin's terminal Shortcut (the recorder's replay, a
//! cache hit) is fulfilled by its effector; a post-forward side effect (recording
//! the response) is its effector observing the forwarded `Response`.
//!
//! This is why the executor names no plugin: record/replay, cache, … are
//! effectors, not branches in `serve`. The key passed to a Shortcut action and
//! the annotations passed here are opaque to the executor — each effector reads
//! only what it owns.

use std::collections::HashMap;

use async_trait::async_trait;

use super::action::ReactiveAction;
use crate::core::transport::forward::Response;
use crate::domain::names::AnnotationKey;

/// The chain's annotations, carried to effectors so they can read keys they own
/// (e.g. the recorder reads its "record under this key" marker).
pub type Annotations = HashMap<AnnotationKey, serde_json::Value>;

#[async_trait]
pub trait Effector: Send + Sync {
    /// Serve a terminal Shortcut Action directly (e.g. replay a recording),
    /// without dialing an upstream. `None` → this effector doesn't own that action.
    ///
    /// This is now the effector's ONLY job. Observing a forwarded response (the
    /// recorder's old `after_forward` tee) moved onto the generic POST-effect plane:
    /// `serve` tees once and runs `ResponseStream` middlewares, so response observation
    /// is a middleware concern, not a second execution-plane hook.
    async fn fulfill(&self, _action: &ReactiveAction) -> Option<Response> {
        None
    }
}

/// **Response-transform plane** (F: the response-side *transform*, symmetric to the
/// pre-effect request transform and the post-effect *observe*). A plugin that needs to
/// rewrite the answer BEFORE it reaches the client — translation re-serializing into the
/// client's wire format — contributes one of these. `serve` runs every transformer that
/// `applies` to the call, in composition order, to produce the delivery bytes; `ctx.response`
/// (the raw upstream answer) is left untouched, so post-effect observers (usage) still read
/// the provider's *real* response. The core names no plugin and holds no wire knowledge — it
/// just runs whatever transformers the composition contributed.
#[async_trait]
pub trait ResponseTransformer: Send + Sync {
    /// Does this transformer apply to this call? (`serve` only buffers the answer — losing
    /// streaming — when one does; otherwise the response streams through untouched.)
    fn applies(&self, ctx: &super::context::ActionContext) -> bool;

    /// Should the POST-EFFECT plane (usage / otel / audit) observe this transformer's *delivered*
    /// (rewritten) output instead of the raw upstream answer? Default `false`: post-effect sees the
    /// raw upstream bytes — correct for a **format-changing** transform like `translate`, whose
    /// rewrite is in the *client's* wire format the upstream-format parsers (`usage`/`unified`)
    /// can't read. A **content-redacting**, format-PRESERVING transform like `sanitize` returns
    /// `true`, so PII never reaches observability/export (the post-effect view is redacted too).
    /// `serve` switches the post-effect view to the delivered bytes only when EVERY applied
    /// transformer opts in (so a format-changing one keeps post-effect on the parseable raw answer).
    fn post_effect_sees_delivered(&self) -> bool {
        false
    }

    /// Rewrite the collected answer into the bytes to deliver, and optionally return a TRACE
    /// value (a `ContextValue` like `sanitize.trace/v1`) the delivery plane records on the observe
    /// seam — so what the transform did (e.g. how many redactions) is auditable. Reads `ctx` (its
    /// own per-call state, e.g. a translation directive it set pre-effect); never mutates it.
    /// `(rewritten, None)` for a transform with nothing to record (translation).
    async fn transform(
        &self,
        ctx: &super::context::ActionContext,
        response: super::context::CollectedResponse,
    ) -> (super::context::CollectedResponse, Option<std::sync::Arc<dyn super::context::ContextValue>>);
}

/// **Selection plane** — the reconciler for a `CollectAll` fan-out (best-of-N). When `serve` ran
/// N candidate calls concurrently it has N collected answers and needs ONE; a plugin contributes
/// a `Selector` to choose. The engine owns the fan-out + the accounting (every candidate billed);
/// the selector only picks the index. The deterministic spike selector reads the answers' content;
/// a future LLM judge runs as a managed dispatch the engine orchestrates (NOT a plugin re-entering
/// `serve`). Core names no plugin — it runs the contributed selector over the collected candidates.
#[async_trait]
pub trait Selector: Send + Sync {
    /// Does this selector apply to this call? (`false` → `serve` tries the next contributed one,
    /// or falls back to "first candidate".)
    fn applies(&self, ctx: &super::context::ActionContext) -> bool;

    /// Pick the winning candidate's index from the collected answers (in the order `serve` ran
    /// them). Reads `ctx` for its own config; never mutates it. `serve` clamps defensively, but a
    /// correct selector returns `0..candidates.len()`.
    async fn select(
        &self,
        ctx: &super::context::ActionContext,
        candidates: &[super::context::CollectedResponse],
    ) -> usize;
}
