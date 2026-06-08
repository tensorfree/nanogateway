//! Middleware — the atomic unit of pluggable behavior.
//!
//! Per behavior.md + properties.md → Testability: `fn(State) → Action` shape.
//! Pure-ish: reads `&ActionContext`, returns `Vec<Action>`. No global state.
//!
//! Each Middleware declares:
//!   * `stage()` — at which Stage it runs.
//!   * `name()` — for ordering + audit recording.
//!   * `surface()` — observability / action / both. Observability Middlewares
//!     are non-blocking by structural rule; the Executor distinguishes failure
//!     modes per surface (per properties.md → Limited blast radius).
//!   * `reads()` — which `SourceKind`s it consumes. The Composer verifies a
//!     Source is populated before invocation.
//!
//! Middlewares are typed by composition, not by inheritance. The framework
//! never branches on Middleware kind.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use super::action::Action;
use super::context::{ActionContext, SourceKind};
use super::capability::{Capability, RouteContext};
use super::stage::Stage;

/// A Middleware's **category** — its *type* of behavior. Lets operator policy
/// target a CLASS of plugins instead of naming each one (FINDING F24). A refine
/// rule that drops "all `policy` gates" automatically covers a newly-added rate
/// limiter — no fragile name list to keep in sync (forgetting one is a
/// silent security hole). A small canonical taxonomy, like `Stage`/`Surface`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Category {
    /// An accept/deny gate — *can block the call* (rate-limit, authorize,
    /// budget, risk-gate, ACL). This is the category operators bypass.
    Policy,
    /// Adds derived context (usage extraction, pricing).
    Enrichment,
    /// Rewrites the in-flight call (translation, header injection).
    Transform,
    /// Sends the call downstream, or serves a stored response.
    Effect,
    /// Reads + writes to sinks; never blocks (audit, record).
    Observability,
    /// Uncategorized — the default.
    Other,
}

/// Which governance surface a Middleware attaches to. Per behavior.md → "How
/// the two governance surfaces attach".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    /// Reads from Sources, writes to observability sinks. **Non-blocking by
    /// structural rule** — the Executor swallows panics here, the call continues.
    Observability,
    /// Produces Reactive or Imperative Actions. May block the call (Deny verdict).
    Action,
    /// Attaches to both surfaces (e.g. `audit-emit` observes everything and
    /// writes the record).
    Both,
}

#[async_trait]
pub trait Middleware: Send + Sync {
    fn name(&self) -> &'static str;
    fn stage(&self) -> Stage;

    /// Capabilities this Middleware **provides** to others (e.g. `resolve`
    /// provides `UPSTREAM_RESOLVED`). The Composer's DAG orders a consumer after
    /// its provider. Default: provides nothing.
    fn provides(&self) -> Vec<Capability> {
        vec![]
    }
    /// Capabilities this Middleware **requires** (e.g. `relay` requires
    /// `UPSTREAM_RESOLVED`). Missing at boot → fail-fast. Default: requires nothing.
    fn requires(&self) -> Vec<Capability> {
        vec![]
    }

    fn surface(&self) -> Surface;

    /// This Middleware's category — **required, no default** (FINDING F24). The
    /// author MUST classify every Middleware, so operator policy can target a
    /// *type* ("drop all `policy` gates") and a newly-added gate is covered
    /// automatically. Forgetting is a compile error, not a silent security
    /// hole. Designed to be impossible to get wrong: you can't add a gate
    /// without saying it's a gate.
    fn category(&self) -> Category;

    // TODO (F24): can operator policy bypass a Middleware by CATEGORY safely?
    // "drop all `policy` gates for super-admin" would also disable `authorize`
    // — catastrophic. A bypass-safety contract is needed (e.g. a plugin
    // declaring itself bypassable, so authz is structurally un-droppable), but
    // a blanket `bypassable()` on EVERY middleware is awkward — most have no
    // meaningful notion of it. Design this deliberately before shipping
    // category-targeted bypass. For now, `[[refine]]` drops by explicit NAME
    // only (conservative, safe).

    /// Declared Information Source dependencies. The framework verifies each
    /// declared Source is populated in `ActionContext` before `run` is called.
    /// Reading an undeclared / unpopulated Source is a structural error.
    fn reads(&self) -> &'static [SourceKind] {
        &[]
    }

    /// Per-**call** applicability, evaluated once auth + scope are resolved
    /// (FINDING F23). Returning `false` drops this Middleware from the *refined*
    /// composition for this call — so the chain can shrink on resolved facts
    /// (e.g. a super-admin bypasses rate-limit → a shorter path). This is
    /// composition, not an `if-skip` in `run`: a dropped Middleware never runs.
    /// Distinct from [`applies_to_route`](Self::applies_to_route)
    /// (route/build-time); this is per-call/runtime. Default: always applies.
    fn applies_to_call(&self, _ctx: &ActionContext) -> bool {
        true
    }

    /// May an operator `[[refine]]` rule DROP this Middleware from a call's chain (R7)? Default
    /// `true` (rate-limit, budget, guard, … are all legitimately bypassable for an on-call role).
    /// Security keystones override to `false`: `authorize` and `credentials` are **structurally
    /// un-droppable** — a refine rule that names one is refused, so a config typo or hostile rule
    /// can never produce an unauthenticated or un-credentialed call. (Admission isn't a Middleware,
    /// so it's already out of refine's reach.)
    fn droppable(&self) -> bool {
        true
    }

    /// Per-**route** applicability, evaluated at **build time** (gateway start /
    /// hot-reload) when the per-route composition is assembled. Returning `false`
    /// keeps this Middleware out of that route's composition entirely.
    ///
    /// This is the route-scoping mechanism: a plugin can contribute a Middleware
    /// that applies to *some* routes only — how a plugin **attaches to a specific
    /// provider** (and, later, to a specific model / deployment) rather than
    /// globally. It is decided at build time, NOT at refine time, because
    /// refinement (`applies_to_call`) runs *after* the AuthResolve Stage — an auth
    /// Middleware scoped to one provider must be absent from other providers'
    /// chains *before* it would ever run, not dropped afterwards. Default: applies
    /// to every route.
    fn applies_to_route(&self, _route: &RouteContext<'_>) -> bool {
        true
    }

    /// The pure function. Reads from `ctx`, returns Actions. No side effects.
    async fn run(&self, ctx: &ActionContext) -> anyhow::Result<Vec<Action>>;
}
