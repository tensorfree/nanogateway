//! Per-request context handed to plugins.
//!
//! [`RequestCtx`] is built once per inbound request by the plugin chain
//! middleware and mutated as plugins run. [`EvalContext`] is the projection
//! a plugin hands to the CEL evaluator — it deliberately excludes the
//! framework-private state-backend handle so policy expressions can't reach
//! into storage from CEL.

use std::collections::HashMap;
use std::sync::Arc;

use http::{HeaderMap, Method};

use crate::cel::{CelEvaluator, CelValue};
use crate::state::StateBackend;

/// Caller identity resolved by upstream auth middleware.
///
/// Every field is optional because the auth middleware is itself optional;
/// when auth is disabled, all fields are `None` and CEL expressions can
/// fall through with `has(identity.user_id) ? ... : ...`.
#[derive(Debug, Clone, Default)]
pub struct Identity {
    pub user_id: Option<String>,
    pub workspace: Option<String>,
    pub team_id: Option<String>,
    pub tier: Option<String>,
    pub api_key_id: Option<String>,
}

/// Mutable view of the inbound request that plugins can read AND write.
///
/// Owned (not borrowed) so plugins can mutate headers, tags, etc. and have
/// the chain middleware propagate those mutations into the upstream request
/// on `Decision::Continue`. The middleware reconstructs `http::Request`
/// from the (possibly mutated) snapshot fields after the plugin chain runs.
///
/// `body` is `Some(_)` when at least one plugin in the chain declared
/// `wants_buffered_request()`; otherwise `None` and plugins should rely
/// on method/path/headers only. Buffering is opt-in to keep zero-body
/// plugins (rate-limit, auth) from paying the body-copy cost on every
/// request.
pub struct RequestSnapshot {
    pub method: Method,
    pub path: String,
    pub headers: HeaderMap,
    pub body: Option<bytes::Bytes>,
}

/// Tag map populated from headers, query params, or earlier plugins.
///
/// Keys are arbitrary strings; CEL accesses them as `tags.feature`.
pub type TagMap = HashMap<String, String>;

/// Plugin-visible state for CEL evaluation.
///
/// Plugins populate `state` with counters they've just fetched from the
/// [`StateBackend`] before evaluating limit/decision expressions. This is
/// what makes `count > limit` style rules work — the CEL program sees the
/// current counter value as plain `state.count`.
pub struct EvalContext<'a> {
    pub identity: &'a Identity,
    pub request: &'a RequestSnapshot,
    pub tags: &'a TagMap,
    pub state: HashMap<String, CelValue>,
}

/// Everything a plugin sees on a single request. Mutable for `Continue`
/// mutations to propagate into the upstream request.
///
/// `pending_extensions` is the chunnel plugins use to publish typed
/// values into the downstream request's `http::Extensions`. The bearer-
/// auth plugin puts the resolved API-key info there so the proxy handler
/// can read it as `Extension<RequestApiKeyExtension>` exactly as it did
/// when auth was a classical middleware. The chain merges this into
/// `parts.extensions` before forwarding upstream on `Decision::Continue`.
pub struct RequestCtx {
    pub identity: Identity,
    pub request: RequestSnapshot,
    pub tags: TagMap,
    pub state_backend: Arc<dyn StateBackend>,
    pub cel: Arc<CelEvaluator>,
    pub pending_extensions: http::Extensions,
}

impl RequestCtx {
    /// Build a fresh [`EvalContext`] tied to this request's identity, tags,
    /// and request snapshot. The `state` map starts empty — the calling
    /// plugin populates it with whatever counters/values its policy needs
    /// before invoking [`CelEvaluator::evaluate`].
    pub fn eval_context(&self) -> EvalContext<'_> {
        EvalContext {
            identity: &self.identity,
            request: &self.request,
            tags: &self.tags,
            state: HashMap::new(),
        }
    }
}
