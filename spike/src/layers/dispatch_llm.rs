//! Dispatch LLM Layer — streaming Wire Format.
//!
//! Per behavior.md Stage 8 (dispatch) for LLM-call traffic: sends the call
//! downstream and streams back SSE deltas at Stage 9 (response-stream).
//!
//! Per the user's request: *"some stream vs request/response wire format"*.
//! This Layer demonstrates the streaming case (compare `dispatch_mcp.rs` for
//! request/response).

use std::sync::Arc;

use async_trait::async_trait;

use crate::domain::targets::Target;
use crate::domain::unified::{Delta, UnifiedResponse};
use crate::core::runtime::action::{Action, ActionKind, ContextUpdate, DelegationSource};
use crate::core::runtime::context::{ActionContext, SourceKind};
use crate::core::runtime::layer::{Capability, Layer, RouteContext};
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;
use crate::wire::llm_stream;

pub struct DispatchLlmLayer;

impl Layer for DispatchLlmLayer {
    fn name(&self) -> &'static str { "dispatch-llm" }
    fn provides(&self) -> Vec<Capability> { vec![] }
    fn requires(&self) -> Vec<Capability> {
        vec![
            Capability::DISPATCH_TARGET_RESOLVED,
            Capability::UNIFIED_CALL_READY,
        ]
    }
    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        vec![Arc::new(DispatchLlmMiddleware)]
    }
    fn applies_to_route(&self, route: &RouteContext<'_>) -> bool {
        // Dispatch applies to all LLM-call routes. It knows NOTHING about VCR
        // or caching (F15/F16): if a cache/replay plugin already produced a
        // response at PreDispatch, the Pipeline skips the whole Dispatch Stage
        // generically. No `vcr_mode` check here.
        route.traffic_kind == crate::domain::targets::TrafficKind::LlmCall
    }
}

struct DispatchLlmMiddleware;

#[async_trait]
impl Middleware for DispatchLlmMiddleware {
    fn name(&self) -> &'static str { "dispatch-llm" }
    fn stage(&self) -> Stage { Stage::Dispatch }
    fn surface(&self) -> Surface { Surface::Action }
    fn category(&self) -> Category { Category::Dispatch }
    fn reads(&self) -> &'static [SourceKind] {
        &[SourceKind::Target, SourceKind::DispatchTarget, SourceKind::UnifiedCall]
    }

    async fn run(&self, ctx: &ActionContext) -> anyhow::Result<Vec<Action>> {
        // No `if (not applicable) skip` check. Per behavior.md → "Pipeline
        // composition is per-call resolved": this Middleware is in the chain
        // *only* for routes where `applies_to_route` returned true (llm-call
        // traffic). If we got here, the call is an LLM call by construction.
        // Assert the invariant; panic indicates a Composer bug, not a runtime case.
        debug_assert!(matches!(ctx.target, Some(Target::Llm { .. })));

        let deltas: Vec<Delta> = llm_stream::mock_stream(ctx.unified_call.as_ref().unwrap());
        let response = UnifiedResponse::Stream(deltas);

        Ok(vec![Action {
            kind: ActionKind::Context(ContextUpdate::UnifiedResponse(response)),
            delegation_source: DelegationSource::gateway_default("dispatch-llm.send"),
            middleware: "dispatch-llm",
        }])
    }
}

/// Self-registration (FINDING F18): this plugin owns its own construction; the
/// core never names it. Listed once in `layers::registry()`.
pub fn register(r: &mut crate::layers::LayerRegistry) {
    r.register("dispatch-llm", |_deps| {
        Ok(std::sync::Arc::new(DispatchLlmLayer) as std::sync::Arc<dyn crate::core::runtime::layer::Layer>)
    });
}

// Link-time self-registration (FINDING F18): no central list names this layer.
inventory::submit! { crate::layers::LayerRegistrar(register) }
