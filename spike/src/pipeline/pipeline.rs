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

    /// Run a call through the Pipeline. Resolves base composition at Stage 0,
    /// refines after Stage 2, freezes for Stages 3+.
    ///
    /// The Executor (Live or Recording) decides what happens to the Actions
    /// produced — see `executor.rs`.
    pub async fn run(
        &self,
        ctx: &mut ActionContext,
        executor: &dyn Executor,
    ) -> Result<PipelineOutcome> {
        // Phase 1: base composition from route. Per behavior.md the
        // composition is *precomputed* at gateway start; here we only
        // *look up* the Arc.
        let mut composition: Arc<Composition> = self
            .composer
            .base_composition(&ctx.route)
            .ok_or_else(|| anyhow::anyhow!("no composition for route '{}'", &ctx.route))?;

        let mut refined = false;
        for &stage in Stage::ALL {
            // Phase 2: refine once auth + scope have RUN (FINDING F23). The
            // trigger is the first Stage strictly after ScopeResolve, so
            // Identity/Tenant/Workspace are populated before we re-evaluate the
            // chain (e.g. drop rate-limit for a super-admin).
            if !refined && stage.priority() > Stage::ScopeResolve.priority() {
                composition = self.composer.refine(composition.clone(), ctx);
                refined = true;
            }

            // Generic fulfillment short-circuit: the Dispatch Stage *produces*
            // the response. If one already exists — a cache/replay/mock plugin
            // served it at an earlier Stage (PreDispatch) — there is nothing to
            // dispatch, so skip the whole Stage. No knowledge of any specific
            // plugin: the rule is purely "Dispatch makes the response; one is
            // already here." Post-dispatch Stages (response-stream, audit) still
            // run on the fulfilled response.
            if stage == Stage::Dispatch && ctx.unified_response.is_some() {
                continue;
            }

            for mw in composition.middlewares_at(stage) {
                // Verify declared Source dependencies are populated.
                if let Err(e) = verify_reads(mw.as_ref(), ctx) {
                    let outcome = executor.handle_error(mw.surface(), mw.name(), e);
                    if let ExecOutcome::Halt { status, reason } = outcome {
                        return Ok(PipelineOutcome { status, reason: Some(reason) });
                    }
                    continue;
                }

                // Invoke. Errors are handled per Surface (observability swallowed,
                // action halts the call — per properties.md → Limited blast radius).
                let actions = match mw.run(ctx).await {
                    Ok(a) => a,
                    Err(e) => {
                        let outcome = executor.handle_error(mw.surface(), mw.name(), e);
                        if let ExecOutcome::Halt { status, reason } = outcome {
                            return Ok(PipelineOutcome { status, reason: Some(reason) });
                        }
                        continue;
                    }
                };

                for action in &actions {
                    let outcome = executor.apply(ctx, action).await;
                    if let ExecOutcome::Halt { status, reason } = outcome {
                        // Still emit audit before returning — let any AuditEmit
                        // Middlewares fire on the partial state. Spike: skip.
                        return Ok(PipelineOutcome { status, reason: Some(reason) });
                    }
                }
            }
        }

        Ok(PipelineOutcome { status: StatusCode(200), reason: None })
    }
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
            Usage => ctx.usage.is_some(),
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
