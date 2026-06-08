//! MCP — the `mcp` plugin (Chapter 13): resolve a tool call into a first-class `Target`.
//!
//! The architecture test: can the SAME engine govern non-LLM traffic without LLM-specific
//! branches in the core? This plugin is the ingress half — for a **ToolCall** route (an
//! `McpServer` provider) it parses the MCP invocation and sets `ctx.target = Target::McpTool`
//! + a canonical `UnifiedCall` carrying the `ToolInvocation`. From there everything is generic:
//!   * `authorize` builds an `AuthzTarget::McpTool` and runs args-level CEL through the ONE engine;
//!   * rate-limit / audit read `ctx.target.key()` (`mcp:github:create_issue`) — NO variant branch;
//!   * dispatch rides the SAME `Forward` terminal + `Forwarder` seam (an MCP client is just another
//!     transport — in tests a mock upstream returns the tool result), so the core gains NOTHING.
//!
//! Mock JSON-RPC: protocol fidelity is not the point. An `INGRESS`-stage middleware (after
//! `resolve`, which it `requires` for `UPSTREAM_RESOLVED`). LLM traffic → no-op.

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;

use crate::core::runtime::action::{Action, ActionKind, ContextUpdate, ReactiveAction};
use crate::core::runtime::capability::Capability;
use crate::core::runtime::context::ActionContext;
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;
use crate::domain::names::{Reason, StatusCode, ToolName};
use crate::domain::targets::{Target, TrafficKind, UpstreamId};
use crate::domain::unified::{CallKind, ToolArguments, ToolInvocation, UnifiedCall};

struct McpMiddleware;

#[async_trait]
impl Middleware for McpMiddleware {
    fn name(&self) -> &'static str {
        "mcp"
    }
    fn stage(&self) -> Stage {
        Stage::INGRESS // resolve the tool target right after `resolve` resolved the server
    }
    fn requires(&self) -> Vec<Capability> {
        vec![Capability::UPSTREAM_RESOLVED] // needs the resolved server + its traffic kind
    }
    fn surface(&self) -> Surface {
        Surface::Action // a malformed tool call can't be dispatched — it rejects
    }
    fn category(&self) -> Category {
        Category::Enrichment
    }

    async fn run(&self, ctx: &ActionContext) -> Result<Vec<Action>> {
        let Some(upstream) = ctx.upstream.as_ref() else { return Ok(vec![]) };
        // Only tool-call traffic is ours; an LLM call flows past untouched.
        if upstream.traffic_kind != TrafficKind::ToolCall {
            return Ok(vec![]);
        }
        let Some(request) = ctx.request.as_ref() else { return Ok(vec![]) };

        // Parse the MCP `tools/call` invocation: `params.name` + `params.arguments`. A body that
        // isn't a valid tool call is a client error — reject with 400 (never dispatched).
        let parsed: serde_json::Value = match serde_json::from_slice(&request.body.0) {
            Ok(v) => v,
            Err(_) => return Ok(vec![reject(ctx, "malformed MCP tool call (not JSON)")]),
        };
        let Some(tool) = parsed.get("params").and_then(|p| p.get("name")).and_then(|n| n.as_str())
        else {
            return Ok(vec![reject(ctx, "MCP tool call missing params.name")]);
        };
        let args = parsed
            .get("params")
            .and_then(|p| p.get("arguments"))
            .cloned()
            .map(ToolArguments)
            .unwrap_or_else(ToolArguments::empty);

        // Set the first-class Target (→ generic `target.key()` for rate-limit/audit) AND the
        // canonical call (→ the tool + args authz reads). Both ride EXISTING context seams.
        let unified = UnifiedCall {
            kind: CallKind::ToolCall,
            model: None,
            messages: vec![],
            tool: Some(ToolInvocation { name: tool.to_string(), arguments: args }),
            max_tokens: None,
            tools: vec![],
            response_format: None,
        };
        let mk = |kind| Action::gateway(kind, "mcp");
        Ok(vec![
            mk(ActionKind::Context(ContextUpdate::Target(Target::McpTool {
                upstream: UpstreamId(upstream.provider.0.clone()),
                tool: ToolName::new(tool),
            }))),
            mk(ActionKind::Context(ContextUpdate::UnifiedCall(unified))),
        ])
    }
}

fn reject(_ctx: &ActionContext, why: &str) -> Action {
    Action::gateway(ActionKind::Reactive(ReactiveAction::Reject {
            status: StatusCode(400),
            reason: Reason::new(why),
        }), "mcp")
}

/// Self-registration (F18). Stateless — the tool set lives on the `McpServer` provider; this
/// plugin just shapes a tool call into the governed target. Presence-enabled by `[plugins.mcp]`.
pub fn register(r: &mut crate::plugins::PluginRegistry) {
    r.register(
        "mcp",
        |_deps| Ok(crate::plugins::PluginParts::middleware(Arc::new(McpMiddleware))),
        |_cfg| String::new(),
    );
}

inventory::submit! { crate::plugins::PluginRegistrar(register) }
