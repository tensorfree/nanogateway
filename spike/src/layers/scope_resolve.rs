//! Scope Resolve Layer — establishes Tenant + Workspace context.
//!
//! Per behavior.md → Stage 2 (scope-resolve): once the Identity is known, the
//! Workspace memberships + Tenant context populate. This is also where the
//! per-call composition would be *refined* (composition is frozen after).

use std::sync::Arc;

use async_trait::async_trait;

use crate::core::runtime::action::Action;
use crate::core::runtime::context::{ActionContext, SourceKind};
use crate::core::runtime::layer::{Capability, Layer};
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;

pub struct ScopeResolveLayer;

impl Layer for ScopeResolveLayer {
    fn name(&self) -> &'static str { "scope-resolve" }
    fn provides(&self) -> Vec<Capability> {
        // In the spike, fixtures pre-populate the inbound Target alongside
        // the scope context. In real code an `Ingress` Layer would provide
        // `target-resolved` after parsing the inbound Wire Format.
        vec![Capability::SCOPE_RESOLVED, Capability::TARGET_RESOLVED]
    }
    fn requires(&self) -> Vec<Capability> { vec![Capability::AUTH_CONTEXT_RESOLVED] }
    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        vec![Arc::new(ScopeResolveMiddleware)]
    }
}

struct ScopeResolveMiddleware;

#[async_trait]
impl Middleware for ScopeResolveMiddleware {
    fn name(&self) -> &'static str { "scope-resolve" }
    fn stage(&self) -> Stage { Stage::ScopeResolve }
    fn surface(&self) -> Surface { Surface::Action }
    fn category(&self) -> Category { Category::Enrichment }
    fn reads(&self) -> &'static [SourceKind] { &[SourceKind::Identity] }

    async fn run(&self, _ctx: &ActionContext) -> anyhow::Result<Vec<Action>> {
        // Spike: assumes Tenant + Workspace pre-populated by the scenario
        // fixture. Real impl would resolve from IdP claims + customer config.
        Ok(vec![])
    }
}

/// Self-registration (FINDING F18): this plugin owns its own construction; the
/// core never names it. Listed once in `layers::registry()`.
pub fn register(r: &mut crate::layers::LayerRegistry) {
    r.register("scope-resolve", |_deps| {
        Ok(std::sync::Arc::new(ScopeResolveLayer) as std::sync::Arc<dyn crate::core::runtime::layer::Layer>)
    });
}

// Link-time self-registration (FINDING F18): no central list names this layer.
inventory::submit! { crate::layers::LayerRegistrar(register) }
