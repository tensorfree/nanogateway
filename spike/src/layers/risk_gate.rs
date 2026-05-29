//! Risk Gate — the DEMO *consumer* for FINDING F20. It reads the non-canonical
//! `RiskScore` that `risk-score` put in the typed `Extensions` map (fetched by
//! type — the core mediates nothing) and denies the call above a threshold.
//!
//! It `requires` the `risk-scored` Capability, so the existing config check
//! does double duty as **dependency validation**: enabling `risk-gate` without
//! `risk-score` fails fast at boot — "requires capability 'risk-scored' but no
//! layer provides it." (See the integration test.)

use std::sync::Arc;

use async_trait::async_trait;

use crate::domain::names::{Reason, StatusCode};
use crate::layers::risk_score::{RiskScore, RISK_SCORED};
use crate::core::runtime::action::{Action, ActionKind, DelegationSource, ReactiveAction};
use crate::core::runtime::context::{ActionContext, SourceKind};
use crate::core::runtime::layer::{Capability, Layer};
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;

const THRESHOLD: u8 = 50;

pub struct RiskGateLayer;

impl Layer for RiskGateLayer {
    fn name(&self) -> &'static str {
        "risk-gate"
    }
    fn provides(&self) -> Vec<Capability> {
        vec![]
    }
    fn requires(&self) -> Vec<Capability> {
        // Depends on the producer's Capability — validated at boot.
        vec![RISK_SCORED]
    }
    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        vec![Arc::new(RiskGateMiddleware)]
    }
}

struct RiskGateMiddleware;

#[async_trait]
impl Middleware for RiskGateMiddleware {
    fn name(&self) -> &'static str {
        "risk-gate"
    }
    fn stage(&self) -> Stage {
        Stage::PreDispatchPolicy
    }
    fn surface(&self) -> Surface {
        Surface::Action
    }
    fn category(&self) -> Category { Category::Policy }
    fn reads(&self) -> &'static [SourceKind] {
        &[]
    }

    async fn run(&self, ctx: &ActionContext) -> anyhow::Result<Vec<Action>> {
        // Read the non-canonical value by type from the open map. The DAG
        // guarantees risk-score ran first; absence here would be a config bug,
        // but we degrade safely to 0 rather than panic.
        let score = ctx.extensions.get::<RiskScore>().map(|s| s.0).unwrap_or(0);
        if score > THRESHOLD {
            return Ok(vec![Action {
                kind: ActionKind::Reactive(ReactiveAction::Reject {
                    status: StatusCode(403),
                    reason: Reason::new(format!("risk score {} exceeds threshold {}", score, THRESHOLD)),
                }),
                delegation_source: DelegationSource::gateway_default("risk-gate.deny"),
                middleware: "risk-gate",
            }]);
        }
        Ok(vec![])
    }
}

pub fn register(r: &mut crate::layers::LayerRegistry) {
    r.register("risk-gate", |_deps| {
        Ok(std::sync::Arc::new(RiskGateLayer) as std::sync::Arc<dyn crate::core::runtime::layer::Layer>)
    });
}

// Link-time self-registration (FINDING F18): no central list names this layer.
inventory::submit! { crate::layers::LayerRegistrar(register) }
