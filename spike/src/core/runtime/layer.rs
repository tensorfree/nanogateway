//! Layer + Capability — the plugin model.
//!
//! Per behavior.md → Layer + Capability: a Layer is a bundle of Middlewares
//! that ship together, declaring what *Capabilities* it provides + requires.
//! The framework resolves the dependency DAG at boot.
//!
//! This is the structural answer to the god-crate problem: new features ship
//! as new Layers; the core doesn't change.

use std::sync::Arc;

use super::middleware::Middleware;
use crate::domain::names::RoutePath;
use crate::domain::targets::TrafficKind;

/// A Capability is a string-named dependency. Layers declare what they
/// provide + require; the Composer's DAG resolution links them.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Capability(pub &'static str);

impl Capability {
    /// Provided by the ingress `resolve` (it sets `ctx.upstream`); required by
    /// `relay`, so the DAG guarantees resolution-before-dispatch and fails fast if
    /// a dispatch plugin is enabled without an ingress resolver.
    pub const UPSTREAM_RESOLVED: Capability = Capability("upstream-resolved");
    pub const AUTH_CONTEXT_RESOLVED: Capability = Capability("auth-context-resolved");
    pub const SCOPE_RESOLVED: Capability = Capability("scope-resolved");
    pub const TARGET_RESOLVED: Capability = Capability("target-resolved");
    pub const DISPATCH_TARGET_RESOLVED: Capability = Capability("dispatch-target-resolved");
    pub const UNIFIED_CALL_READY: Capability = Capability("unified-call-ready");
    pub const AUDIT_DESTINATION_CONFIGURED: Capability =
        Capability("audit-destination-configured");
    pub const SESSION_REGISTRY: Capability = Capability("session-registry");
    /// Provided by `extract-usage`; required by `pricing`. This is what
    /// forces `extract-usage` to run *before* `pricing` within the same
    /// Stage — a dependency, not name-ordering luck.
    pub const USAGE_EXTRACTED: Capability = Capability("usage-extracted");
}

/// Per-route filter context — the data Layers see when deciding whether
/// they're in a route's base composition. Typed: `RoutePath` and `TrafficKind`
/// instead of bare strings.
///
/// **The core names no plugin here.** There is deliberately no `vcr_mode` (or
/// any other plugin's vocabulary) — that was an encapsulation break (FINDING
/// F15). A Layer keys its applicability on `domain`/`path` only; per-call
/// behavior like cache/replay is decided at runtime by the plugin reading the
/// call (a cache hit), not by a core field naming the plugin.
pub struct RouteContext<'a> {
    pub path: &'a RoutePath,
    pub traffic_kind: TrafficKind,
}

/// A Layer is a bundle of Middlewares.
pub trait Layer: Send + Sync {
    fn name(&self) -> &'static str;
    fn provides(&self) -> Vec<Capability>;
    fn requires(&self) -> Vec<Capability>;
    fn middlewares(&self) -> Vec<Arc<dyn Middleware>>;

    /// Per-route applicability — a Layer that doesn't apply to a route is not
    /// in the precomputed base composition for that route. Per behavior.md →
    /// "Pipeline composition is per-call resolved": only applicable Middlewares
    /// are in the chain; no `if (not applicable) skip` in Middleware bodies.
    fn applies_to_route(&self, _route: &RouteContext<'_>) -> bool {
        true
    }

    /// The Layer's **effector** for the execution plane (FINDING F33), if it has
    /// one. A plugin whose terminal Action is a Shortcut (replay, cache) or which
    /// has a post-forward side effect (recording) returns it here; the gateway
    /// collects effectors from enabled Layers and `serve` dispatches to them, so
    /// the executor names no plugin. Default: none (most Layers only `decide`).
    fn effector(&self) -> Option<Arc<dyn super::effector::Effector>> {
        None
    }
}
