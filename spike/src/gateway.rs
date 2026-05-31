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

use std::sync::Arc;

use crate::config::manager::ConfigSnapshot;
use crate::core::runtime::action::{Action, ActionKind, ReactiveAction};
use crate::core::runtime::composer::Composer;
use crate::core::runtime::context::ActionContext;
use crate::core::runtime::effector::{Annotations, Effector};
use crate::core::runtime::executor::{Executor, RecordingExecutor};
use crate::core::runtime::pipeline::Pipeline;
use crate::core::runtime::services::{Persistent, Services};
use crate::core::transport::forward::{BodyStream, Forwarder, Response};
use crate::domain::names::{CallId, LayerName, MiddlewareName, Reason, StatusCode};
use crate::domain::request::Request;
use crate::layers::LayerDeps;
use crate::providers::{ProviderMounts, ProviderResolver};

/// The outcome of evaluating the chain: the terminal Action, the resolved plugin
/// chain (the path), and the **final request** — the same request the chain ran
/// on, after any mutations (e.g. a credential plugin injecting a header). `serve`
/// forwards *this* request; the request is moved through, never cloned.
pub struct Decision {
    pub action: ReactiveAction,
    /// The request's evaluated path through the plugin DAG — the middleware
    /// *names* that fired, in order, ending at the terminal Action. A projection
    /// of [`Decision::steps`] (the names, de-duplicated). Cheap to assert when you
    /// only care *which* middlewares ran.
    pub chain: Vec<MiddlewareName>,
    /// The full **decision trace**: every Action the chain produced, in order,
    /// each tagged with the middleware that produced it (`Action::middleware`).
    /// This is the most precise view — not just *which* middleware ran but *what
    /// it decided* at its Stage: `auth` emits a `ContextUpdate::Identity{…}`
    /// ("who is calling"), a credential plugin emits `RewriteCall{…}` (inject the
    /// upstream key), `relay` emits the terminal `Forward{…}` / `Reject{…}`. A
    /// test (or a scenario) can assert the Action at any stage, not only the end.
    pub steps: Vec<Action>,
    pub request: Request,
    /// The annotations the chain left, carried to the execution-plane effectors
    /// (F33). `serve` passes these through opaquely — e.g. the recorder's effector
    /// reads its "record under this key" marker here. The executor reads none.
    pub annotations: Annotations,
}

/// The gateway: a `Composer` plus the shared infra the chain reads. Built from
/// config; rebuilt from a new config on hot reload.
pub struct Gateway {
    composer: Composer,
    /// The **persistent** plugin-state registry — created once, carried across
    /// reloads. Plugins lazily put state here (`get_or_insert`); the gateway names
    /// none of it — it's a generic `TypeId`-keyed bag. This is what lets a reload
    /// re-compose the chain without wiping plugin state (the recorder's store lives
    /// here, created and owned by the recorder, not the gateway).
    persistent: Persistent,
    /// The execution-plane effectors (F33) contributed by the enabled plugins.
    /// `serve` dispatches terminal Shortcuts + post-forward side effects to these,
    /// so the executor names no plugin (record/replay is an effector, not a branch).
    effectors: Vec<Arc<dyn Effector>>,
}

impl Gateway {
    /// Chapter-1 sugar: a passthrough serving these providers with vendor
    /// defaults. Panics on an invalid config — fine for the test/example
    /// constructors that hand in a known-good one.
    pub fn with_providers(keys: &[&str]) -> Self {
        Self::passthrough(ProviderMounts::defaults(keys.iter().copied()))
    }

    /// Chapter-1 sugar: a passthrough over these mounts. Just the mounts — no
    /// plugins; forwarding is the gateway's floor (see `from_config`).
    pub fn passthrough(providers: ProviderMounts) -> Self {
        let cfg = ConfigSnapshot { providers, ..Default::default() };
        Self::from_config(&cfg).expect("valid passthrough config")
    }

