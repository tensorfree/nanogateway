//! Test fixtures — synthetic ActionContext + Identity builders for unit tests.
//!
//! Every Middleware is `fn(&ActionContext) -> Vec<Action>`. The unit-test
//! contract is: build a minimal ActionContext with just the fields the
//! Middleware reads, invoke `run`, assert on the returned Action stream.
//!
//! These fixtures are deliberately the smallest viable shapes; tests
//! ad-hoc-augment via direct field assignment.

#![cfg(test)]

use std::collections::BTreeSet;

use crate::domain::auth::{
    AccountType, Authorship, Identity, IdentityId, Scope, Tenant, TenantId, Workspace,
    WorkspaceId, WorkspaceKind, WorkspaceState,
};
use crate::domain::names::{CallId, RoutePath, TenantName};
use crate::domain::targets::{DeploymentId, Target, UpstreamId};
use crate::domain::unified::{CallKind, Message, UnifiedCall};
use crate::core::runtime::context::ActionContext;

/// A minimal context with Identity / Tenant / Workspace / Target / UnifiedCall.
/// Tests adjust fields directly.
pub fn synthetic_context(target: Target) -> ActionContext {
    let mut ctx = ActionContext::new(
        CallId::new("call-test"),
        RoutePath::new("/v1/test"),
    );
    ctx.identity = Some(identity("alice@bigcorp", "bigcorp"));
    ctx.tenant = Some(Tenant {
        id: TenantId("bigcorp".into()),
        name: TenantName::new("BigCorp"),
    });
    ctx.workspace = Some(Workspace {
        id: WorkspaceId("foo-dev".into()),
        tenant: TenantId("bigcorp".into()),
        kind: WorkspaceKind::Project,
        state: WorkspaceState::Active,
    });
    ctx.target = Some(target);
    ctx.unified_call = Some(UnifiedCall {
        kind: CallKind::LlmInference,
        model: None,
        messages: vec![Message { role: "user".into(), content: "ping".into() }],
        tool: None,
        max_tokens: None,
        tools: Vec::new(),
        response_format: None,
    });
    ctx
}

pub fn identity(id: &str, tenant: &str) -> Identity {
    Identity {
        id: IdentityId(id.into()),
        account_type: AccountType::User,
        tenant: TenantId(tenant.into()),
        authorship: Authorship::human_root(),
        memberships: vec![WorkspaceId("foo-dev".into())],
        max_scope: Scope {
            permissions: BTreeSet::from(["*".to_string()]),
            workspaces: BTreeSet::new(),
        },
        roles: BTreeSet::new(),
        attributes: Default::default(),
    }
}

pub fn llm_target(deployment: &str) -> Target {
    Target::Llm { deployment: DeploymentId(deployment.into()) }
}

pub fn mcp_target(upstream: &str, tool: &str) -> Target {
    Target::McpTool {
        upstream: UpstreamId(upstream.into()),
        tool: crate::domain::names::ToolName::new(tool),
    }
}
