//! Audit Layer — emits the Imperative two-chain audit record.
//!
//! Per auth.md → "complete auditability and control" + properties.md →
//! Auditability: every Action records its DelegationSource (which Policy
//! authorized it, when authored, by whom). The audit record carries BOTH
//! chains (Authorship + Delegation) + the per-Action delegation-source list.
//!
//! Audit envelope is *fully typed* (no `serde_json::Value` escape hatches).

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;

use crate::domain::names::{DimensionKey, DimensionValue, PolicyName};
use crate::core::runtime::action::{
    Action, ActionKind, AuditRecord, AuthorshipChainAudit, DelegationChainAudit, DelegationSource,
    ImperativeAction, PolicyFired, PolicyOutcome,
};
use crate::core::runtime::context::ActionContext;
use crate::core::runtime::layer::{Capability, Layer};
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;

pub struct AuditLayer;

impl Layer for AuditLayer {
    fn name(&self) -> &'static str { "audit" }
    fn provides(&self) -> Vec<Capability> {
        vec![Capability::AUDIT_DESTINATION_CONFIGURED]
    }
    fn requires(&self) -> Vec<Capability> { vec![Capability::AUTH_CONTEXT_RESOLVED] }
    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        vec![Arc::new(AuditMiddleware)]
    }
}

struct AuditMiddleware;

#[async_trait]
impl Middleware for AuditMiddleware {
    fn name(&self) -> &'static str { "audit-emit" }
    fn stage(&self) -> Stage { Stage::AuditEmit }
    fn surface(&self) -> Surface { Surface::Both }
    fn category(&self) -> Category { Category::Observability }

    async fn run(&self, ctx: &ActionContext) -> anyhow::Result<Vec<Action>> {
        let identity = ctx.identity.as_ref();

        // Bounded-cardinality dimensions only (per properties.md → Observability).
        let mut dimensions: HashMap<DimensionKey, DimensionValue> = HashMap::new();
        if let Some(i) = identity {
            dimensions.insert(DimensionKey::new("tenant"), DimensionValue::new(i.tenant.0.clone()));
            dimensions.insert(DimensionKey::new("identity"), DimensionValue::new(i.id.0.clone()));
        }
        if let Some(ws) = &ctx.workspace {
            dimensions.insert(DimensionKey::new("workspace"), DimensionValue::new(ws.id.0.clone()));
        }
        if let Some(target) = &ctx.target {
            dimensions.insert(DimensionKey::new("target"), DimensionValue::new(target.key().0));
        }

        // Multi-Actor chain: pulled from `ctx.delegation_chain` when present;
        // falls back to single-identity for fixture-only scenarios.
        let delegation_chain = match &ctx.delegation_chain {
            Some(chain) => DelegationChainAudit {
                principal: chain.principal.identity.clone(),
                actors: chain.actors.iter().map(|a| a.identity.clone()).collect(),
            },
            None => DelegationChainAudit {
                principal: identity
                    .map(|i| i.id.clone())
                    .unwrap_or_else(|| crate::domain::auth::IdentityId("anonymous".to_string())),
                actors: vec![],
            },
        };
        let authorship_chain = AuthorshipChainAudit {
            identity: identity
                .map(|i| i.id.clone())
                .unwrap_or_else(|| crate::domain::auth::IdentityId("anonymous".to_string())),
            created_by: identity.and_then(|i| i.authorship.created_by.clone()),
        };

        let record = AuditRecord {
            call_id: ctx.call_id.clone(),
            delegation_chain,
            authorship_chain,
            policies_fired: vec![PolicyFired {
                policy: PolicyName::new("audit.emit-call"),
                outcome: PolicyOutcome::Passed,
                delegation_source: DelegationSource::gateway_default("audit.always-emit"),
            }],
            dimensions,
            authorization: ctx.authorization_decision.clone(),
        };

        Ok(vec![Action {
            kind: ActionKind::Imperative(ImperativeAction::EmitAudit(record)),
            delegation_source: DelegationSource::gateway_default("audit.always-emit"),
            middleware: "audit-emit",
        }])
    }
}


/// Self-registration (FINDING F18): this plugin owns its own construction; the
/// core never names it. Listed once in `layers::registry()`.
pub fn register(r: &mut crate::layers::LayerRegistry) {
    r.register("audit", |_deps| {
        Ok(std::sync::Arc::new(AuditLayer) as std::sync::Arc<dyn crate::core::runtime::layer::Layer>)
    });
}

// Link-time self-registration (FINDING F18): no central list names this layer.
inventory::submit! { crate::layers::LayerRegistrar(register) }
