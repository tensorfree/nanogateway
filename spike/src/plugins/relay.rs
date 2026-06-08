//! Relay — the passthrough **effect** plugin.
//!
//! Chapter 1's whole gateway is the real engine running `resolve` + `relay`.
//! `relay` is a `func(ctx) -> Action`: read the `Upstream` that the ingress
//! `resolve` plugin put in `ctx.upstream`, and emit the terminal `Forward` — or
//! `Reject` if nothing resolved. It does NOT resolve the route itself: resolution
//! lives in `resolve`, effect lives here. The dependency is explicit — `relay`
//! requires the `UPSTREAM_RESOLVED` Capability, so the DAG won't let it run
//! without an ingress resolver. No parsing, no body — a faithful relay.
//!
//! Later chapters ADD plugins between resolve and effect; this one never changes.

use std::sync::Arc;

use async_trait::async_trait;

use crate::core::runtime::action::{Action, ActionKind, ReactiveAction};
use crate::core::runtime::context::{ActionContext, SourceKind};
use crate::core::runtime::capability::Capability;
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;
use crate::domain::names::{Reason, StatusCode};

struct RelayMiddleware;

#[async_trait]
impl Middleware for RelayMiddleware {
    fn name(&self) -> &'static str {
        "relay"
    }
    fn stage(&self) -> Stage {
        Stage::EFFECT
    }
    fn requires(&self) -> Vec<Capability> {
        // Effect needs the ingress resolution — DAG-enforced (fail fast if a
        // effect plugin runs without `resolve`).
        vec![Capability::UPSTREAM_RESOLVED]
    }
    fn surface(&self) -> Surface {
        Surface::Action
    }
    fn category(&self) -> Category {
        Category::Effect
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
        Ok(vec![Action::gateway(ActionKind::Reactive(action), "relay")])
    }
}

/// Self-registration (F18): `relay` is pure effect — it reads the resolved
/// `Upstream` from context (put there by `resolve`), so it needs no services.
pub fn register(r: &mut crate::plugins::PluginRegistry) {
    r.register(
        "relay",
        |_deps| Ok(crate::plugins::PluginParts::middleware(Arc::new(RelayMiddleware))),
        // `relay` reads no config — it reads the resolved `Upstream` from context.
        // A constant fingerprint means it's NEVER rebuilt on reload.
        |_cfg| String::new(),
    );
}

inventory::submit! { crate::plugins::PluginRegistrar(register) }
