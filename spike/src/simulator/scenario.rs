//! Scenario — the YAML fixture shape.
//!
//! Per the "Layer 1 / 90% case" discussion: structured YAML, schema-validated,
//! flat declarative fixture + expected outcome, exact-equality checks. Layer 2
//! (CEL expressions for matchers) is out of spike scope.
//!
//! The YAML deserializes directly into typed domain values via `serde(transparent)`
//! on each newtype — no string-only intermediate representation.

use serde::Deserialize;

use crate::domain::auth::{
    AccountType, Actor, Authorship, DelegationChain, Identity, IdentityId, Scope, Tenant,
    TenantId, Workspace, WorkspaceId, WorkspaceKind, WorkspaceState,
};
use crate::domain::cost::Tags;
use crate::domain::names::{CallId, RoutePath, StatusCode, TenantName, ToolName};
use crate::domain::targets::{DeploymentId, ModelId, Target, UpstreamId};
use crate::domain::unified::{CallKind, Message, ToolInvocation, UnifiedCall};

/// A complete fixture: **(gateway delta, call, expected)**.
///
/// A scenario isn't just a call — it's a call *against a specific gateway
/// shape*, because the same call behaves differently under different configs.
/// `gateway` is an optional **delta** on top of the shared minimal baseline
/// (`config.toml`): omit it to run against the baseline as-is; supply one to
/// turn on the extra plugins (VCR, cross-session) the scenario needs. Crucially
/// it's a DELTA — `enable = ["vcr-record"]` — never a re-listing of the
/// baseline chain. This keeps the baseline free of fancy plugins; VCR appears
/// only in the scenarios that exercise it.
#[derive(Debug, Deserialize)]
pub struct Scenario {
    pub name: String,
    #[allow(dead_code)]
    pub description: Option<String>,
    /// Optional per-scenario gateway delta. `None` → baseline unchanged.
    #[serde(default)]
    pub gateway: Option<crate::config::provider::GatewayDelta>,
    pub given: Given,
    pub expect: Expect,
}

#[derive(Debug, Deserialize)]
pub struct Given {
    pub route: RoutePath,
    pub identity: ScenarioIdentity,
    pub tenant: ScenarioTenant,
    pub workspace: ScenarioWorkspace,
    pub target: ScenarioTarget,
    pub call: ScenarioCall,
    #[serde(default)]
    pub tags: Tags,
}

#[derive(Debug, Deserialize)]
pub struct ScenarioIdentity {
    pub id: IdentityId,
    pub account_type: AccountType,
    pub tenant: TenantId,
    #[serde(default)]
    pub memberships: Vec<WorkspaceId>,
    #[serde(default)]
    pub max_scope: ScopeYaml,
    /// RBAC roles the auth plugin would resolve for this Identity. Operator
    /// `[[refine]]` rules key on these (FINDING F23).
    #[serde(default)]
    pub roles: Vec<String>,
    /// Multi-Actor delegation chain — the spike's RFC 8693 shape carried
    /// through. When present, the `id` field above is the Principal; each
    /// entry in `actors` is an Actor with its own scope (must be narrower
    /// than the parent's, per `DelegationChain::add_actor`).
    #[serde(default)]
    pub actors: Vec<ScenarioActor>,
}

#[derive(Debug, Deserialize)]
pub struct ScenarioActor {
    pub id: IdentityId,
    pub account_type: AccountType,
    #[serde(default)]
    pub scope: ScopeYaml,
}

#[derive(Debug, Default, Deserialize)]
pub struct ScopeYaml {
    #[serde(default)]
    pub permissions: Vec<String>,
    #[serde(default)]
    pub workspaces: Vec<WorkspaceId>,
}

#[derive(Debug, Deserialize)]
pub struct ScenarioTenant {
    pub id: TenantId,
    #[serde(default)]
    pub name: TenantName,
}

#[derive(Debug, Deserialize)]
pub struct ScenarioWorkspace {
    pub id: WorkspaceId,
    pub kind: WorkspaceKind,
    #[serde(default = "default_state")]
    pub state: WorkspaceState,
}

