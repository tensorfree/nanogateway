//! Budget — the `budget` plugin: a per-tenant spend cap, the **cost twin** of `quota`.
//!
//! Where `quota` counts *calls*, `budget` accumulates *cost* — and it's the cleanest demonstration
//! of the **budget = three-point control** from CONTROL-MODEL.md §3:
//!
//! - **reserve** (pre-dispatch): if the tenant has already spent ≥ its cap, reject **402** before
//!   any dial — a blown budget never reaches the provider.
//! - **settle** (post-dispatch): read the `pricing.cost` the post-effect plane computed and add the
//!   real micro-dollars to the tenant's running spend on the generic `Meter`.
//!
//! (The third point — an **in-flight** cap that cancels a stream mid-flight when it crosses the cap
//! — is the `Stream→Stream` frontier; deferred. The reserve/settle span across pre- and
//! post-dispatch is the part that rides existing seams today.)
//!
//! ONE plugin contributing TWO middlewares that share one `Meter` (like `fanout`'s middleware +
//! selector). `reserve` is `Surface::Action` at `PRE_EFFECT_POLICY`; `settle` is
//! `Surface::Observability` at the post-effect stage, `requires(pricing.cost-computed)` so it runs
//! after `pricing`. The cost dimension is the only thing that differs from `quota` — same Meter.

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use serde::Deserialize;

use crate::core::runtime::action::{Action, ActionKind, ContextUpdate, ReactiveAction};
use crate::core::runtime::capability::Capability;
use crate::core::runtime::context::ActionContext;
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;
use crate::domain::names::{Reason, StatusCode};
use crate::meter::{InMemoryMeter, Meter};

/// `[plugins.budget]` — a default per-tenant spend cap in micro-dollars, with per-tenant overrides.
#[derive(Debug, Clone, Deserialize)]
pub struct BudgetConfig {
    /// Default cap every tenant gets, in micro-dollars (1e-6 USD).
    pub micro_usd: u64,
    #[serde(default)]
    pub overrides: Vec<TenantBudget>,
    /// Per-call cost ESTIMATE held at reserve, in micro-dollars (R8 true reservation). While a call
    /// is in flight its estimate counts against the cap, so N concurrent calls can't each read
    /// "under cap" and all proceed past it; `settle` reconciles the estimate to the real cost. `0`
    /// (default) = no pre-hold — gate on already-settled spend only (the simple, racy-under-load
    /// floor). Set it to your typical/max call cost to make the cap hold under concurrency.
    #[serde(default)]
    pub estimate_micro_usd: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TenantBudget {
    pub tenant: String,
    pub micro_usd: u64,
}

impl BudgetConfig {
    fn cap_for(&self, tenant: &str) -> u64 {
        self.overrides.iter().find(|o| o.tenant == tenant).map(|o| o.micro_usd).unwrap_or(self.micro_usd)
    }
}

fn tenant_of(ctx: &ActionContext) -> Option<&str> {
    ctx.identity.as_ref().map(|i| i.tenant.0.as_str())
}

/// RESERVE — pre-dispatch: reject 402 if the tenant has already spent its cap.
struct BudgetReserve {
    meter: Arc<dyn Meter>,
    cfg: BudgetConfig,
}

#[async_trait]
impl Middleware for BudgetReserve {
    fn name(&self) -> &'static str {
        "budget"
    }
    fn stage(&self) -> Stage {
        Stage::PRE_EFFECT_POLICY // pre-dispatch: a blown budget never dials
    }
    fn requires(&self) -> Vec<Capability> {
        vec![Capability::AUTH_CONTEXT_RESOLVED] // keys on the resolved tenant
    }
    fn surface(&self) -> Surface {
        Surface::Action // it BLOCKS (Reject)
    }
    fn category(&self) -> Category {
        Category::Policy
    }

