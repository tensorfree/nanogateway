//! RoutingStrategy — the **routing extension axis**.
//!
//! Routing answers "*where does this call go?*" — one target, an ordered fallback chain, or a
//! concurrent fan-out. That is a DIFFERENT question from "*may this call proceed, and how is it
//! shaped?*" (the `Middleware` plane) and from "*which of N answers wins?*" (the `Selector`
//! plane). It is a distinct contract on purpose.
//!
//! **Why not just a `Middleware`?** A middleware is `fn(&ActionContext) -> Vec<Action>` — it sees
//! the WHOLE context. A real routing decision keys on LIVE operational state: provider health,
//! current cost, load, sticky-session affinity. If routing were a middleware, that live state
//! would have to be parked on `ActionContext`, where every *other* middleware (authz, pricing,
//! audit) would then see it — input over-sharing that calcifies the moment a second state-aware
//! plugin exists. A separate contract gives routing a SCOPED input ([`RoutingView`]) so routing's
//! inputs stay on routing's plane.
//!
//! **The value boundary is unchanged.** A strategy only *produces* a [`RoutePlan`] — and a
//! `RoutePlan` is exactly the `DispatchPlan` / `FanOutPlan` value the kernel already knows how to
//! execute. The kernel still owns the bounded re-dispatch loop, the concurrent fan-out, and the
//! per-attempt accounting. We changed the PRODUCER (off the middleware plane, onto a scoped view),
//! not the value the kernel consumes nor the kernel's consumption of it.

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;

use super::context::{DispatchPlan, FanOutPlan};
use crate::domain::auth::Identity;
use crate::domain::request::Request;
use crate::domain::targets::{ModelId, Upstream};

/// What a routing strategy decides. Both variants are VALUES the kernel already executes:
/// `Sequential` walks the bounded fallback loop; `FanOut` runs the concurrent strategy. A
/// strategy returns one of these; it never dials, retries, or re-enters the engine.
pub enum RoutePlan {
    /// An ordered fallback chain — try each in turn through the whole governed pipeline.
    Sequential(DispatchPlan),
    /// Run several candidates concurrently and reconcile (best-of-N / first-of-N).
    FanOut(FanOutPlan),
}

/// The SCOPED, read-only input a routing strategy sees — deliberately NARROWER than the full
/// `ActionContext` a `Middleware` gets. Routing keys on the resolved primary target, the request,
/// the identity, and LIVE operational state ([`RoutingState`]). Keeping these on a dedicated view
/// is the whole point of the separate contract: state-aware routing never parks its inputs on the
/// shared `ActionContext` where unrelated middlewares would see them.
pub struct RoutingView<'a> {
    /// The inbound request (read-only) — a strategy may key on its shape (e.g. tool vs LLM call).
    pub request: &'a Request,
    /// The resolved primary upstream (`resolve` ran before routing). `None` only pre-resolve.
    pub primary: Option<&'a Upstream>,
    /// The requested model, as extracted by `resolve`. `None` when the body carries none.
    pub model: Option<&'a ModelId>,
    /// The resolved Principal's identity (for identity-aware routing — tier, tenant). `None` for
    /// an unauthenticated call.
    pub identity: Option<&'a Identity>,
    /// Live operational state a strategy may consult (health / cost / load / sticky affinity).
    /// Empty today; the OPEN TYPE-MAP [`RoutingState`] is the seam.
    pub state: &'a RoutingState,
}

/// Live operational state a routing strategy may consult — provider health, current cost, load,
/// sticky-session affinity. An **open type-map** (the same pattern as [`Services`](super::services::
/// Services)), NOT a fixed trait: a state-aware strategy fetches a capability it understands BY TYPE
/// (`view.state.get::<ProviderHealth>()`), and a NEW capability is a newly *inserted type* — it
/// changes neither this contract nor any existing strategy. That's why the empty default is fine
/// today and adding capacity-/health-awareness later (the provider-capacity chapter) won't reopen
/// the core or break an implementor — the R11 fix for what was an empty marker trait.
#[derive(Default)]
pub struct RoutingState {
    by_type: HashMap<TypeId, Arc<dyn Any + Send + Sync>>,
}

impl RoutingState {
    /// Insert a state capability (the composition root / a state service does this).
    pub fn insert<T: Any + Send + Sync>(&mut self, value: Arc<T>) {
        self.by_type.insert(TypeId::of::<T>(), value);
    }
    /// Fetch a state capability by type, or `None` if no backend provides it.
    pub fn get<T: Any + Send + Sync>(&self) -> Option<Arc<T>> {
        self.by_type.get(&TypeId::of::<T>()).and_then(|v| v.clone().downcast::<T>().ok())
    }
}

/// A routing strategy: decide where a call goes. Contributed by a plugin via
/// `PluginParts::routing`; the kernel runs the registered strategies at ONE defined point (after
/// `resolve` set the primary, before any dial) and executes the first plan produced.
#[async_trait]
pub trait RoutingStrategy: Send + Sync {
    /// A stable name for traces/diagnostics (never matched on by the core).
    fn name(&self) -> &'static str;

    /// Decide a route for this call, or `None` to DEFER — meaning "I have no opinion": the next
    /// strategy decides, and if none does, it's a plain single dispatch (Chapter 1). `async` so a
    /// strategy can consult live state (a health probe, a cost table) without blocking.
    async fn route(&self, view: &RoutingView<'_>) -> Option<RoutePlan>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(PartialEq, Debug)]
    struct ProviderHealth(bool);

    #[test]
    fn routing_state_is_an_open_type_map() {
        // R11: a state-aware strategy fetches a capability BY TYPE — adding one is an inserted type,
        // not a trait edit. Empty default has nothing; an inserted capability round-trips by type.
        let empty = RoutingState::default();
        assert!(empty.get::<ProviderHealth>().is_none(), "empty state yields no capability");

        let mut state = RoutingState::default();
        state.insert(Arc::new(ProviderHealth(true)));
        assert_eq!(state.get::<ProviderHealth>().as_deref(), Some(&ProviderHealth(true)));
        // A capability the map doesn't hold is absent — never a panic.
        assert!(state.get::<u32>().is_none());
    }
}
