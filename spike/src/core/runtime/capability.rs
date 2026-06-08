//! Capability + RouteContext — the plugin composition vocabulary.
//!
//! A **Capability** is a declared dependency between Middlewares (`provides` /
//! `requires`); the Composer resolves the DAG at boot and orders consumers after
//! providers. There is no "Layer" runtime object — a plugin is a register fn that
//! contributes self-describing Middlewares (which carry their own Capabilities)
//! and Effectors. This is the structural answer to the god-crate problem: new
//! features register new Middlewares; the core doesn't change.

use crate::domain::names::RoutePath;
use crate::domain::targets::TrafficKind;

/// A Capability is a **string-named** dependency — a contract token, not a plugin
/// name (a consumer requires the *capability* `some.thing-ready`; ANY provider
/// satisfies it, not a plugin by name). Middlewares declare what they provide +
/// require; the Composer's DAG resolution links them, orders consumer-after-provider,
/// and fails fast when a `requires` has no provider.
///
/// **It is named, NOT type-keyed, on purpose.** A Rust type (`TypeId`) does not cross a
/// dynamic-plugin boundary — a `.so`/third-party plugin compiles its own types, so
/// matching by type would *prevent* an external plugin ecosystem. A stable string
/// contract is the one thing that survives the boundary (the same choice gRPC service
/// names / OTel semconv keys make). Enforcement therefore stays a check over named
/// tokens (run whenever the plugin set is assembled — build for static plugins,
/// load-time for dynamic ones), never a compile-time choke point that would cost
/// extensibility. The deeper "did the provider actually populate the promised state"
/// guarantee is a **runtime** check (today `verify_reads`; later a payload schema
/// validated at the dynamic-plugin boundary), not the type system.
///
/// **Naming convention:** `<namespace>.<concept>` — core capabilities use the `core.`
/// namespace; a third-party plugin uses its own (`acme.fraud-score`) so tokens can't
/// collide across an ecosystem. A breaking change to a capability's implied payload
/// appends a version (`acme.fraud-score/v2`), so a v1 consumer won't silently bind
/// to a v2 provider.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Capability(pub &'static str);

impl Capability {
    /// Provided by the ingress `resolve` (it sets `ctx.upstream`); required by
    /// `relay`, so the DAG guarantees resolution-before-effect and fails fast if
    /// a effect plugin is enabled without an ingress resolver.
    pub const UPSTREAM_RESOLVED: Capability = Capability("core.upstream-resolved");
    pub const AUTH_CONTEXT_RESOLVED: Capability = Capability("core.auth-context-resolved");
    pub const SCOPE_RESOLVED: Capability = Capability("core.scope-resolved");
    pub const TARGET_RESOLVED: Capability = Capability("core.target-resolved");
    pub const DISPATCH_TARGET_RESOLVED: Capability = Capability("core.effect-target-resolved");
    pub const UNIFIED_CALL_READY: Capability = Capability("core.unified-call-ready");
    pub const AUDIT_DESTINATION_CONFIGURED: Capability =
        Capability("core.audit-destination-configured");
    pub const SESSION_REGISTRY: Capability = Capability("core.session-registry");
    // Feature-specific capability tokens (e.g. the usage→pricing edge) live at the
    // FEATURE boundary, not here — the core owns no feature token. See the owning
    // module's `pub const` (the composer resolves by string, so location is free).
}

/// Per-route filter context — the data middlewares see when deciding whether
/// they're in a route's base composition. Typed: `RoutePath` and `TrafficKind`
/// instead of bare strings.
///
/// **The core names no plugin here.** There is deliberately no `vcr_mode` (or
/// any other plugin's vocabulary) — that was an encapsulation break (FINDING
/// F15). A middleware keys its applicability on `domain`/`path` only; per-call
/// behavior like cache/replay is decided at runtime by the plugin reading the
/// call (a cache hit), not by a core field naming the plugin.
pub struct RouteContext<'a> {
    pub path: &'a RoutePath,
    pub traffic_kind: TrafficKind,
}

