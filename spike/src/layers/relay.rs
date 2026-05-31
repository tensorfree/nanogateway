//! Relay — the passthrough **dispatch** plugin.
//!
//! Chapter 1's whole gateway is the real engine running `resolve` + `relay`.
//! `relay` is a `func(ctx) -> Action`: read the `Upstream` that the ingress
//! `resolve` plugin put in `ctx.upstream`, and emit the terminal `Forward` — or
//! `Reject` if nothing resolved. It does NOT resolve the route itself: resolution
//! lives in `resolve`, dispatch lives here. The dependency is explicit — `relay`
//! requires the `UPSTREAM_RESOLVED` Capability, so the DAG won't let it run
//! without an ingress resolver. No parsing, no body — a faithful relay.
//!
//! Later chapters ADD plugins between resolve and dispatch; this one never changes.

use std::sync::Arc;

use async_trait::async_trait;

use crate::core::runtime::action::{Action, ActionKind, DelegationSource, ReactiveAction};
use crate::core::runtime::context::{ActionContext, SourceKind};
use crate::core::runtime::layer::{Capability, Layer};
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;
use crate::domain::names::{Reason, StatusCode};

pub struct RelayLayer;

impl Layer for RelayLayer {
    fn name(&self) -> &'static str {
        "relay"
    }
    fn provides(&self) -> Vec<Capability> {
        vec![]
    }
    fn requires(&self) -> Vec<Capability> {
        // Dispatch needs the ingress resolution — DAG-enforced (fail fast if a
        // dispatch plugin is enabled without `resolve`).
        vec![Capability::UPSTREAM_RESOLVED]
    }
    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        vec![Arc::new(RelayMiddleware)]
    }
}

struct RelayMiddleware;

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
        let action = match ctx.upstream.clone() {
            Some(upstream) => ReactiveAction::Forward { upstream },
            None => ReactiveAction::Reject {
                status: StatusCode(404),
                reason: Reason::new(format!("no upstream resolved for {}", ctx.route)),
            },
        };
        Ok(vec![Action {
            kind: ActionKind::Reactive(action),
            delegation_source: DelegationSource::gateway_default("relay"),
            middleware: "relay",
        }])
    }
}

/// Self-registration (F18): `relay` is pure dispatch — it reads the resolved
/// `Upstream` from context (put there by `resolve`), so it needs no services.
pub fn register(r: &mut crate::layers::LayerRegistry) {
    r.register("relay", |_deps| Ok(Arc::new(RelayLayer) as Arc<dyn Layer>));
}

inventory::submit! { crate::layers::LayerRegistrar(register) }
