//! Routing Layer — picks a Deployment for the call (Choice Policy).
//!
//! Per behavior.md Stage 6 (routing): a Choice Policy picks a `DispatchTarget`
//! (Model Deployment). Spike: trivial — if `Target::Llm`, pick the deployment
//! from `target.deployment`. Real impl would consult Workspace + Data Boundary
//! + Deployment.health + fallback ordering.

use std::sync::Arc;

use async_trait::async_trait;

use crate::domain::targets::Target;
use crate::core::runtime::action::{Action, ActionKind, ContextUpdate, DelegationSource};
use crate::core::runtime::context::{ActionContext, SourceKind};
use crate::core::runtime::layer::{Capability, Layer, RouteContext};
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;

pub struct RoutingLayer;

impl Layer for RoutingLayer {
    fn name(&self) -> &'static str { "routing" }
    fn provides(&self) -> Vec<Capability> { vec![Capability::DISPATCH_TARGET_RESOLVED] }
    fn requires(&self) -> Vec<Capability> { vec![Capability::TARGET_RESOLVED] }
    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        vec![Arc::new(RoutingMiddleware)]
    }
    fn applies_to_route(&self, route: &RouteContext<'_>) -> bool {
        // Routing picks a Deployment — applies only to LLM traffic. MCP
        // dispatch goes direct to upstream without a routing decision.
        route.traffic_kind == crate::domain::targets::TrafficKind::LlmCall
    }
}

struct RoutingMiddleware;

#[async_trait]
impl Middleware for RoutingMiddleware {
    fn name(&self) -> &'static str { "routing" }
    fn stage(&self) -> Stage { Stage::Routing }
    fn surface(&self) -> Surface { Surface::Action }
    fn category(&self) -> Category { Category::Transform }
    fn reads(&self) -> &'static [SourceKind] { &[SourceKind::Target] }

    async fn run(&self, ctx: &ActionContext) -> anyhow::Result<Vec<Action>> {
        let target = ctx.target.as_ref().unwrap();
        match target {
            Target::Llm { deployment } => Ok(vec![Action {
                kind: ActionKind::Context(ContextUpdate::DispatchTarget(deployment.clone())),
                delegation_source: DelegationSource::gateway_default("routing.direct"),
                middleware: "routing",
            }]),
            // MCP traffic skips the routing Stage; dispatch is direct to upstream.
            Target::McpTool { .. } => Ok(vec![]),
        }
    }
}

/// Self-registration (FINDING F18): this plugin owns its own construction; the
/// core never names it. Listed once in `layers::registry()`.
pub fn register(r: &mut crate::layers::LayerRegistry) {
    r.register("routing", |_deps| {
        Ok(std::sync::Arc::new(RoutingLayer) as std::sync::Arc<dyn crate::core::runtime::layer::Layer>)
    });
}

// Link-time self-registration (FINDING F18): no central list names this layer.
inventory::submit! { crate::layers::LayerRegistrar(register) }
