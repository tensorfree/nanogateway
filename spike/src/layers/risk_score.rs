//! Risk Score — a DEMO plugin proving FINDING F20: two plugins share a
//! **non-canonical, typed** value across the middleware path, with ZERO core
//! edits. `RiskScore` is not a gateway domain primitive (unlike Usage / Identity
//! / Latency) — it's plugin-specific state, so it rides in the open `Extensions`
//! map rather than a core `ActionContext` field.
//!
//! This is the *producer*. It computes a score and puts it in the map. It
//! `provides` a Capability so (a) the DAG orders it before any consumer and
//! (b) enabling a consumer without it is a config error caught at boot — see
//! `risk_gate.rs` and the integration test.

use std::sync::Arc;

use async_trait::async_trait;

use crate::domain::names::TagKey;
use crate::core::runtime::action::{Action, ActionKind, ContextUpdate, DelegationSource};
use crate::core::runtime::context::{ActionContext, ContextValue, SourceKind};
use crate::core::runtime::layer::{Capability, Layer};
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;

/// The Capability this plugin provides — defined HERE, with its provider
/// (FINDING F21), not on the core `Capability` type in `layer.rs`.
pub const RISK_SCORED: Capability = Capability("risk-scored");

/// A non-canonical, plugin-specific value shared via the typed Extensions map.
/// Owned by this plugin; the core never names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RiskScore(pub u8);

impl ContextValue for RiskScore {
    fn kind(&self) -> &'static str {
        "risk-score"
    }
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({ "score": self.0 })
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

pub struct RiskScoreLayer;

impl Layer for RiskScoreLayer {
    fn name(&self) -> &'static str {
        "risk-score"
    }
    fn provides(&self) -> Vec<Capability> {
        vec![RISK_SCORED]
    }
    fn requires(&self) -> Vec<Capability> {
        vec![]
    }
    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        vec![Arc::new(RiskScoreMiddleware)]
    }
}

struct RiskScoreMiddleware;

#[async_trait]
impl Middleware for RiskScoreMiddleware {
    fn name(&self) -> &'static str {
        "risk-score"
    }
    fn stage(&self) -> Stage {
        Stage::AuthResolve
    }
    fn surface(&self) -> Surface {
        Surface::Action
    }
    fn category(&self) -> Category { Category::Enrichment }
    fn reads(&self) -> &'static [SourceKind] {
        &[SourceKind::Tags]
    }

    async fn run(&self, ctx: &ActionContext) -> anyhow::Result<Vec<Action>> {
        // Toy scoring: a `risk-signal` tag maps to a score. Real impl would use
        // IP reputation, identity history, request shape, etc.
        let score = match ctx.tags.get(&TagKey::new("risk-signal")).map(|v| v.as_str()) {
            Some("high") => 90,
            Some("medium") => 50,
            _ => 0,
        };
        Ok(vec![Action {
            kind: ActionKind::Context(ContextUpdate::Extension(Arc::new(RiskScore(score)))),
            delegation_source: DelegationSource::gateway_default("risk-score.compute"),
            middleware: "risk-score",
        }])
    }
}

pub fn register(r: &mut crate::layers::LayerRegistry) {
    r.register("risk-score", |_deps| {
        Ok(std::sync::Arc::new(RiskScoreLayer) as std::sync::Arc<dyn crate::core::runtime::layer::Layer>)
    });
}

// Link-time self-registration (FINDING F18): no central list names this layer.
inventory::submit! { crate::layers::LayerRegistrar(register) }
