//! Executor — applies Actions produced by Middlewares.
//!
//! Per properties.md → Simulation: **Action production is separate from
//! Action execution.** Middlewares produce Actions as values; an Executor
//! interprets them — the `RecordingExecutor` just records instead of executing.
//!
//! Two implementations:
//!   * `LiveExecutor` — applies ContextUpdate to the call's `ActionContext`,
//!     executes Reactive Actions on the call's outcome, executes Imperative
//!     Actions for real (audit write, session cancel, etc.).
//!   * `RecordingExecutor` — applies ContextUpdate (so downstream Middlewares
//!     run correctly), but records would-be Reactive + Imperative Actions
//!     without executing them. This is what a scenario run (and `audit-replay`)
//!     drives — assert the Actions with no execution, no server.
//!
//! Per properties.md → Limited blast radius: failure-mode discipline differs
//! by Surface. Observability Middleware panic → logged, call continues. Action
//! Middleware panic → halts current call only, no cascade to other calls.

use async_trait::async_trait;

use super::action::{Action, ActionKind, ContextUpdate, ImperativeAction, ReactiveAction};
use super::context::ActionContext;
use super::middleware::Surface;
use crate::domain::names::{Reason, StatusCode};

#[derive(Debug, Clone)]
pub enum ExecOutcome {
    /// Continue to the next Middleware / Stage.
    Continue,
    /// Halt the call. Set by Reject reactive Action or by a failing
    /// action-surface Middleware. Carries the status + reason for audit.
    Halt { status: StatusCode, reason: Reason },
}

#[async_trait]
pub trait Executor: Send + Sync {
    /// Apply an Action against the call's ActionContext + outcome.
    /// Returns Halt if the Action short-circuits the call.
    async fn apply(&self, ctx: &mut ActionContext, action: &Action) -> ExecOutcome;

    /// Drain recorded Actions for inspection (RecordingExecutor uses this;
    /// LiveExecutor returns empty).
    fn recorded(&self) -> Vec<Action> {
        Vec::new()
    }

    /// Handle a Middleware error per surface discipline.
    /// `Surface::Observability` → swallow; `Surface::Action` / `Both` → halt.
    fn handle_error(&self, surface: Surface, mw_name: &str, err: anyhow::Error) -> ExecOutcome {
        match surface {
            Surface::Observability => {
                eprintln!("[observability] {} threw — logging and continuing: {}", mw_name, err);
                ExecOutcome::Continue
            }
            Surface::Action | Surface::Both => ExecOutcome::Halt {
                status: StatusCode(500),
                reason: Reason::new(format!("{} failed: {}", mw_name, err)),
            },
        }
    }
}

/// Live executor: applies ContextUpdate to `ctx`, executes Imperative Actions for
/// real. It names no plugin — a plugin-defined effect (`ImperativeAction::Custom`)
/// performs itself; the executor just calls `perform()`.
#[derive(Default)]
pub struct LiveExecutor;

#[async_trait]
impl Executor for LiveExecutor {
    async fn apply(&self, ctx: &mut ActionContext, action: &Action) -> ExecOutcome {
        apply_context_update_inplace(ctx, &action.kind);
        match &action.kind {
            ActionKind::Context(_) => ExecOutcome::Continue,
            ActionKind::Reactive(r) => match r {
                ReactiveAction::Resolve { upstream, model } => {
                    // Ingress resolution: record where the call is bound + the
                    // model extracted from it. `relay` reads `upstream`; auth /
                    // routing / pricing read `model`. Resolution lives in ONE place.
                    ctx.upstream = Some(upstream.clone());
                    ctx.model = model.clone();
                    ExecOutcome::Continue
                }
                ReactiveAction::Reject { status, reason } => ExecOutcome::Halt {
                    status: *status,
                    reason: reason.clone(),
                },
                ReactiveAction::Fulfill { response } => {
                    // Cache/replay/mock served a response. Set it and continue;
                    // the Pipeline skips Dispatch because a response now exists.
                    ctx.unified_response = Some(response.clone());
                    ExecOutcome::Continue
                }
                ReactiveAction::RewriteCall(call) => {
                    ctx.unified_call = Some(call.clone());
                    ExecOutcome::Continue
                }
                ReactiveAction::Forward { upstream: _ } => {
                    // Terminal relay decision. Chapter 1's passthrough produces
                    // this directly (see `passthrough::decide`); wiring the live
                    // relay through the executor is a later chapter.
                    ExecOutcome::Continue
                }
                // Terminal like Fulfill: the recording is fetched by `serve`;
                // the chain skips dispatch (the upstream is never dialed).
                ReactiveAction::FetchRecording { .. } => ExecOutcome::Continue,
                ReactiveAction::Continue => ExecOutcome::Continue,
            },
            ActionKind::Imperative(imp) => {
                self.execute_imperative(imp).await;
                ExecOutcome::Continue
            }
        }
    }
}

