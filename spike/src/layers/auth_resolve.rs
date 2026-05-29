//! Auth Resolve Layer — establishes the RFC 8693-shaped Identity chain.
//!
//! Per auth.md: produces a verified `Identity` from the inbound credential.
//! In real code: parses bearer tokens, calls IdP introspection, builds the
//! `DelegationChain` with Principal+Actor(s). Spike: hardcoded from the
//! scenario's `given` block.
//!
//! Enforces the capability-attenuation invariant when constructing the chain
//! (per `competition/identity-authz.md`): Actor scopes ⊆ Principal scope.
//! `DelegationChain::add_actor()` rejects broader-scoped Actors at construction.

use std::sync::Arc;

use async_trait::async_trait;

use crate::domain::auth::{AccountType, Authorship, Identity, IdentityId, Scope, TenantId};
use crate::core::runtime::action::{Action, ActionKind, ContextUpdate, DelegationSource};
use crate::core::runtime::context::ActionContext;
use crate::core::runtime::layer::{Capability, Layer};
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;

pub struct AuthResolveLayer;

impl Layer for AuthResolveLayer {
    fn name(&self) -> &'static str { "auth-resolve" }
    fn provides(&self) -> Vec<Capability> { vec![Capability::AUTH_CONTEXT_RESOLVED] }
    fn requires(&self) -> Vec<Capability> { vec![] }
    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        vec![Arc::new(AuthResolveMiddleware)]
    }
}

struct AuthResolveMiddleware;

#[async_trait]
impl Middleware for AuthResolveMiddleware {
    fn name(&self) -> &'static str { "auth-resolve" }
    fn stage(&self) -> Stage { Stage::AuthResolve }
    fn surface(&self) -> Surface { Surface::Action }
    fn category(&self) -> Category { Category::Enrichment }

    async fn run(&self, ctx: &ActionContext) -> anyhow::Result<Vec<Action>> {
        // Spike: if no `identity` was pre-set on the ActionContext (e.g. from a
        // scenario fixture), synthesize a placeholder. Real impl would parse
        // the inbound bearer / RFC 8693 token here and verify with the IdP.
        if ctx.identity.is_some() {
            // Already populated by the scenario fixture.
            return Ok(vec![]);
        }

        let stub = Identity {
            id: IdentityId("anonymous".to_string()),
            account_type: AccountType::User,
            tenant: TenantId("default".to_string()),
            authorship: Authorship::human_root(),
            memberships: vec![],
            max_scope: Scope::empty(),
            // Roles are produced by the auth plugin (here: none for anonymous).
            roles: std::collections::BTreeSet::new(),
        };

        Ok(vec![Action {
            kind: ActionKind::Context(ContextUpdate::Identity(stub)),
            delegation_source: DelegationSource::gateway_default("auth-resolve.anonymous-fallback"),
            middleware: "auth-resolve",
        }])
    }
}

/// Self-registration (FINDING F18): this plugin owns its own construction; the
/// core never names it. Listed once in `layers::registry()`.
pub fn register(r: &mut crate::layers::LayerRegistry) {
    r.register("auth-resolve", |_deps| {
        Ok(std::sync::Arc::new(AuthResolveLayer) as std::sync::Arc<dyn crate::core::runtime::layer::Layer>)
    });
}

// Link-time self-registration (FINDING F18): no central list names this layer.
inventory::submit! { crate::layers::LayerRegistrar(register) }
