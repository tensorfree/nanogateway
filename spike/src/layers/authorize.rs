//! Authorize Layer — per-action authorization decision (Cedar-shape).
//!
//! Per tool-governance.md Phase 1 deliverable: authorization decision shape =
//! `(Identity chain, Target, Args) → Verdict`. Per-Action delegation-source
//! recording.
//!
//! Spike: customer-authored Policies live in a static `Vec<PolicyRule>` —
//! the real impl would compile Cedar source into evaluable rules.
//!
//! **Commitment #4 (authority from Principal slot only):** this Middleware
//! reads `ctx.authorizing_identity()` (Principal). Actor memberships are not
//! consulted for authorization.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;

use crate::domain::auth::IdentityId;
use crate::domain::names::{PolicyName, Reason, StatusCode, ToolName};
use crate::domain::targets::Target;
use crate::core::runtime::action::{Action, ActionKind, ContextUpdate, DelegationSource, ReactiveAction};
use crate::core::runtime::context::{ActionContext, SourceKind};
use crate::core::runtime::layer::{Capability, Layer};
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::policy::{
    AuthorizationDecision, ContextPredicate, PolicyRule, TargetKindPattern, Verdict,
};
use crate::core::runtime::stage::Stage;

pub struct AuthorizeLayer;

impl Layer for AuthorizeLayer {
    fn name(&self) -> &'static str { "authorize" }
    fn provides(&self) -> Vec<Capability> { vec![] }
    fn requires(&self) -> Vec<Capability> {
        vec![Capability::AUTH_CONTEXT_RESOLVED, Capability::TARGET_RESOLVED]
    }
    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        vec![Arc::new(AuthorizeMiddleware { rules: default_rules() })]
    }
}

struct AuthorizeMiddleware {
    rules: Vec<PolicyRule>,
}

#[async_trait]
impl Middleware for AuthorizeMiddleware {
    fn name(&self) -> &'static str { "authorize" }
    fn stage(&self) -> Stage { Stage::PreDispatchPolicy }
    fn surface(&self) -> Surface { Surface::Action }
    fn category(&self) -> Category { Category::Policy }
    fn reads(&self) -> &'static [SourceKind] {
        &[SourceKind::Identity, SourceKind::Target]
    }

    async fn run(&self, ctx: &ActionContext) -> anyhow::Result<Vec<Action>> {
        // Commitment #4: authority from Principal slot.
        let principal = ctx
            .authorizing_identity()
            .ok_or_else(|| anyhow::anyhow!("no authorizing identity"))?;
        let target = ctx.target.as_ref().expect("target read declared");

        for rule in &self.rules {
            if matches_predicate(&rule.when, principal, target) {
                let source = DelegationSource::customer(
                    rule.name.clone(),
                    rule.authored_by.clone(),
                    rule.authored_at,
                );

                // Record the typed AuthorizationDecision as an Information
                // Source. Audit consumes it downstream. Per
                // tool-governance.md → "AuthorizationDecision is a typed
                // shape consumed by audit + simulator."
                let decision = AuthorizationDecision {
                    verdict: rule.verdict.clone(),
                    policy: rule.name.clone(),
                    authorized_by: rule.authored_by.clone(),
                };

                let mut out = vec![Action {
                    kind: ActionKind::Context(ContextUpdate::AuthorizationDecision(decision)),
                    delegation_source: source.clone(),
                    middleware: "authorize",
                }];

                out.push(match &rule.verdict {
                    Verdict::Allow => Action {
                        kind: ActionKind::Reactive(ReactiveAction::Continue),
                        delegation_source: source,
                        middleware: "authorize",
                    },
                    Verdict::Deny { reason } => Action {
                        kind: ActionKind::Reactive(ReactiveAction::Reject {
                            status: StatusCode(403),
                            reason: reason.clone(),
                        }),
                        delegation_source: source,
                        middleware: "authorize",
                    },
                });
                return Ok(out);
            }
        }

        // No rule matched — default-deny per restrictive-by-default.
        let source = DelegationSource::gateway_default("authorize.default-deny");
        let no_match = Reason::new("no matching policy");
        let decision = AuthorizationDecision {
            verdict: Verdict::Deny { reason: no_match.clone() },
            policy: PolicyName::new("default-deny"),
            authorized_by: IdentityId("gateway-defaults".to_string()),
        };
        Ok(vec![
            Action {
                kind: ActionKind::Context(ContextUpdate::AuthorizationDecision(decision)),
                delegation_source: source.clone(),
                middleware: "authorize",
            },
            Action {
                kind: ActionKind::Reactive(ReactiveAction::Reject {
                    status: StatusCode(403),
                    reason: no_match,
                }),
                delegation_source: source,
                middleware: "authorize",
            },
        ])
    }
}