    /// Build the gateway from config — the one engine builder, the factory the
    /// config-event system calls. Returns `Err` on an invalid config (unknown
    /// provider, missing/circular Capability) — graceful validation, no panic.
    ///
    /// Forwarding is the floor, so it's implicit: with nothing in `enable`, the
    /// chain is just `relay` (a NoOp passthrough — the Chapter-1 one-liner).
    pub fn from_config(cfg: &ConfigSnapshot) -> anyhow::Result<Self> {
        // First build → a fresh persistent registry. A *reload* (below) carries
        // the prior generation's registry forward, so plugin state survives.
        Self::build(cfg, Persistent::new())
    }

    /// Rebuild from a new config, **carrying this generation's persistent plugin
    /// state forward**. A config reload re-composes the chain (fresh Layer
    /// instances) but must not wipe stateful plugins — so the gateway threads the
    /// same `Persistent` registry into the next generation, where each plugin finds
    /// its state via `get_or_insert` (FINDING F39). The hot-reload loop just calls
    /// `prev.reload(cfg)`; it names nothing about *what* is persisted — and neither
    /// does the gateway: the registry is a generic, type-keyed bag.
    pub fn reload(&self, cfg: &ConfigSnapshot) -> anyhow::Result<Self> {
        Self::build(cfg, self.persistent.clone())
    }

    /// Build a generation against the given persistent registry. Private: the only
    /// entry points are `from_config` (fresh) and `reload` (carry-forward).
    fn build(cfg: &ConfigSnapshot, persistent: Persistent) -> anyhow::Result<Self> {
        let resolver = ProviderResolver::from_mounts(&cfg.providers)?;

        let mut services = Services::new();
        services.insert(Arc::new(resolver));
        // The mounted providers, as a service — plugins that attach per-provider
        // (e.g. `auth` reading `[providers.<name>.plugins.auth]`) read them by
        // type. The gateway stays plugin-agnostic: generic config in, names no plugin.
        services.insert(Arc::new(cfg.providers.clone()));

        let deps = LayerDeps { services, persistent: persistent.clone(), plugins: cfg.plugins.clone() };

        // The active plugin set is DERIVED, never written as `enable`:
        //   * `resolve` + `relay` are the automatic floor (ingress → dispatch);
        //   * a plugin is on because its config block exists — `[plugins.<name>]`
        //     (global) or `[providers.<p>.plugins.<name>]` (scoped).
        // (`cfg.enable` is a low-level escape hatch the product never uses; the
        // governance fixtures drive the `Composer` directly with their own set.)
        let mut active: Vec<LayerName> = vec![LayerName::new("resolve"), LayerName::new("relay")];
        let configured = cfg
            .plugins
            .keys()
            .cloned()
            .chain(cfg.providers.iter().flat_map(|(_, m)| m.plugins.keys().cloned()))
            .chain(cfg.enable.iter().cloned());
        for layer in configured {
            if !active.contains(&layer) {
                active.push(layer);
            }
        }
        let snapshot = ConfigSnapshot { enable: active, ..cfg.clone() };
        let composer = Composer::build(&snapshot, &deps)?;
        // Collect the execution-plane effectors the enabled plugins contribute.
        let effectors = composer.effectors();
        Ok(Self { composer, persistent, effectors })
    }

