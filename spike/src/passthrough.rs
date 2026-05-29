//! Chapter 1 — the passthrough **Gateway**, which is just the real engine.
//!
//! There is no toy and no second code path. The gateway holds a `Composer` and:
//!
//!   * [`Gateway::evaluate`] — build a context from the request, let the
//!     `Composer` resolve the plugin chain, run it through the `Pipeline`, and
//!     return the **terminal Action** (+ the resolved chain). NO execution, NO
//!     server. This is the body the HTTP server runs, and the test calls the
//!     very same function — that's the whole "inside" story.
//!   * [`Gateway::serve`] — `evaluate`, then **execute** the terminal Action
//!     (relay a `Forward` through a `Forwarder`). This is what the HTTP server
//!     does on top: receive request → evaluate chain → execute the end Action.
//!
//! Chapter 1 runs the chain with a single plugin (`relay`). Later chapters add
//! plugins to the *same* chain — the engine never changes.

use crate::config::provider::ConfigSnapshot;
use crate::core::runtime::action::{ActionKind, ReactiveAction};
use crate::core::runtime::composer::Composer;
use crate::core::runtime::context::ActionContext;
use crate::core::runtime::executor::{Executor, RecordingExecutor};
use crate::core::runtime::pipeline::Pipeline;
use crate::core::runtime::services::Services;
use crate::core::transport::forward::{BodyStream, Forwarder, Response};
use crate::domain::names::{CallId, LayerName, MiddlewareName, Reason, StatusCode};
use crate::domain::request::Request;
use crate::layers::LayerDeps;
use crate::providers::{ProviderMounts, ProviderResolver};

/// The outcome of evaluating the chain: the terminal Action + the resolved
/// plugin chain (the DAG traversal) that produced it.
pub struct Decision {
    pub action: ReactiveAction,
    /// The request's evaluated path through the plugin DAG — the middlewares
    /// that fired, in order, ending at the terminal Action.
    pub chain: Vec<MiddlewareName>,
}

/// The gateway: a `Composer` plus the provider resolution the chain reads. Built
/// from config; rebuilt from a new config on hot reload.
pub struct Gateway {
    composer: Composer,
}

impl Gateway {
    /// Convenience: a gateway serving these providers with vendor defaults.
    pub fn with_providers(keys: &[&str]) -> Self {
        Self::from_config(&ConfigSnapshot {
            providers: ProviderMounts::defaults(keys.iter().copied()),
            ..Default::default()
        })
    }

    /// Build the gateway from config — the constructor that "receives config."
    /// The provider resolution is injected as a service; the chain is the real
    /// engine running the `relay` plugin.
    pub fn from_config(cfg: &ConfigSnapshot) -> Self {
        let resolver = ProviderResolver::from_mounts(&cfg.providers).expect("known providers");
        let mut services = Services::new();
        services.insert(std::sync::Arc::new(resolver));

        let snapshot = ConfigSnapshot {
            enable: vec![LayerName::new("relay")],
            providers: cfg.providers.clone(),
            ..Default::default()
        };
        let deps = LayerDeps { services, plugins: Default::default() };
        let composer = Composer::build(&snapshot, &deps).expect("passthrough config is valid");
        Self { composer }
    }

    /// Evaluate the plugin chain for a request → the terminal Action + the
    /// resolved chain. No execution, no server — the inside view, and the exact
    /// work the HTTP server does before executing.
    pub async fn evaluate(&self, req: &Request) -> Decision {
        let route = req.path.clone();

        // No composition for this route → no provider serves it → 404, and the
        // chain never runs.
        if self.composer.base_composition(&route).is_none() {
            return Decision {
                action: ReactiveAction::Reject {
                    status: StatusCode(404),
                    reason: Reason::new(format!("no provider serves {route}")),
                },
                chain: Vec::new(),
            };
        }

        let mut ctx = ActionContext::new(CallId::new(format!("call-{route}")), route);

        let executor = RecordingExecutor::new();
        Pipeline::new(self.composer.clone())
            .run(&mut ctx, &executor)
            .await
            .expect("passthrough chain runs");

        let recorded = executor.recorded();

        // The CHAIN is the request's PATH through the plugin DAG — the evaluated
        // Action sequence, in order — NOT the DAG's static shape. Its length is
        // the decision path: `[relay]` here; later `[auth]` (401), `[auth,
        // credential]` (no creds), or `[auth, credential, relay]` (forward).
        let mut chain: Vec<MiddlewareName> = Vec::new();
        for a in &recorded {
            let name = MiddlewareName::new(a.middleware);
            if chain.last() != Some(&name) {
                chain.push(name);
            }
        }

        // The terminal Action the path ended at (Forward / Reject / Fulfill).
        let action = recorded
            .into_iter()
            .find_map(|a| match a.kind {
                ActionKind::Reactive(r) if is_terminal(&r) => Some(r),
                _ => None,
            })
            .unwrap_or(ReactiveAction::Reject {
                status: StatusCode(500),
                reason: Reason::new("chain produced no terminal action"),
            });

        Decision { action, chain }
    }

    /// Evaluate, then EXECUTE the terminal Action — what the HTTP server does.
    /// A `Forward` relays through the `Forwarder` (pass a `RecordingForwarder`
    /// to assert the dial with no network).
    pub async fn serve(&self, req: &Request, forwarder: &dyn Forwarder) -> Response {
        match self.evaluate(req).await.action {
            ReactiveAction::Forward { upstream } => forwarder.forward(req, &upstream).await,
            ReactiveAction::Reject { status, reason } => {
                Response { status, body: BodyStream::text(reason.as_str()) }
            }
            other => Response {
                status: StatusCode(500),
                body: BodyStream::text(format!("chapter 1 produces only Forward/Reject, got {other:?}")),
            },
        }
    }
}

/// A terminal Action ends the chain (vs `RewriteCall`/`Continue`, which don't).
fn is_terminal(action: &ReactiveAction) -> bool {
    matches!(
        action,
        ReactiveAction::Forward { .. } | ReactiveAction::Reject { .. } | ReactiveAction::Fulfill { .. }
    )
}
