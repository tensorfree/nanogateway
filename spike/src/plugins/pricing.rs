//! Pricing — the second post-effect enrichment: `usage × rates → Cost`.
//!
//! The chapter's whole point is **additivity**: this is a new file (+ the `pricing/`
//! module) and *nothing else changes* — no `core/`, gateway, composer, or pipeline edit.
//! Its dependency on `usage` is declared, not wired: it `requires` the
//! `usage.extracted` Capability, so the composer (a) **fails the build** if
//! `usage` isn't present and (b) orders `pricing` *after* it — both for free,
//! the same edge scaffolded in Chapter 5.
//!
//! It reads `Usage` off the open `Extensions` map (`ctx.extensions.get::<UsageValue>()`),
//! prices it for the call's deployment (`model@provider`), carries
//! the `Cost` as a plugin-defined `Extension` (the core never names "Cost"), and emits a
//! `CostRecord` to the `CostSink`. Observability surface — post-effect, it can't block.

use std::sync::Arc;

use async_trait::async_trait;

use crate::core::runtime::action::{
    Action, ActionKind, ContextUpdate, ImperativeAction, ImperativeEffect,
};
use crate::core::runtime::capability::Capability;
use crate::core::runtime::context::ActionContext;
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;
use crate::domain::names::PluginName;
use crate::pricing::{CostRecord, CostSink, LogCostSink, PricingConfig, PricingService};

/// Writes one cost row to the sink (the open `Custom` plane). Holds its own sink.
#[derive(Debug)]
struct EmitCost {
    sink: Arc<dyn CostSink>,
    record: CostRecord,
}

#[async_trait]
impl ImperativeEffect for EmitCost {
    fn kind(&self) -> &'static str {
        "pricing.cost"
    }
    async fn perform(&self) {
        self.sink.record(self.record.clone());
    }
}

struct PricingMiddleware {
    pricing: PricingService,
    sink: Arc<dyn CostSink>,
}

#[async_trait]
impl Middleware for PricingMiddleware {
    fn name(&self) -> &'static str {
        "pricing"
    }
    fn stage(&self) -> Stage {
        Stage::RESPONSE_STREAM // post-effect: after usage put Usage on Extensions
    }
    fn requires(&self) -> Vec<Capability> {
        // The edge: usage must be extracted first. Build fails fast if no provider;
        // composer orders pricing after usage (even same Stage).
        vec![crate::usage::USAGE_EXTRACTED]
    }
    fn provides(&self) -> Vec<Capability> {
        // The cost is on the Extensions map → a downstream reader (`budget`'s settle) requires
        // this to be ordered after us. Declared at the pricing boundary, not in core.
        vec![crate::pricing::COST_COMPUTED]
    }
    fn surface(&self) -> Surface {
        Surface::Observability // never blocks (and post-effect can't, structurally)
    }
    fn category(&self) -> Category {
        Category::Enrichment
    }

    async fn run(&self, ctx: &ActionContext) -> anyhow::Result<Vec<Action>> {
        // No usage (no answer / byte-blind format) → nothing to price. Read it from the
        // OPEN Extensions map by type — `usage` put it there (the `USAGE_EXTRACTED`
        // capability we `require` guarantees it ran first); the core names no "usage".
        let Some(usage) = ctx.extensions.get::<crate::usage::UsageValue>().map(|u| &u.0) else {
            return Ok(vec![]);
        };
        // The deployment key is `model@provider`; without both we can't look up a rate.
        let (Some(model), Some(up)) = (ctx.model.as_ref(), ctx.upstream.as_ref()) else {
            return Ok(vec![]);
        };
        let deployment = format!("{}@{}", model.0, up.provider.0);
        // No rate for this deployment → record usage without cost (don't guess).
        let Some(cost) = self.pricing.price(usage, &deployment) else { return Ok(vec![]) };

        let record = CostRecord {
            call_id: ctx.call_id.clone(),
            identity: ctx.identity.as_ref().map(|i| i.id.clone()),
            tenant: ctx.identity.as_ref().map(|i| i.tenant.0.clone()),
            deployment,
            usage: *usage,
            cost,
        };

        Ok(vec![
            // Carry Cost as plugin-defined context state (F20) — audit/budget read it by
            // type; the core enumerates nothing.
            Action::gateway(ActionKind::Context(ContextUpdate::Extension(Arc::new(cost))), "pricing"),
            // Emit the attributed cost row to the sink.
            Action::gateway(ActionKind::Imperative(ImperativeAction::Custom(Arc::new(EmitCost {
                    sink: Arc::clone(&self.sink),
                    record,
                }))), "pricing"),
        ])
    }
}

/// Self-registration (F18). Builds its `PricingService` from `[plugins.pricing]` rates,
/// and owns its `CostSink` (default log; a test injects an in-memory one via the generic
/// services seed). `requires(usage.extracted)` is the only thing linking it to
/// `usage` — declared, enforced at build.
pub fn register(r: &mut crate::plugins::PluginRegistry) {
    r.register(
        "pricing",
        |deps| {
            let cfg = deps.plugin_config::<PricingConfig>("pricing")?.unwrap_or_default();
            let pricing = PricingService::from_config(&cfg);
            // The plugin owns its sink — the log floor (a real warehouse sink is the same seam).
            let sink: Arc<dyn CostSink> = Arc::new(LogCostSink);
            Ok(crate::plugins::PluginParts::middleware(Arc::new(PricingMiddleware { pricing, sink })))
        },
        |cfg| serde_json::to_string(&cfg.plugins.get(&PluginName::new("pricing"))).unwrap_or_default(),
    );
}

inventory::submit! { crate::plugins::PluginRegistrar(register) }
