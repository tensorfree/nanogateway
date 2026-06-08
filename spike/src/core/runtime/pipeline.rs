//! Pipeline runner — orchestrates Stages × Middlewares × Executor for a single call.
//!
//! Per behavior.md → "A Behavior view of the lifecycle": the Pipeline walks
//! Stage by Stage, invoking each composed Middleware in order, applying its
//! returned Actions via the Executor between calls.
//!
//! The two-phase composition resolution (base at Stage 0; refined after Stage 2)
//! happens here — this is the structural property from behavior.md → "Pipeline
//! composition is per-call resolved".

use std::sync::Arc;

use anyhow::Result;

use super::composer::{Composer, Composition};
use super::context::ActionContext;
use super::executor::{ExecOutcome, Executor};
use super::stage::Stage;
use crate::domain::names::{Reason, StatusCode};

pub struct Pipeline {
    composer: Composer,
}

#[derive(Debug, Clone)]
pub struct PipelineOutcome {
    pub status: StatusCode,
    pub reason: Option<Reason>,
}

impl Pipeline {
    pub fn new(composer: Composer) -> Self {
        Self { composer }
    }

    /// **Pre-effect pass** — Stages `Ingress..=Effect`: the decision path. Resolves
    /// the base composition at Stage 0, refines it after `ScopeResolve`, and runs every
    /// Stage *up to and including* Effect. Returns the **frozen (refined) composition**
    /// so the post-effect pass runs the EXACT same resolved chain — the gateway never
    /// re-resolves it. This is what `evaluate` runs (no answer exists yet).
    pub async fn run_pre_effect(
        &self,
        ctx: &mut ActionContext,
        executor: &dyn Executor,
    ) -> Result<(PipelineOutcome, Arc<Composition>)> {
        // Base composition from route (precomputed at gateway start; we look up the Arc).
        let base: Arc<Composition> = self
            .composer
            .base_composition(&ctx.route)
            .ok_or_else(|| anyhow::anyhow!("no composition for route '{}'", &ctx.route))?;

        // We iterate the composition's ACTUAL stages (its sorted `BTreeMap` keys), not a
        // hardcoded list — the Stage axis is open, so the lifecycle present is whatever
        // the composed Middlewares declare. Split at the refine boundary (after
        // scope-resolve), running only up to and including Effect; the post-effect pass
        // is separate. Keys are collected up front so `base` is free to move into `refine`.

        // Phase 1: Stages up to and including scope-resolve, from the base composition.
        let pre_scope: Vec<Stage> =
            base.by_stage.keys().copied().take_while(|s| *s <= Stage::SCOPE_RESOLVE).collect();
        for stage in pre_scope {
            if let Some(halt) = run_stage(&base, stage, ctx, executor).await {
                return Ok((halt, base));
            }
        }

        // Refine once auth + scope have RUN (FINDING F23): Identity/Tenant/Workspace are
        // populated, so we re-resolve the chain (e.g. drop rate-limit for a super-admin).
        // After this the composition is frozen for the rest of the call.
        let composition = self.composer.refine(base, ctx);

        // Phase 2: Stages strictly after scope-resolve, up to and including Effect.
        let post_scope: Vec<Stage> = composition
            .by_stage
            .keys()
            .copied()
            .filter(|s| *s > Stage::SCOPE_RESOLVE && *s <= Stage::EFFECT)
            .collect();
        for stage in post_scope {
            // Generic fulfillment short-circuit: Effect *produces* the response. If one
            // already exists — a cache/replay/mock plugin served it at an earlier Stage
            // (e.g. `Stage::FULFILL`) — there's nothing to effect, so skip Effect. The
            // rule names no plugin: "Effect makes the response; one is already here."
            if stage == Stage::EFFECT && (ctx.unified_response.is_some() || ctx.response_shortcut) {
                continue;
            }
            if let Some(halt) = run_stage(&composition, stage, ctx, executor).await {
                return Ok((halt, composition));
            }
        }

        Ok((PipelineOutcome { status: StatusCode(200), reason: None }, composition))
    }

    /// **Post-effect pass** — Stages strictly after Effect (`ResponseStream`,
    /// `AuditEmit`): the response-observing plane. Runs on the SAME resolved
    /// `composition` the pre-effect pass froze, with the collected answer now on
    /// `ctx.response`. This is the generic affordance `serve` drives at end-of-stream —
    /// it names no plugin; `usage` / `recorder` ride it like any other.
    pub async fn run_post_effect(
        &self,
        composition: &Composition,
        ctx: &mut ActionContext,
        executor: &dyn Executor,
    ) -> Result<PipelineOutcome> {
        let post_effect: Vec<Stage> =
            composition.by_stage.keys().copied().filter(|s| *s > Stage::EFFECT).collect();
        for stage in post_effect {
            if let Some(halt) = run_stage(composition, stage, ctx, executor).await {
                return Ok(halt);
            }
        }
        Ok(PipelineOutcome { status: StatusCode(200), reason: None })
    }
}

/// Run every Middleware at one Stage: verify reads, invoke, apply actions. Returns
/// `Some(outcome)` if the call halts here, `None` to continue. Shared by both passes
/// so the per-Stage discipline (Surface error handling, read verification) is identical
/// pre- and post-effect.
async fn run_stage(
    composition: &Composition,
    stage: Stage,
    ctx: &mut ActionContext,
    executor: &dyn Executor,
) -> Option<PipelineOutcome> {
    for mw in composition.middlewares_at(stage) {
        // Verify declared Source dependencies are populated.
        if let Err(e) = verify_reads(mw.as_ref(), ctx) {
            if let ExecOutcome::Halt { status, reason } = executor.handle_error(mw.surface(), mw.name(), e) {
                return Some(PipelineOutcome { status, reason: Some(reason) });
            }
            continue;
        }

        // Invoke. Errors are handled per Surface (observability swallowed,
        // action halts the call — per properties.md → Limited blast radius).
        let actions = match mw.run(ctx).await {
            Ok(a) => a,
            Err(e) => {
                if let ExecOutcome::Halt { status, reason } = executor.handle_error(mw.surface(), mw.name(), e) {
                    return Some(PipelineOutcome { status, reason: Some(reason) });
                }
                continue;
            }
        };

        for action in &actions {
            if let ExecOutcome::Halt { status, reason } = executor.apply(ctx, action).await {
                return Some(PipelineOutcome { status, reason: Some(reason) });
            }
        }
    }
    None
}

fn verify_reads(
    mw: &dyn super::middleware::Middleware,
    ctx: &ActionContext,
) -> Result<()> {
    use super::context::SourceKind::*;
    for kind in mw.reads() {
        let ok = match kind {
            Identity => ctx.identity.is_some(),
            Tenant => ctx.tenant.is_some(),
            Workspace => ctx.workspace.is_some(),
            Target => ctx.target.is_some(),
            DispatchTarget => ctx.dispatch_target.is_some(),
            UnifiedCall => ctx.unified_call.is_some(),
            UnifiedResponse => ctx.unified_response.is_some(),
            Task => ctx.task.is_some(),
            Session => ctx.session.is_some(),
            TranslationVerdict => ctx.translation_verdict.is_some(),
            AuthorizationDecision => ctx.authorization_decision.is_some(),
            Tags => true, // HashMap is always "populated" (possibly empty).
            Annotations => true,
        };
        if !ok {
            anyhow::bail!(
                "middleware '{}' declared dependency on Source '{:?}' which is not populated",
                mw.name(),
                kind
            );
        }
    }
    Ok(())
}
