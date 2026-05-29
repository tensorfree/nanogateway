//! Rate Limit Layer — the **load-bearing test**.
//!
//! Per tool-governance.md: *"if an LLM rate-limit Middleware can't be used
//! directly on MCP tool calls without modification, transport and domain are
//! still conflated somewhere."*
//!
//! This Middleware reads `Target::key()` — same code path for `Target::Llm`
//! and `Target::McpTool`. Adding a new traffic shape = new `Target` variant;
//! no edit here. That's the additivity + orthogonality test.
//!
//! Spike: deterministic mock state — over-quota when the route's name carries
//! `over-quota` in the scenario. Real impl: persistent rate-bucket store.

use std::sync::Arc;

use async_trait::async_trait;

use crate::domain::names::{Reason, StatusCode, TagKey};
use crate::core::runtime::action::{Action, ActionKind, DelegationSource, ReactiveAction};
use crate::core::runtime::context::{ActionContext, SourceKind};
use crate::core::runtime::layer::{Capability, Layer};
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;

pub struct RateLimitLayer;

impl Layer for RateLimitLayer {
    fn name(&self) -> &'static str { "rate-limit" }
    fn provides(&self) -> Vec<Capability> { vec![] }
    fn requires(&self) -> Vec<Capability> { vec![Capability::TARGET_RESOLVED] }
    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        vec![Arc::new(RateLimitMiddleware)]
    }
}

struct RateLimitMiddleware;

#[async_trait]
impl Middleware for RateLimitMiddleware {
    fn name(&self) -> &'static str { "rate-limit" }
    fn stage(&self) -> Stage { Stage::PreDispatchPolicy }
    fn surface(&self) -> Surface { Surface::Action }
    fn category(&self) -> Category { Category::Policy }
    fn reads(&self) -> &'static [SourceKind] {
        &[SourceKind::Identity, SourceKind::Target]
    }

    async fn run(&self, ctx: &ActionContext) -> anyhow::Result<Vec<Action>> {
        // **Uniform handling for LLM and MCP.** Target::key() distinguishes
        // them as data; the code path is the same. Adding a new traffic shape
        // is a new Target variant, no edit here.
        let target = ctx.target.as_ref().unwrap();
        let key = target.key();

        // Spike heuristic: tags carry a `quota` hint from the scenario.
        let over = ctx
            .tags
            .get(&TagKey::new("rate-limit-state"))
            .map(|v| v.as_str() == "over-quota")
            .unwrap_or(false);

        if over {
            Ok(vec![Action {
                kind: ActionKind::Reactive(ReactiveAction::Reject {
                    status: StatusCode(429),
                    reason: Reason::new(format!("rate limit exceeded for {}", key)),
                }),
                delegation_source: DelegationSource::gateway_default("rate-limit.tenant-default"),
                middleware: "rate-limit",
            }])
        } else {
            Ok(vec![Action {
                kind: ActionKind::Reactive(ReactiveAction::Continue),
                delegation_source: DelegationSource::gateway_default("rate-limit.tenant-default"),
                middleware: "rate-limit",
            }])
        }
    }
}

#[cfg(test)]
mod tests {
    //! Unit tests for `RateLimitMiddleware`. Proves the **load-bearing test
    //! from `tool-governance.md`**: the same code reads `Target::key()` for
    //! both LLM and MCP traffic — no special-cased branches.

    use super::*;
    use crate::core::runtime::test_fixtures::{llm_target, mcp_target, synthetic_context};

    fn assert_short_circuit(actions: &[Action], expected_status: StatusCode) {
        match &actions[0].kind {
            ActionKind::Reactive(ReactiveAction::Reject { status, .. }) => {
                assert_eq!(*status, expected_status);
            }
            other => panic!("expected Reject, got {:?}", other),
        }
    }

    fn assert_continue(actions: &[Action]) {
        match &actions[0].kind {
            ActionKind::Reactive(ReactiveAction::Continue) => {}
            other => panic!("expected Continue, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn allows_under_quota_for_llm() {
        let mw = RateLimitMiddleware;
        let ctx = synthetic_context(llm_target("claude@anthropic"));
        let actions = mw.run(&ctx).await.unwrap();
        assert_eq!(actions.len(), 1);
        assert_continue(&actions);
    }

    #[tokio::test]
    async fn rejects_over_quota_for_llm() {
        let mw = RateLimitMiddleware;
        let mut ctx = synthetic_context(llm_target("claude@anthropic"));
        ctx.tags.insert(TagKey::new("rate-limit-state"), crate::domain::names::TagValue::new("over-quota"));
        let actions = mw.run(&ctx).await.unwrap();
        assert_short_circuit(&actions, StatusCode(429));
    }

    #[tokio::test]
    async fn rejects_over_quota_for_mcp_using_same_code() {
        // The load-bearing test: same Middleware, MCP variant. No `mcp-rate-limit`
        // Middleware exists. Target::key() distinguishes them as DATA.
        let mw = RateLimitMiddleware;
        let mut ctx = synthetic_context(mcp_target("github", "list_issues"));
        ctx.tags.insert(TagKey::new("rate-limit-state"), crate::domain::names::TagValue::new("over-quota"));
        let actions = mw.run(&ctx).await.unwrap();
        assert_short_circuit(&actions, StatusCode(429));
        // Verify the reason carries the typed Target key — proves the Middleware
        // read the cross-cutting key, not a special-cased branch.
        match &actions[0].kind {
            ActionKind::Reactive(ReactiveAction::Reject { reason, .. }) => {
                assert!(reason.as_str().contains("mcp:github:list_issues"));
            }
            _ => unreachable!(),
        }
    }
}

/// Self-registration (FINDING F18): this plugin owns its own construction; the
/// core never names it. Listed once in `layers::registry()`.
pub fn register(r: &mut crate::layers::LayerRegistry) {
    r.register("rate-limit", |_deps| {
        Ok(std::sync::Arc::new(RateLimitLayer) as std::sync::Arc<dyn crate::core::runtime::layer::Layer>)
    });
}

// Link-time self-registration (FINDING F18): no central list names this layer.
inventory::submit! { crate::layers::LayerRegistrar(register) }
