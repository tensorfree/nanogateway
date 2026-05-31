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
    async fn fulfill(&self, _action: &ReactiveAction) -> Option<Response> {
        None
    }

    /// Observe (and optionally transform) a freshly-forwarded `Response` — e.g.
    /// tee it into a store under a key the chain annotated. Default: pass through.
    async fn after_forward(&self, _annotations: &Annotations, response: Response) -> Response {
        response
    }
}