    /// Evaluate the plugin chain for a request → the terminal Action + the
    /// resolved chain. No execution, no server — the inside view, and the exact
    /// work the HTTP server does before executing.
    pub async fn evaluate(&self, req: Request) -> Decision {
        let route = req.path.clone();

        // No composition for this route → no provider serves it → 404, and the
        // chain never runs. (The request is handed back untouched.)
        if self.composer.base_composition(&route).is_none() {
            return Decision {
                action: ReactiveAction::Reject {
                    status: StatusCode(404),
                    reason: Reason::new(format!("no provider serves {route}")),
                },
                chain: Vec::new(),
                steps: Vec::new(),
                request: req,
                annotations: Annotations::new(),
            };
        }

        // Move the request INTO the context — the chain is `func(ctx)->Action`
        // and may read or mutate it. No clone.
        let mut ctx = ActionContext::new(CallId::new(format!("call-{route}")), route);
        ctx.request = Some(req);

        let executor = RecordingExecutor::new();
        if let Err(e) = Pipeline::new(self.composer.clone()).run(&mut ctx, &executor).await {
            // A chain error (e.g. an unmet declared read) is a 500 — graceful,
            // never a panic on the request path.
            return Decision {
                action: ReactiveAction::Reject {
                    status: StatusCode(500),
                    reason: Reason::new(format!("chain error: {e}")),
                },
                chain: Vec::new(),
                steps: Vec::new(),
                request: ctx.request.take().expect("request was set"),
                annotations: Annotations::new(),
            };
        }

        // Single source of truth: the recorded Action stream. The terminal
        // ReactiveAction below IS the decision; the Pipeline's status outcome is
        // derived from the same Actions, so we don't read it here.
        // The full decision trace: every Action the chain produced, in order,
        // each tagged with its middleware. The single source of truth — `chain`
        // and the terminal `action` are both projections of it.
        let steps = executor.recorded();

        // The CHAIN is the request's PATH through the plugin DAG — the evaluated
        // Action sequence, in order — NOT the DAG's static shape. Its length is
        // the decision path: `[relay]` here; later `[auth]` (401), `[auth,
        // credential]` (no creds), or `[auth, credential, relay]` (forward).
        let mut chain: Vec<MiddlewareName> = Vec::new();
        for a in &steps {
            let name = MiddlewareName::new(a.middleware);
            if chain.last() != Some(&name) {
                chain.push(name);
            }
        }

        // The terminal Action the path ended at (Forward / Reject / Fulfill).
        let action = steps
            .iter()
            .find_map(|a| match &a.kind {
                ActionKind::Reactive(r) if is_terminal(r) => Some(r.clone()),
                _ => None,
            })
            .unwrap_or(ReactiveAction::Reject {
                status: StatusCode(500),
                reason: Reason::new("chain produced no terminal action"),
            });

        // Carry the chain's annotations to the execution plane (effectors read
        // what they own — e.g. the recorder's "record under this key" marker).
        let annotations = std::mem::take(&mut ctx.annotations);

        // Take the (possibly-mutated) request back out of the context — `serve`
        // forwards exactly this.
        let request = ctx.request.take().expect("request was set");
        Decision { action, chain, steps, request, annotations }
    }

    /// Evaluate, then EXECUTE the terminal Action — what the HTTP server does.
    /// A `Forward` relays the **final** request (after any chain mutation) through
    /// the `Forwarder` (pass a `RecordingForwarder` to assert the dial, no network).
    pub async fn serve(&self, req: Request, forwarder: &dyn Forwarder) -> Response {
        let decision = self.evaluate(req).await;
        match &decision.action {
            // Built-in: a rejection is just a status + reason on the wire.
            ReactiveAction::Reject { status, reason } => {
                Response { status: *status, body: BodyStream::text(reason.as_str()) }
            }
            // Built-in: dial the upstream, then let each effector observe the
            // response (e.g. the recorder tees it). `serve` names no plugin.
            ReactiveAction::Forward { upstream } => {
                let mut response = forwarder.forward(&decision.request, upstream).await;
                for effector in &self.effectors {
                    response = effector.after_forward(&decision.annotations, response).await;
                }
                response
            }
            // Every other terminal is a Shortcut owned by an effector (the
            // recorder's `FetchRecording` replay, a cache hit, …). Dispatch to the
            // first effector that fulfills it; a miss is a loud 500.
            action => {
                for effector in &self.effectors {
                    if let Some(response) = effector.fulfill(action).await {
                        return response;
                    }
                }
                Response {
                    status: StatusCode(500),
                    body: BodyStream::text(format!("no effector for terminal action: {action:?}")),
                }
            }
        }
    }
}

/// A terminal Action ends the chain (vs `RewriteCall`/`Continue`, which don't).
fn is_terminal(action: &ReactiveAction) -> bool {
    matches!(
        action,
        ReactiveAction::Forward { .. }
            | ReactiveAction::Reject { .. }
            | ReactiveAction::Fulfill { .. }
            | ReactiveAction::FetchRecording { .. }
    )
}
