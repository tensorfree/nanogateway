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

use super::action::Action;
use super::context::{ActionContext, SourceKind};
use super::stage::Stage;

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
    fn surface(&self) -> Surface;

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
    /// Distinct from `Layer::applies_to_route` (route/compile-time); this is
    /// per-call/runtime. Default: always applies.
    fn applies_to_call(&self, _ctx: &ActionContext) -> bool {
        true
    }

    /// The pure function. Reads from `ctx`, returns Actions. No side effects.
    async fn run(&self, ctx: &ActionContext) -> anyhow::Result<Vec<Action>>;
}
