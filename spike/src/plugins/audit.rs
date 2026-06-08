//! Audit — the terminal post-effect observer (Chapter 14): assemble ONE replayable record per
//! call, carrying BOTH chains, and emit it.
//!
//! The architecture point: audit is *just another post-effect middleware* — the twin of
//! `usage`/`pricing`, at the latest Stage (`AUDIT_EMIT`, after usage/cost so it can reference what
//! they computed). It reads the chains the auth/delegation plugins already resolved
//! (`ctx.identity` + `ctx.delegation_chain`) and the dimensions the call resolved
//! (`ctx.target.key()` — uniform across LLM and MCP tool traffic, Chapter 13), with NO
//! traffic-shape branch.
//!
//! It emits TWO actions. The record rides the OPEN `Extensions` map as an `AuditValue` (so it's
//! assertable the generic way, like `usage.value/v1`), AND it is emitted as the core's dedicated
//! `ImperativeAction::EmitAudit(AuditRecord)` — the typed audit-emission action the core defines
//! precisely because auditability is a first-class commitment (`auditability-and-control.md`), not
//! a generic add-on. Unlike `usage` (a generic feature value that rides the open `Custom` plane to
//! its own sink), audit uses that dedicated core action; the executor routes it to the audit
//! destination (a log floor in the spike; a durable/WORM store is the durable-effects chapter).
//! The core names no audit *plugin* — `AuditRecord`/`EmitAudit` are core *governance* surface, like
//! `AuthorizationDecision` and `DelegationSource`.

use std::any::Any;
use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;

use crate::core::runtime::action::{
    Action, ActionKind, AuthorshipChainAudit, AuditRecord, ContextUpdate, DelegationChainAudit, ImperativeAction,
};
use crate::core::runtime::context::{ActionContext, ContextValue};
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;
use crate::domain::auth::IdentityId;
use crate::domain::names::{DimensionKey, DimensionValue};

/// `AuditRecord` carried on the OPEN `Extensions` map so it's assertable the same generic way as
/// any plugin value (`extension: { kind: "audit.record/v1", value: {…} }`) — the wrapper bridges
/// the core record onto the runtime's open seam, exactly as `UsageValue` wraps `Usage`. The kind
/// is `audit.*` (this feature's namespace), NOT `core.*`: the wrapper lives here, in the plugin
/// module, even though the `AuditRecord` it carries is a core type.
#[derive(Debug, Clone)]
pub struct AuditValue(pub AuditRecord);

impl ContextValue for AuditValue {
    fn kind(&self) -> &'static str {
        "audit.record/v1"
    }
    fn to_json(&self) -> serde_json::Value {
        serde_json::to_value(&self.0).unwrap_or(serde_json::Value::Null)
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

struct AuditMiddleware;

#[async_trait]
impl Middleware for AuditMiddleware {
    fn name(&self) -> &'static str {
        "audit"
    }
    fn stage(&self) -> Stage {
        Stage::AUDIT_EMIT // the latest post-effect Stage — after usage/cost have run
    }
    fn surface(&self) -> Surface {
        Surface::Observability // reads the call + answer; never blocks (authority shrank at dispatch)
    }
    fn category(&self) -> Category {
        Category::Enrichment
    }

    async fn run(&self, ctx: &ActionContext) -> anyhow::Result<Vec<Action>> {
        let record = build_record(ctx);
        let mk = |kind| Action::gateway(kind, "audit");
        // The record on the OPEN Extensions map (assertable the generic way) AND emitted as the
        // core's dedicated audit action (routed to the audit destination by the executor).
        Ok(vec![
            mk(ActionKind::Context(ContextUpdate::Extension(Arc::new(AuditValue(record.clone()))))),
            mk(ActionKind::Imperative(ImperativeAction::EmitAudit(Box::new(record)))),
        ])
    }
}

/// Assemble the replayable record from what the chain already resolved. The two chains are the
/// load-bearing part: the **delegation** chain (who acted for whom on THIS call) from
/// `ctx.delegation_chain` (RFC 8693), falling back to the resolved Principal for a non-delegated
/// call; the **authorship** chain (who created this Identity) from `ctx.identity.authorship`.
/// Dimensions are bounded-cardinality only (per properties.md → Observability): the uniform
/// `target.key()`, the provider, the traffic kind, the model.
fn build_record(ctx: &ActionContext) -> AuditRecord {
    let anon = || IdentityId("anonymous".to_string());

    let delegation_chain = match (&ctx.delegation_chain, &ctx.identity) {
        (Some(dc), _) => DelegationChainAudit {
            principal: dc.principal.identity.clone(),
            actors: dc.actors.iter().map(|a| a.identity.clone()).collect(),
        },
        (None, Some(id)) => DelegationChainAudit { principal: id.id.clone(), actors: vec![] },
        (None, None) => DelegationChainAudit { principal: anon(), actors: vec![] },
    };

    let authorship_chain = match &ctx.identity {
        Some(id) => AuthorshipChainAudit {
            identity: id.id.clone(),
            created_by: id.authorship.created_by.clone(),
        },
        None => AuthorshipChainAudit { identity: anon(), created_by: None },
    };

    let mut dimensions: HashMap<DimensionKey, DimensionValue> = HashMap::new();
    // The UNIFORM cross-cutting key — `llm:…` or `mcp:…`, read the same way for both (Chapter 13).
    if let Some(target) = &ctx.target {
        dimensions.insert(DimensionKey::new("target"), DimensionValue::new(target.key().0));
    }
    if let Some(upstream) = &ctx.upstream {
        dimensions
            .insert(DimensionKey::new("provider"), DimensionValue::new(upstream.provider.0.clone()));
        dimensions.insert(
            DimensionKey::new("traffic-kind"),
            DimensionValue::new(upstream.traffic_kind.as_str()),
        );
    }
    if let Some(model) = &ctx.model {
        dimensions.insert(DimensionKey::new("model"), DimensionValue::new(model.0.clone()));
    }

    AuditRecord {
        attribution: ctx.attribution(),
        delegation_chain,
        authorship_chain,
        // The per-Action policy trace is assembled at the decision-trace layer, not reachable from
        // a single post-effect middleware; the spike records the two chains + the typed
        // authorization decision (when `authorize` recorded one). Left empty here, deliberately.
        policies_fired: vec![],
        dimensions,
        authorization: ctx.authorization_decision.clone(),
    }
}

/// Self-registration (F18). Stateless: the audit DESTINATION is the executor's `EmitAudit` handler
/// (the spike's log floor; a durable store is a later chapter), not a plugin-held sink — so this
/// plugin holds no state. Presence-enabled by `[plugins.audit]`.
pub fn register(r: &mut crate::plugins::PluginRegistry) {
    r.register(
        "audit",
        |_deps| Ok(crate::plugins::PluginParts::middleware(Arc::new(AuditMiddleware))),
        |_cfg| String::new(),
    );
}

inventory::submit! { crate::plugins::PluginRegistrar(register) }