impl LiveExecutor {
    pub fn new() -> Self {
        Self
    }

    async fn execute_imperative(&self, imp: &ImperativeAction) {
        match imp {
            ImperativeAction::EmitAudit(record) => {
                // Spike: just print the JSON. Real: ship to audit destination.
                println!(
                    "[audit] {}",
                    serde_json::to_string(record).unwrap_or_default()
                );
            }
            // Plugin-defined effect (cancel a session, call APIs, …) — it holds its
            // own deps and performs itself; the executor names nothing.
            ImperativeAction::Custom(effect) => {
                effect.perform().await;
            }
            ImperativeAction::PersistSession(_) => {
                // Spike: no-op.
            }
        }
    }
}

/// The executor for the DECISION path: applies ContextUpdate (so the chain can
/// proceed) but RECORDS Reactive + Imperative Actions instead of performing
/// them. This is what `Gateway::evaluate` runs — the request's path through the
/// plugin DAG with zero side effects and no server. (`serve` then executes the
/// terminal Action.)
pub struct RecordingExecutor {
    recorded: tokio::sync::Mutex<Vec<Action>>,
}

impl RecordingExecutor {
    pub fn new() -> Self {
        Self { recorded: tokio::sync::Mutex::new(Vec::new()) }
    }
}

impl Default for RecordingExecutor {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Executor for RecordingExecutor {
    async fn apply(&self, ctx: &mut ActionContext, action: &Action) -> ExecOutcome {
        apply_context_update_inplace(ctx, &action.kind);
        self.recorded.lock().await.push(action.clone());
        match &action.kind {
            ActionKind::Context(_) | ActionKind::Imperative(_) => ExecOutcome::Continue,
            ActionKind::Reactive(r) => match r {
                ReactiveAction::Resolve { upstream, model } => {
                    // Ingress resolution: record where the call is bound + the
                    // model extracted from it. `relay` reads `upstream`; auth /
                    // routing / pricing read `model`. Resolution lives in ONE place.
                    ctx.upstream = Some(upstream.clone());
                    ctx.model = model.clone();
                    ExecOutcome::Continue
                }
                ReactiveAction::Reject { status, reason } => ExecOutcome::Halt {
                    status: *status,
                    reason: reason.clone(),
                },
                ReactiveAction::Fulfill { response } => {
                    ctx.unified_response = Some(response.clone());
                    ExecOutcome::Continue
                }
                ReactiveAction::RewriteCall(call) => {
                    ctx.unified_call = Some(call.clone());
                    ExecOutcome::Continue
                }
                ReactiveAction::Forward { upstream: _ } => {
                    // Terminal relay decision. Chapter 1's passthrough produces
                    // this directly (see `passthrough::decide`); wiring the live
                    // relay through the executor is a later chapter.
                    ExecOutcome::Continue
                }
                // Terminal like Fulfill: the recording is fetched by `serve`;
                // the chain skips dispatch (the upstream is never dialed).
                ReactiveAction::FetchRecording { .. } => ExecOutcome::Continue,
                ReactiveAction::Continue => ExecOutcome::Continue,
            },
        }
    }

    fn recorded(&self) -> Vec<Action> {
        // try_lock is safe here for inspection after the run completes.
        self.recorded.try_lock().map(|g| g.clone()).unwrap_or_default()
    }
}

fn apply_context_update_inplace(ctx: &mut ActionContext, kind: &ActionKind) {
    if let ActionKind::Context(update) = kind {
        match update {
            ContextUpdate::Identity(identity) => ctx.identity = Some(identity.clone()),
            ContextUpdate::Workspace(workspace) => ctx.workspace = Some(workspace.clone()),
            ContextUpdate::Target(t) => ctx.target = Some(t.clone()),
            ContextUpdate::DispatchTarget(d) => ctx.dispatch_target = Some(d.clone()),
            ContextUpdate::Task(t) => ctx.task = Some(t.clone()),
            ContextUpdate::Session(s) => ctx.session = Some(s.clone()),
            ContextUpdate::TranslationVerdict(v) => ctx.translation_verdict = Some(v.clone()),
            ContextUpdate::AuthorizationDecision(d) => {
                ctx.authorization_decision = Some(d.clone())
            }
            ContextUpdate::UnifiedCall(c) => ctx.unified_call = Some(c.clone()),
            ContextUpdate::UnifiedResponse(r) => ctx.unified_response = Some(r.clone()),
            ContextUpdate::Usage(u) => ctx.usage = Some(*u),
            ContextUpdate::Annotation { key, value } => {
                ctx.annotations.insert(key.clone(), value.clone());
            }
            // Typed, non-core plugin state → the open Extensions map (F20). The
            // executor doesn't know the concrete type; it just stores the Arc.
            ContextUpdate::Extension(value) => ctx.extensions.set(value.clone()),
        }
    }
}