    async fn run(&self, ctx: &ActionContext) -> Result<Vec<Action>> {
        let Some(tenant) = tenant_of(ctx) else { return Ok(vec![]) };
        let cap = self.cfg.cap_for(tenant) as i64;
        // True reservation (R8): atomically HOLD this call's estimate against the cap. If holding it
        // would breach the cap, it's refused and nothing is held — so N concurrent calls can't all
        // read "under cap" and slip past (the stale-read race a `current`-then-decide had). `settle`
        // reconciles the held estimate to the real cost post-dispatch.
        if self.meter.reserve(tenant, self.cfg.estimate_micro_usd as i64, cap, None).is_err() {
            return Ok(vec![Action::gateway(ActionKind::Reactive(ReactiveAction::Reject {
                    status: StatusCode(402), // Payment Required — the spend cap is hit
                    reason: Reason::new(format!("budget exceeded for tenant '{tenant}'")),
                }), "budget")]);
        }
        Ok(vec![])
    }
}

/// SETTLE — post-dispatch: reconcile the reserved estimate to the real `pricing.cost`.
struct BudgetSettle {
    meter: Arc<dyn Meter>,
    /// The same per-call estimate `reserve` held — settle refunds it and charges the actual cost.
    estimate_micro_usd: u64,
}

#[async_trait]
impl Middleware for BudgetSettle {
    fn name(&self) -> &'static str {
        "budget"
    }
    fn stage(&self) -> Stage {
        Stage::RESPONSE_STREAM // post-effect: after pricing computed the cost
    }
    fn requires(&self) -> Vec<Capability> {
        vec![crate::pricing::COST_COMPUTED] // ordered after pricing; build fails if pricing absent
    }
    fn surface(&self) -> Surface {
        Surface::Observability // accounting only; never blocks (post-effect structurally can't)
    }
    fn category(&self) -> Category {
        Category::Enrichment
    }

    async fn run(&self, ctx: &ActionContext) -> Result<Vec<Action>> {
        let Some(tenant) = tenant_of(ctx) else { return Ok(vec![]) };
        // Reconcile the reservation (R8): REFUND the held estimate and CHARGE the real cost in one
        // adjustment — `actual - estimate`. A call with no cost (an error answer, no usage) still
        // refunds its estimate (actual = 0), so a held estimate never leaks on the served path.
        // (A call rejected by another gate AFTER reserve but before this post-effect runs is the
        // residual leak — the same RAII-cleanup the admission slot solves; production step.)
        let actual = ctx.extensions.get::<crate::pricing::Cost>().map(|c| c.micro_usd as i64).unwrap_or(0);
        self.meter.add(tenant, actual - self.estimate_micro_usd as i64, None);
        // Carry the running spend as an observable value so audit / a test can read it.
        let spent = self.meter.current(tenant, None);
        Ok(vec![Action::gateway(
            ActionKind::Context(ContextUpdate::Extension(Arc::new(BudgetSpent {
                tenant: tenant.to_string(),
                micro_usd: spent.max(0) as u64,
            }))),
            "budget",
        )])
    }
}

/// The tenant's running spend after this call settled — an observable value on the open seam.
#[derive(Debug)]
struct BudgetSpent {
    tenant: String,
    micro_usd: u64,
}

impl crate::core::runtime::context::ContextValue for BudgetSpent {
    fn kind(&self) -> &'static str {
        "budget.spent/v1"
    }
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({ "tenant": self.tenant, "micro_usd": self.micro_usd })
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Self-registration (F18). ONE `Meter` shared by reserve + settle (so settle's accumulation is
/// what reserve gates on). Content-required config: `[plugins.budget]` must set `micro_usd`.
pub fn register(r: &mut crate::plugins::PluginRegistry) {
    r.register(
        "budget",
        |deps| {
            let cfg: BudgetConfig = deps
                .plugin_config("budget")?
                .ok_or_else(|| anyhow::anyhow!("[plugins.budget] requires a `micro_usd` cap"))?;
            let meter: Arc<dyn Meter> = Arc::new(InMemoryMeter::new());
            let estimate_micro_usd = cfg.estimate_micro_usd; // shared by reserve (hold) + settle (reconcile)
            Ok(crate::plugins::PluginParts {
                middlewares: vec![
                    Arc::new(BudgetReserve { meter: Arc::clone(&meter), cfg }),
                    Arc::new(BudgetSettle { meter, estimate_micro_usd }),
                ],
                ..Default::default()
            })
        },
        |cfg| {
            serde_json::to_string(&cfg.plugins.get(&crate::domain::names::PluginName::new("budget")))
                .unwrap_or_default()
        },
    );
}

inventory::submit! { crate::plugins::PluginRegistrar(register) }
