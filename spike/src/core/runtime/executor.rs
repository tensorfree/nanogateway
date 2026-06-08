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

use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use super::action::{Action, ActionKind, ContextUpdate, ImperativeAction, ReactiveAction};
use super::context::ActionContext;
use super::middleware::Surface;
use crate::domain::names::{Reason, StatusCode};

/// A shared, append-only record of the Actions a run executed — the audit trail of
/// one pass. `LiveExecutor::recording` writes here while it performs; a caller (the
/// `serve` post-effect tee, the test harness) reads it back *after* the run, so the
/// chain runs **once** and the steps fall out of that single execution. Pushed-and-
/// released per action, never held across an `.await`, so a `std::sync::Mutex` is safe.
pub type StepLog = Arc<Mutex<Vec<Action>>>;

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
///
/// It optionally **records** every Action it applies into a shared [`StepLog`] (when
/// built with [`LiveExecutor::recording`]). That's how `serve` extracts what its
/// post-effect pass did *from the same run that performed it* — no second pass.
#[derive(Default)]
pub struct LiveExecutor {
    log: Option<StepLog>,
}

#[async_trait]
impl Executor for LiveExecutor {
    async fn apply(&self, ctx: &mut ActionContext, action: &Action) -> ExecOutcome {
        if let Some(log) = &self.log {
            // Poison-tolerant: never panic the request path on a poisoned observer lock.
            log.lock().unwrap_or_else(|p| p.into_inner()).push(action.clone());
        }
        // The one difference from `RecordingExecutor`: an Imperative effect is PERFORMED
        // (a plugin-defined effect runs, audit emits, …) rather than only recorded.
        if let ActionKind::Imperative(imp) = &action.kind {
            self.execute_imperative(imp).await;
        }
        apply_reactive_to_ctx(ctx, &action.kind)
    }
}

impl LiveExecutor {
    /// A performing executor that records nothing (production default path).
    pub fn new() -> Self {
        Self { log: None }
    }

    /// A performing executor that ALSO records every applied Action into `log` — so the
    /// caller can read back what this run did once it completes (one run, no replay).
    pub fn recording(log: StepLog) -> Self {
        Self { log: Some(log) }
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
    // A `std::sync::Mutex` — NOT tokio's: the guard is locked, pushed, and dropped
    // synchronously within `apply` (never held across an `.await`), so an async mutex
    // would be both unnecessary and the cause of the old lossy `try_lock` read.
    recorded: Mutex<Vec<Action>>,
}

impl RecordingExecutor {
    pub fn new() -> Self {
        Self { recorded: Mutex::new(Vec::new()) }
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
        // Records EVERY action (incl. Imperative) but performs none — the difference from
        // `LiveExecutor`. Poison-tolerant: never panic the request path.
        self.recorded.lock().unwrap_or_else(|p| p.into_inner()).push(action.clone());
        apply_reactive_to_ctx(ctx, &action.kind)
    }

    fn recorded(&self) -> Vec<Action> {
        // Read after the run completes. Poison-tolerant; never lossy (a plain `lock`, not
        // the old `try_lock` that could silently return an empty trace under contention).
        self.recorded.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

/// The in-`ctx` effects of an Action shared by BOTH executors: the `ContextUpdate` writes
/// and the Reactive *context* mutations (`Resolve` → upstream/model, `Fulfill`/`RewriteCall`
/// → response/call, `RewriteRequest` → mutate the outbound request, `Reject` → halt). The
/// ONLY thing that differs between Live and Recording is what they do with an *Imperative*
/// action (perform vs record) — so that stays in each `apply`. Extracted so a change to
/// reactive semantics — and the single `.expose()` secret-write — lives in ONE place, not
/// two parallel copies.
fn apply_reactive_to_ctx(ctx: &mut ActionContext, kind: &ActionKind) -> ExecOutcome {
    apply_context_update_inplace(ctx, kind);
    let ActionKind::Reactive(r) = kind else {
        // Context / Imperative carry no reactive control flow here.
        return ExecOutcome::Continue;
    };
    match r {
        ReactiveAction::Resolve { upstream, model } => {
            // Ingress resolution: record where the call is bound + the model extracted
            // from it. `relay` reads `upstream`; auth / routing / pricing read `model`.
            // Resolution lives in ONE place.
            ctx.upstream = Some(upstream.clone());
            ctx.model = model.clone();
            ExecOutcome::Continue
        }
        ReactiveAction::Reject { status, reason } => {
            ExecOutcome::Halt { status: *status, reason: reason.clone() }
        }
        ReactiveAction::Fulfill { response } => {
            // Cache/replay/mock served a response. Set it and continue; the Pipeline
            // skips Effect because a response now exists.
            ctx.unified_response = Some(response.clone());
            ExecOutcome::Continue
        }
        ReactiveAction::RewriteCall(call) => {
            ctx.unified_call = Some(call.clone());
            ExecOutcome::Continue
        }
        ReactiveAction::RewriteRequest { set_headers, remove_headers, set_body, source: _ } => {
            // Mutate the outbound request: strip the caller's inbound credential, inject the
            // gateway's upstream key, and/or replace the body (translation re-serializes the
            // call into the target's format). `serve` forwards the result. `.expose()` is the
            // ONE place a secret's plaintext is read — to put it on the wire, never a log.
            if let Some(req) = ctx.request.as_mut() {
                for name in remove_headers {
                    req.headers.remove(name);
                }
                for (name, value) in set_headers {
                    req.headers.set(name, value.expose());
                }
                if let Some(body) = set_body {
                    req.body = crate::domain::request::Body(body.clone());
                }
            }
            ExecOutcome::Continue
        }
        // A Shortcut terminal: an effector will fulfil it (`serve`) WITHOUT dialing, so
        // mark the response claimed → the pipeline skips Effect and `relay` never emits a
        // phantom `Forward`. Keeps the cassette-hit decision trace honest.
        ReactiveAction::FetchRecording { .. } => {
            ctx.response_shortcut = true;
            ExecOutcome::Continue
        }
        // Terminal relay decision (`serve` performs it via the `Forwarder`); a no-op. None
        // mutate ctx.
        ReactiveAction::Forward { .. } | ReactiveAction::Continue => ExecOutcome::Continue,
    }
}

fn apply_context_update_inplace(ctx: &mut ActionContext, kind: &ActionKind) {
    if let ActionKind::Context(update) = kind {
        match update {
            ContextUpdate::Identity(identity) => ctx.identity = Some(identity.clone()),
            ContextUpdate::DelegationChain(chain) => {
                ctx.delegation_chain = Some(chain.clone())
            }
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
            ContextUpdate::Annotation { key, value } => {
                ctx.annotations.insert(key.clone(), value.clone());
            }
            // Typed, non-core plugin state → the open Extensions map (F20). The
            // executor doesn't know the concrete type; it just stores the Arc.
            ContextUpdate::Extension(value) => ctx.extensions.set(value.clone()),
        }
    }
}
