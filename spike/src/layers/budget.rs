//! Budget Layer — when a Workspace's cumulative cost exceeds a configured
//! threshold, this Middleware emits **N** `CancelSession` Imperatives — one
//! per active Session in that Workspace — plus short-circuits the call that
//! tripped the budget. Demonstrates **cross-call control at scale** (S4 in
//! `ACHIEVEMENTS.md` headline properties).
//!
//! Per-plugin config: each Tenant gets a daily-budget threshold (USD). Read
//! via `LayerDeps::plugin_config::<BudgetConfig>("budget")`.
//!
//! Architectural commitments stressed:
//!   * **Cross-call control** (H1/H2 from PLAN.md): one call's Middleware
//!     fans out Imperatives to N other in-flight Sessions.
//!   * **SessionRegistry as cross-call state** — the same registry the
//!     `cross-session-cancel-on-tag` Middleware writes to.
//!   * **Per-plugin config** — the threshold isn't hardcoded; the Layer
//!     reads its own typed config slice.
//!   * **Imperative Action fanout** — a single Middleware emits N+1
//!     Imperatives (N cancels + 1 short-circuit).

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;

use crate::domain::auth::TenantId;
use crate::domain::names::{Reason, StatusCode, TagKey};
use crate::domain::work::{SessionId, SessionLifecycle};
use crate::layers::cross_session::{CancelSessionEffect, SessionRegistry};
use crate::core::runtime::action::{Action, ActionKind, DelegationSource, ImperativeAction, ReactiveAction};
use crate::core::runtime::context::{ActionContext, SourceKind};
use crate::core::runtime::layer::{Capability, Layer};
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;

/// Per-Tenant daily budget in USD. Configured under `plugins.budget` in YAML.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct BudgetConfig {
    /// Tenant id → daily budget threshold.
    #[serde(default)]
    pub tenants: HashMap<TenantId, f64>,
}

pub struct BudgetLayer {
    config: BudgetConfig,
    registry: SessionRegistry,
}

impl BudgetLayer {
    pub fn new(config: BudgetConfig, registry: SessionRegistry) -> Self {
        Self { config, registry }
    }
}

impl Layer for BudgetLayer {
    fn name(&self) -> &'static str { "budget" }
    fn provides(&self) -> Vec<Capability> { vec![] }
    fn requires(&self) -> Vec<Capability> {
        vec![Capability::AUTH_CONTEXT_RESOLVED, Capability::SESSION_REGISTRY]
    }
    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        vec![Arc::new(BudgetMiddleware {
            config: self.config.clone(),
            registry: self.registry.clone(),
        })]
    }
}

struct BudgetMiddleware {
    config: BudgetConfig,
    registry: SessionRegistry,
}

#[async_trait]
impl Middleware for BudgetMiddleware {
    fn name(&self) -> &'static str { "budget" }
    fn stage(&self) -> Stage { Stage::PreDispatchPolicy }
    fn surface(&self) -> Surface { Surface::Action }
    fn category(&self) -> Category { Category::Policy }
    fn reads(&self) -> &'static [SourceKind] {
        &[SourceKind::Identity, SourceKind::Workspace]
    }

    async fn run(&self, ctx: &ActionContext) -> anyhow::Result<Vec<Action>> {
        let identity = ctx.identity.as_ref().expect("identity declared");
        let _workspace = ctx.workspace.as_ref().expect("workspace declared");

        // Threshold lookup — no entry means "no budget enforcement for this Tenant."
        let Some(threshold) = self.config.tenants.get(&identity.tenant).copied() else {
            return Ok(vec![]);
        };

        // Cumulative cost — spike: read from a tag the test seeds. Real impl:
        // query a per-Tenant cost rollup store.
        let cumulative_cost: f64 = ctx
            .tags
            .get(&TagKey::new("cumulative-cost-usd"))
            .and_then(|v| v.as_str().parse::<f64>().ok())
            .unwrap_or(0.0);

        if cumulative_cost < threshold {
            return Ok(vec![]); // under budget; pass through silently
        }

        // OVER BUDGET — fan out N CancelSession Imperatives, one per active
        // Session. Spike: cancel all Active sessions (no per-Workspace index
        // in the spike's SessionRegistry; the real impl would filter by the
        // current call's Workspace).
        let victims = self.registry.active_sessions().await;

        let mut actions = Vec::with_capacity(victims.len() + 1);
        let reason = Reason::new(format!(
            "tenant {} exceeded daily budget ${:.2} (cumulative ${:.2})",
            identity.tenant.0, threshold, cumulative_cost
        ));

        for session_id in &victims {
            // Open imperative effect (F33): the cancel carries the registry + target
            // and performs itself — reused from the cross-session plugin.
            let effect = CancelSessionEffect::new(
                self.registry.clone(),
                session_id.clone(),
                reason.clone(),
            );
            actions.push(Action {
                kind: ActionKind::Imperative(ImperativeAction::Custom(std::sync::Arc::new(effect))),
                delegation_source: DelegationSource::gateway_default("budget.over-threshold"),
                middleware: "budget",
            });
        }

        // Short-circuit *this* call too — it's the call that tripped the budget.
        actions.push(Action {
            kind: ActionKind::Reactive(ReactiveAction::Reject {
                status: StatusCode(402), // Payment Required
                reason,
            }),
            delegation_source: DelegationSource::gateway_default("budget.over-threshold"),
            middleware: "budget",
        });

        Ok(actions)
    }
}

impl SessionRegistry {
    /// All currently-Active sessions. Spike: O(N) scan (no Workspace index).
    /// Real impl would maintain a `(WorkspaceId → Vec<SessionId>)` secondary
    /// index for budget-scoped fanout.
    pub async fn active_sessions(&self) -> Vec<SessionId> {
        let inner = self.snapshot().await;
        inner
            .into_iter()
            .filter(|(_, state)| *state == SessionLifecycle::Active)
            .map(|(id, _)| id)
            .collect()
    }
}

/// Self-registration (FINDING F18): owns its config parse + service wiring.
pub fn register(r: &mut crate::layers::LayerRegistry) {
    r.register("budget", |deps| {
        let config: BudgetConfig = deps.plugin_config("budget")?.unwrap_or_default();
        let registry = deps.services.require::<SessionRegistry>()?;
        Ok(std::sync::Arc::new(BudgetLayer::new(config, (*registry).clone())) as std::sync::Arc<dyn crate::core::runtime::layer::Layer>)
    });
}

// Link-time self-registration (FINDING F18): no central list names this layer.
inventory::submit! { crate::layers::LayerRegistrar(register) }