fn default_state() -> WorkspaceState {
    WorkspaceState::Active
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum ScenarioTarget {
    Llm { deployment: DeploymentId },
    McpTool { upstream: UpstreamId, tool: ToolName },
}

#[derive(Debug, Deserialize)]
pub struct ScenarioCall {
    pub kind: CallKind,
    #[serde(default)]
    pub model: Option<ModelId>,
    #[serde(default)]
    pub messages: Vec<ScenarioMessage>,
    #[serde(default)]
    pub tool: Option<ScenarioTool>,
}

#[derive(Debug, Deserialize)]
pub struct ScenarioMessage {
    pub role: String,
    pub content: String,
}

#[derive(Debug, Deserialize)]
pub struct ScenarioTool {
    pub name: String,
    #[serde(default)]
    pub arguments: serde_json::Value,
}

#[derive(Debug, Deserialize)]
pub struct Expect {
    /// Exact-equality match on the Pipeline outcome status (200, 403, 429, …).
    pub status: StatusCode,
    /// Optional list of Middleware names that must appear in the recorded
    /// Action stream — exact-equality membership, order-insensitive.
    #[serde(default)]
    pub middlewares_fired: Vec<String>,
    /// Optional reason text for short-circuit outcomes.
    #[serde(default)]
    pub reason_contains: Option<String>,
    /// The EXACT resolved Middleware chain (after per-call refinement), in
    /// execution order. This is the "*this config + request → I expect THIS
    /// chain*" assertion — low-level visibility into the per-call composition
    /// with no HTTP server, no socket. Proves things like super-admin dropping
    /// rate-limit (FINDING F23).
    #[serde(default)]
    pub chain: Option<Vec<String>>,
}

impl Scenario {
    /// Build an initial `ActionContext` from the scenario fixture. The
    /// `given` block populates the Sources that would normally be populated
    /// by Ingress + AuthResolve + ScopeResolve Middlewares in production.
    pub fn build_context(&self) -> crate::core::runtime::context::ActionContext {
        use crate::core::runtime::context::ActionContext;

        let mut ctx = ActionContext::new(
            CallId::new(format!("call-{}", self.name)),
            self.given.route.clone(),
        );

        let identity = Identity {
            id: self.given.identity.id.clone(),
            account_type: self.given.identity.account_type,
            tenant: self.given.identity.tenant.clone(),
            authorship: Authorship::human_root(),
            memberships: self.given.identity.memberships.clone(),
            max_scope: build_scope(&self.given.identity.max_scope),
            roles: self.given.identity.roles.iter().cloned().collect(),
        };
        ctx.identity = Some(identity);

        // Construct the full RFC 8693 delegation chain if the scenario
        // specifies Actors. The Principal is the top-level Identity above;
        // each Actor must have a scope narrower than its parent — the
        // `DelegationChain::add_actor` enforces this and panics at scenario
        // build time if violated, surfacing the architectural invariant.
        let principal_actor = Actor {
            identity: self.given.identity.id.clone(),
            scope: build_scope(&self.given.identity.max_scope),
            account_type: self.given.identity.account_type,
        };
        let mut chain = DelegationChain::single(principal_actor);
        for actor_yaml in &self.given.identity.actors {
            let actor = Actor {
                identity: actor_yaml.id.clone(),
                scope: build_scope(&actor_yaml.scope),
                account_type: actor_yaml.account_type,
            };
            chain
                .add_actor(actor)
                .expect("scenario attenuation invariant violated — fix the fixture");
        }
        ctx.delegation_chain = Some(chain);

        ctx.tenant = Some(Tenant {
            id: self.given.tenant.id.clone(),
            name: self.given.tenant.name.clone(),
        });
        ctx.workspace = Some(Workspace {
            id: self.given.workspace.id.clone(),
            tenant: self.given.tenant.id.clone(),
            kind: self.given.workspace.kind.clone(),
            state: self.given.workspace.state,
        });

        ctx.target = Some(match &self.given.target {
            ScenarioTarget::Llm { deployment } => Target::Llm {
                deployment: deployment.clone(),
            },
            ScenarioTarget::McpTool { upstream, tool } => Target::McpTool {
                upstream: upstream.clone(),
                tool: tool.clone(),
            },
        });

        ctx.unified_call = Some(UnifiedCall {
            kind: self.given.call.kind,
            model: self.given.call.model.clone(),
            messages: self
                .given
                .call
                .messages
                .iter()
                .map(|m| Message { role: m.role.clone(), content: m.content.clone() })
                .collect(),
            tool: self.given.call.tool.as_ref().map(|t| ToolInvocation {
                name: t.name.clone(),
                arguments: t.arguments.clone(),
            }),
            max_tokens: None,
        });
        ctx.tags = self.given.tags.clone();

        ctx
    }
}

fn build_scope(yaml: &ScopeYaml) -> Scope {
    use std::collections::BTreeSet;
    Scope {
        permissions: yaml.permissions.iter().cloned().collect::<BTreeSet<_>>(),
        workspaces: yaml.workspaces.iter().cloned().collect::<BTreeSet<_>>(),
    }
}
