//! Relay — the passthrough dispatch plugin.
//!
//! Chapter 1's whole gateway is the real engine running *this one plugin*. It's
//! a `func(ctx) -> Action`: read the route, look up the upstream (via the
//! injected `ProviderResolver`), and emit the terminal `Forward` — or `Reject`
//! if nothing serves the path. No parsing, no body — a faithful relay.
//!
//! Later chapters ADD plugins to the chain; this one never changes.

use std::sync::Arc;

use async_trait::async_trait;

use crate::core::runtime::action::{Action, ActionKind, DelegationSource, ReactiveAction};
use crate::core::runtime::context::{ActionContext, SourceKind};
use crate::core::runtime::layer::{Capability, Layer};
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;
use crate::domain::names::{Reason, StatusCode};
use crate::providers::ProviderResolver;

pub struct RelayLayer {
    resolver: Arc<ProviderResolver>,
}

impl Layer for RelayLayer {
    fn name(&self) -> &'static str {
        "relay"
    }
    fn provides(&self) -> Vec<Capability> {
        vec![]
    }
    fn requires(&self) -> Vec<Capability> {
        vec![]
    }
    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        vec![Arc::new(RelayMiddleware { resolver: self.resolver.clone() })]
    }
}

struct RelayMiddleware {
    resolver: Arc<ProviderResolver>,
}

#[async_trait]
impl Middleware for RelayMiddleware {
    fn name(&self) -> &'static str {
        "relay"
    }
    fn stage(&self) -> Stage {
        Stage::Dispatch
    }
    fn surface(&self) -> Surface {
        Surface::Action
    }
    fn category(&self) -> Category {
        Category::Dispatch
    }
    fn reads(&self) -> &'static [SourceKind] {
        &[]
    }

    async fn run(&self, ctx: &ActionContext) -> anyhow::Result<Vec<Action>> {
        let action = match self.resolver.resolve(&ctx.route) {
            Some(upstream) => ReactiveAction::Forward { upstream },
            None => ReactiveAction::Reject {
                status: StatusCode(404),
                reason: Reason::new(format!("no provider serves {}", ctx.route)),
            },
        };
        Ok(vec![Action {
            kind: ActionKind::Reactive(action),
            delegation_source: DelegationSource::gateway_default("relay"),
            middleware: "relay",
        }])
    }
}

/// Self-registration (F18): reads the `ProviderResolver` service the gateway
/// inserted, so route→upstream is config-derived data, not core logic.
pub fn register(r: &mut crate::layers::LayerRegistry) {
    r.register("relay", |deps| {
        let resolver = deps.services.require::<ProviderResolver>()?;
        Ok(Arc::new(RelayLayer { resolver }) as Arc<dyn crate::core::runtime::layer::Layer>)
    });
}

inventory::submit! { crate::layers::LayerRegistrar(register) }