fn matches_predicate(
    pred: &ContextPredicate,
    principal: &IdentityId,
    target: &Target,
) -> bool {
    if let Some(allowed) = &pred.principal_in {
        if !allowed.iter().any(|p| p == principal) {
            return false;
        }
    }
    if let Some(kind_pat) = &pred.target_kind {
        let matches_kind = matches!(
            (kind_pat, target),
            (TargetKindPattern::Llm, Target::Llm { .. })
                | (TargetKindPattern::McpTool, Target::McpTool { .. })
        );
        if !matches_kind {
            return false;
        }
    }
    if let Some(tool) = &pred.tool {
        if let Target::McpTool { tool: t, .. } = target {
            if t != tool {
                return false;
            }
        } else {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    //! Unit tests for `AuthorizeMiddleware`. Proves the Cedar-shape
    //! authorization decision (B5) is `fn(State) → Action` testable and
    //! that **Commitment #4** (authority from Principal slot only) holds.

    use super::*;
    use crate::core::runtime::test_fixtures::{llm_target, mcp_target, synthetic_context};

    fn middleware() -> AuthorizeMiddleware {
        AuthorizeMiddleware { rules: default_rules() }
    }

    #[tokio::test]
    async fn allows_alice_on_llm() {
        let ctx = synthetic_context(llm_target("claude@anthropic"));
        let actions = middleware().run(&ctx).await.unwrap();
        // Two Actions: the AuthorizationDecision ContextUpdate + the Continue Reactive.
        assert_eq!(actions.len(), 2);
        assert!(matches!(
            actions[0].kind,
            ActionKind::Context(ContextUpdate::AuthorizationDecision(_))
        ));
        assert!(matches!(
            actions[1].kind,
            ActionKind::Reactive(ReactiveAction::Continue)
        ));
        // DelegationSource must point at the customer Policy, not gateway default.
        assert!(matches!(
            actions[0].delegation_source,
            DelegationSource::CustomerPolicy { .. }
        ));
    }

    #[tokio::test]
    async fn allows_alice_on_mcp_list_issues() {
        let ctx = synthetic_context(mcp_target("github", "list_issues"));
        let actions = middleware().run(&ctx).await.unwrap();
        assert_eq!(actions.len(), 2);
        assert!(matches!(
            actions[1].kind,
            ActionKind::Reactive(ReactiveAction::Continue)
        ));
    }

    #[tokio::test]
    async fn default_denies_unknown_principal() {
        let mut ctx = synthetic_context(llm_target("claude@anthropic"));
        ctx.identity.as_mut().unwrap().id =
            crate::domain::auth::IdentityId("nobody@bigcorp".into());
        let actions = middleware().run(&ctx).await.unwrap();
        assert_eq!(actions.len(), 2);
        match &actions[1].kind {
            ActionKind::Reactive(ReactiveAction::Reject { status, reason }) => {
                assert_eq!(*status, StatusCode(403));
                assert!(reason.as_str().contains("no matching policy"));
            }
            other => panic!("expected Reject, got {:?}", other),
        }
        assert!(matches!(
            actions[1].delegation_source,
            DelegationSource::GatewayDefault { .. }
        ));
    }
}

/// Customer-authored rules — would come from Cedar source in real impl.
fn default_rules() -> Vec<PolicyRule> {
    let admin = IdentityId("admin@bigcorp".to_string());
    let ciso = IdentityId("ciso@acme".to_string());
    let alice = IdentityId("alice@bigcorp".to_string());
    let contractor = IdentityId("contractor@acme".to_string());
    vec![
        PolicyRule {
            name: PolicyName::new("allow-alice-llm"),
            when: ContextPredicate {
                principal_in: Some(vec![alice.clone()]),
                target_kind: Some(TargetKindPattern::Llm),
                tool: None,
            },
            verdict: Verdict::Allow,
            authored_by: admin.clone(),
            authored_at: Utc::now(),
        },
        PolicyRule {
            name: PolicyName::new("allow-alice-list-issues"),
            when: ContextPredicate {
                principal_in: Some(vec![alice]),
                target_kind: Some(TargetKindPattern::McpTool),
                tool: Some(ToolName::new("list_issues")),
            },
            verdict: Verdict::Allow,
            authored_by: admin,
            authored_at: Utc::now(),
        },
        PolicyRule {
            name: PolicyName::new("deny-contractor-frontier"),
            when: ContextPredicate {
                principal_in: Some(vec![contractor]),
                target_kind: Some(TargetKindPattern::Llm),
                tool: None,
            },
            verdict: Verdict::Deny {
                reason: Reason::new("contractors may not access frontier LLMs"),
            },
            authored_by: ciso,
            authored_at: Utc::now(),
        },
    ]
}

/// Self-registration (FINDING F18): this plugin owns its own construction; the
/// core never names it. Listed once in `layers::registry()`.
pub fn register(r: &mut crate::layers::LayerRegistry) {
    r.register("authorize", |_deps| {
        Ok(std::sync::Arc::new(AuthorizeLayer) as std::sync::Arc<dyn crate::core::runtime::layer::Layer>)
    });
}

// Link-time self-registration (FINDING F18): no central list names this layer.
inventory::submit! { crate::layers::LayerRegistrar(register) }
