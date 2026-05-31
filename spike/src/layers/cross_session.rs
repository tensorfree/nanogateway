//! Cross-Session Layer — control of *another* in-flight Session.
//!
//! Per the user's spike request: *"control of another session"*.
//!
//! Demonstrates that a Middleware can produce an `Imperative::CancelSession`
//! Action targeting a Session belonging to a *different* in-flight call. The
//! `SessionRegistry` (Arc<RwLock<HashMap<SessionId, SessionLifecycle>>>) is
//! the cross-call communication mechanism — Imperative Actions outlive the
//! producing call, so they're the natural primitive for cross-call control.
//!
//! In a real implementation this would back budget-exceeded mid-call
//! cancellation, customer-policy-triggered session freeze, etc.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::RwLock;

use crate::domain::names::{Reason, TagKey};
use crate::domain::work::{SessionId, SessionLifecycle};
use crate::core::runtime::action::{Action, ActionKind, DelegationSource, ImperativeAction, ImperativeEffect};
use crate::core::runtime::context::ActionContext;
use crate::core::runtime::layer::{Capability, Layer};
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;

/// Shared across calls. Live in the gateway process; Imperative Actions
/// targeting another call's Session ID land here.
#[derive(Clone, Default)]
pub struct SessionRegistry {
    inner: Arc<RwLock<HashMap<SessionId, SessionLifecycle>>>,
}

impl SessionRegistry {
    pub async fn record(&self, id: SessionId, state: SessionLifecycle) {
        self.inner.write().await.insert(id, state);
    }

    /// Cancel a Session. Returns `true` if the Session was found and transitioned;
    /// `false` (with a warning log) if the SessionId isn't in the registry.
    /// Bare `()` would silently swallow the miss — which masks bugs.
    pub async fn cancel(&self, id: &SessionId, reason: &Reason) -> bool {
        if let Some(state) = self.inner.write().await.get_mut(id) {
            *state = SessionLifecycle::Cancelled;
            println!("[cross-session] cancelled session {} ({})", id.0, reason);
            true
        } else {
            eprintln!("[cross-session] WARN: cancel target {} not in registry", id.0);
            false
        }
    }

    pub async fn lifecycle(&self, id: &SessionId) -> Option<SessionLifecycle> {
        self.inner.read().await.get(id).copied()
    }

    /// Read-only snapshot of every recorded Session. Used by Middlewares
    /// that fan out across calls (e.g. `budget`).
    pub async fn snapshot(&self) -> Vec<(SessionId, SessionLifecycle)> {
        self.inner
            .read()
            .await
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect()
    }
}

pub struct CrossSessionLayer {
    pub registry: SessionRegistry,
}

impl Layer for CrossSessionLayer {
    fn name(&self) -> &'static str { "cross-session" }
    fn provides(&self) -> Vec<Capability> { vec![Capability::SESSION_REGISTRY] }
    fn requires(&self) -> Vec<Capability> { vec![] }
    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        vec![Arc::new(CrossSessionMiddleware { registry: self.registry.clone() })]
    }
}

struct CrossSessionMiddleware {
    registry: SessionRegistry,
}

/// The plugin-defined imperative effect (F33): cancel a Session via the registry
/// it carries. The executor runs `perform()` and never names the registry. Shared
/// — `budget` reuses it to fan out cancellations.
pub struct CancelSessionEffect {
    registry: SessionRegistry,
    session_id: SessionId,
    reason: Reason,
}

impl CancelSessionEffect {
    pub fn new(registry: SessionRegistry, session_id: SessionId, reason: Reason) -> Self {
        Self { registry, session_id, reason }
    }
}

impl std::fmt::Debug for CancelSessionEffect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CancelSessionEffect")
            .field("session_id", &self.session_id)
            .field("reason", &self.reason)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl ImperativeEffect for CancelSessionEffect {
    fn kind(&self) -> &'static str {
        "cancel-session"
    }
    async fn perform(&self) {
        self.registry.cancel(&self.session_id, &self.reason).await;
    }
}

#[async_trait]
impl Middleware for CrossSessionMiddleware {
    fn name(&self) -> &'static str { "cross-session-cancel-on-tag" }
    fn stage(&self) -> Stage { Stage::PreDispatchPolicy }
    fn surface(&self) -> Surface { Surface::Action }
    fn category(&self) -> Category { Category::Other }

    async fn run(&self, ctx: &ActionContext) -> anyhow::Result<Vec<Action>> {
        // Spike demo: if the inbound call's tags carry
        // `cancel-session = <session-id>`, this Middleware produces an
        // Imperative CancelSession against that ID. In real code the trigger
        // would be a budget threshold, a policy violation, an admin command.
        if let Some(target_id) = ctx.tags.get(&TagKey::new("cancel-session")) {
            // Produce an OPEN imperative effect that carries the registry + target
            // and cancels itself when the executor performs it — the executor names
            // neither the registry nor "cancel".
            let effect = CancelSessionEffect {
                registry: self.registry.clone(),
                session_id: SessionId(target_id.0.clone()),
                reason: Reason::new("policy-triggered cross-call cancellation"),
            };
            return Ok(vec![Action {
                kind: ActionKind::Imperative(ImperativeAction::Custom(Arc::new(effect))),
                delegation_source: DelegationSource::gateway_default(
                    "cross-session.tag-trigger",
                ),
                middleware: "cross-session-cancel-on-tag",
            }]);
        }
        Ok(vec![])
    }
}

/// Self-registration (FINDING F18).
pub fn register(r: &mut crate::layers::LayerRegistry) {
    r.register("cross-session", |deps| {
        // Fetch the shared SessionRegistry by type (FINDING F19) — the core
        // deps no longer name it.
        let registry = deps.services.require::<SessionRegistry>()?;
        Ok(std::sync::Arc::new(CrossSessionLayer { registry: (*registry).clone() }) as std::sync::Arc<dyn crate::core::runtime::layer::Layer>)
    });
}

// Link-time self-registration (FINDING F18): no central list names this layer.
inventory::submit! { crate::layers::LayerRegistrar(register) }
