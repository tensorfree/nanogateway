//! Dispatch MCP Layer — request/response Wire Format.
//!
//! Per behavior.md → "MCP support is a Layer, not a parallel runtime":
//! MCP tool calls flow through the *same* Stage sequence as LLM calls. The
//! dispatch Middleware here invokes the upstream MCP server with single-shot
//! request/response semantics; the cross-cutting Middlewares (auth, rate-limit,
//! audit) are unchanged. Same `ActionContext`, same Pipeline shape, different
//! composition at the dispatch Stage.

use std::sync::Arc;

use async_trait::async_trait;

use crate::domain::targets::Target;
use crate::domain::unified::{SingleResponse, UnifiedResponse};
use crate::core::runtime::action::{Action, ActionKind, ContextUpdate, DelegationSource};
use crate::core::runtime::context::{ActionContext, SourceKind};
use crate::core::runtime::layer::{Capability, Layer, RouteContext};
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;
use crate::wire::mcp_tool;

pub struct DispatchMcpLayer;

impl Layer for DispatchMcpLayer {
    fn name(&self) -> &'static str { "dispatch-mcp" }
    fn provides(&self) -> Vec<Capability> { vec![] }
    fn requires(&self) -> Vec<Capability> {
        vec![Capability::TARGET_RESOLVED, Capability::UNIFIED_CALL_READY]
    }
    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        vec![Arc::new(DispatchMcpMiddleware)]
    }
    fn applies_to_route(&self, route: &RouteContext<'_>) -> bool {
        // Knows nothing about VCR/cache (F15) — see dispatch_llm.
        route.traffic_kind == crate::domain::targets::TrafficKind::ToolCall
    }
}

struct DispatchMcpMiddleware;

#[async_trait]
impl Middleware for DispatchMcpMiddleware {
    fn name(&self) -> &'static str { "dispatch-mcp" }
    fn stage(&self) -> Stage { Stage::Dispatch }
    fn surface(&self) -> Surface { Surface::Action }
    fn category(&self) -> Category { Category::Dispatch }
    fn reads(&self) -> &'static [SourceKind] {
        &[SourceKind::Target, SourceKind::UnifiedCall]
    }

    async fn run(&self, ctx: &ActionContext) -> anyhow::Result<Vec<Action>> {
        // No `if (not applicable) skip` check — per-call composition guarantees
        // we only run here when traffic shape is tool-call. See dispatch_llm
        // for the architectural rationale.
        debug_assert!(matches!(ctx.target, Some(Target::McpTool { .. })));

        let result: SingleResponse = mcp_tool::mock_invoke(ctx.unified_call.as_ref().unwrap());

        Ok(vec![Action {
            kind: ActionKind::Context(ContextUpdate::UnifiedResponse(UnifiedResponse::Single(
                result,
            ))),
            delegation_source: DelegationSource::gateway_default("dispatch-mcp.invoke"),
            middleware: "dispatch-mcp",
        }])
    }
}

/// Self-registration (FINDING F18): this plugin owns its own construction; the
/// core never names it. Listed once in `layers::registry()`.
pub fn register(r: &mut crate::layers::LayerRegistry) {
    r.register("dispatch-mcp", |_deps| {
        Ok(std::sync::Arc::new(DispatchMcpLayer) as std::sync::Arc<dyn crate::core::runtime::layer::Layer>)
    });
}

// Link-time self-registration (FINDING F18): no central list names this layer.
inventory::submit! { crate::layers::LayerRegistrar(register) }
