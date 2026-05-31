//! Resolve — the ingress plugin: *what is this call for?*
//!
//! It's the chain's FIRST step. From the route it resolves the `Upstream`
//! (provider + host + SDK path) and emits `Resolve { upstream, model }` — the
//! head of the decision trace. `relay` (Dispatch) consumes the result from
//! `ctx.upstream`, so resolution lives in exactly ONE place: `resolve` decides
//! *where*, `relay` just dials. The dependency is explicit — `relay` requires the
//! `UPSTREAM_RESOLVED` Capability `resolve` provides, so the DAG fails fast if a
//! dispatch plugin is ever enabled without an ingress resolver.
//!
//! `model` is `None` here: a byte-blind passthrough never parses the body. A later
//! chapter's wire-format parse fills it in — same action, richer head.

use std::sync::Arc;

use async_trait::async_trait;

use crate::core::runtime::action::{Action, ActionKind, DelegationSource, ReactiveAction};
use crate::core::runtime::context::ActionContext;
use crate::core::runtime::layer::{Capability, Layer};
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;
use crate::providers::ProviderResolver;

pub struct ResolveLayer {
    resolver: Arc<ProviderResolver>,
}

impl Layer for ResolveLayer {
    fn name(&self) -> &'static str {
        "resolve"
    }
    fn provides(&self) -> Vec<Capability> {
        vec![Capability::UPSTREAM_RESOLVED]
    }
    fn requires(&self) -> Vec<Capability> {
        vec![]
    }
    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        vec![Arc::new(ResolveMiddleware { resolver: self.resolver.clone() })]
    }
}

struct ResolveMiddleware {
    resolver: Arc<ProviderResolver>,
}

#[async_trait]
impl Middleware for ResolveMiddleware {
    fn name(&self) -> &'static str {
        "resolve"
    }
    fn stage(&self) -> Stage {
        Stage::Ingress
    }
    fn surface(&self) -> Surface {
        Surface::Action
    }
    fn category(&self) -> Category {
        Category::Enrichment
    }

    async fn run(&self, ctx: &ActionContext) -> anyhow::Result<Vec<Action>> {
        // Resolve the upstream from the route. (A bad route is already a 404 before
        // the chain runs; if resolution still misses, `relay` rejects.)
        let Some(upstream) = self.resolver.resolve(&ctx.route) else { return Ok(vec![]) };
        Ok(vec![Action {
            kind: ActionKind::Reactive(ReactiveAction::Resolve { upstream, model: None }),
            delegation_source: DelegationSource::gateway_default("resolve"),
            middleware: "resolve",
        }])
    }
}

/// Self-registration (F18): reads the `ProviderResolver` the gateway injected, so
/// route→upstream is config-derived data, not core logic.
pub fn register(r: &mut crate::layers::LayerRegistry) {
    r.register("resolve", |deps| {
        let resolver = deps.services.require::<ProviderResolver>()?;
        Ok(Arc::new(ResolveLayer { resolver }) as Arc<dyn Layer>)
    });
}

inventory::submit! { crate::layers::LayerRegistrar(register) }
