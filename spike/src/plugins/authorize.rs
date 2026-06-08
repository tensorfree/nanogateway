//! Authorization (data plane) — the thin proxy-side enforcer.
//!
//! This middleware is *not* the policy; the policy is the shared
//! [`AuthzEngine`](crate::auth::AuthzEngine) (built from top-level `[authz]`, shared
//! with the management-route guards). The middleware's only job is to apply that one
//! engine to the **proxy** call: build an `Llm` target from the resolved provider +
//! requested model, call `engine.decide(...)`, and turn a `Deny` into a `Reject`.
//! The *same* engine, the *same* CEL, the *same* `(identity, target, request)` — the
//! control plane just hands it a `Management` target instead.
//!
//! It REQUIRES `auth-context-resolved` (the keystone: you can't authorize without an
//! authenticator), runs at `PreEffectPolicy`, and is enabled by the presence of an
//! Llm authz rule (see `ConfigSnapshot::active_plugins`).

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;

use crate::auth::{AuthzEngine, AuthzTarget, Decision, RequestFacts};
use crate::core::runtime::action::{Action, ActionKind, ReactiveAction};
use crate::core::runtime::capability::Capability;
use crate::core::runtime::context::ActionContext;
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;
use crate::domain::names::Reason;

struct AuthorizeMiddleware {
    engine: Arc<AuthzEngine>,
}

#[async_trait]
impl Middleware for AuthorizeMiddleware {
    fn name(&self) -> &'static str {
        "authorize"
    }
    fn stage(&self) -> Stage {
        Stage::PRE_EFFECT_POLICY
    }
    fn requires(&self) -> Vec<Capability> {
        // Keystone: authentication must run first (and exist) — else the build fails.
        vec![Capability::AUTH_CONTEXT_RESOLVED]
    }
    fn surface(&self) -> Surface {
        Surface::Action
    }
    fn category(&self) -> Category {
        Category::Policy
    }

    async fn run(&self, ctx: &ActionContext) -> Result<Vec<Action>> {
        // Build the authz target from the call's traffic SHAPE — an MCP tool call (the `mcp`
        // plugin set `ctx.target = McpTool`) or an LLM call (provider + model). The SAME engine,
        // the SAME `decide`, the SAME `(identity, target, request)` and `Deny → Reject` — a tool
        // call is governed by the identical machinery, not a parallel MCP-authz path. No resolved
        // target at all → nothing to authorize (a 404 already happened).
        let Some(target) = build_authz_target(ctx) else {
            return Ok(vec![]);
        };
        let request = request_facts(ctx);
        match self.engine.decide(ctx.identity.as_ref(), &target, &request)? {
            Decision::Allow => Ok(vec![]),
            Decision::Deny { status, reason } => Ok(vec![Action::gateway(ActionKind::Reactive(ReactiveAction::Reject { status, reason: Reason::new(reason) }), "authorize")]),
        }
    }
}

/// The authz target for this call, by traffic shape. An MCP tool call (`ctx.target` is
/// `McpTool`) → `AuthzTarget::McpTool { server, tool, args }` (args from the parsed
/// `UnifiedCall.tool`). Otherwise the proxy LLM call → `AuthzTarget::Llm { provider, model }`.
fn build_authz_target(ctx: &ActionContext) -> Option<AuthzTarget> {
    use crate::domain::targets::Target;
    if let Some(Target::McpTool { upstream, tool }) = ctx.target.as_ref() {
        let args = ctx
            .unified_call
            .as_ref()
            .and_then(|c| c.tool.as_ref())
            .map(|t| t.arguments.clone())
            .unwrap_or_else(crate::domain::unified::ToolArguments::empty);
        return Some(AuthzTarget::McpTool {
            server: upstream.0.clone(),
            tool: tool.as_str().to_string(),
            args,
        });
    }
    let provider = ctx.upstream.as_ref().map(|u| u.provider.0.clone())?;
    Some(AuthzTarget::Llm { provider, model: ctx.model.as_ref().map(|m| m.0.clone()) })
}

/// Build `RequestFacts` (method + path) for the `request` CEL namespace.
fn request_facts(ctx: &ActionContext) -> RequestFacts {
    match ctx.request.as_ref() {
        Some(r) => RequestFacts { method: r.method.as_str().to_string(), path: r.path.0.clone() },
        None => RequestFacts { method: String::new(), path: ctx.route.0.clone() },
    }
}

/// Self-registration (F18). Fetches the shared `AuthzEngine` (built by the
/// composition root from `[authz]`); the middleware holds no rules of its own.
pub fn register(r: &mut crate::plugins::PluginRegistry) {
    r.register(
        "authorize",
        |deps| {
            let engine = deps.services.require::<AuthzEngine>()?;
            Ok(crate::plugins::PluginParts::middleware(Arc::new(AuthorizeMiddleware { engine })))
        },
        // The rules live in top-level `[authz]`; the engine is rebuilt when they
        // change, so fingerprint over them.
        |cfg| serde_json::to_string(&cfg.authz.rules).unwrap_or_else(|e| format!("<unserializable authz: {e}>")),
    );
}

inventory::submit! { crate::plugins::PluginRegistrar(register) }
