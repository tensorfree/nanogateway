//! OTEL — the `otel` plugin (Chapter 9): export each call as an OpenInference LLM span.
//!
//! A POST-EFFECT observability middleware that CONSUMES the canonical `UnifiedCall`/
//! `UnifiedResponse` the [`unified`](super::unified) plugin already produced — it does NOT
//! re-parse the wire bytes. It maps canonical → [`OpenInferenceSpan`] (ONE mapping serves every
//! provider, because the canonical shape is vendor-neutral) and hands the span to the
//! [`OtelService`] — the backend (console / OTLP / in-memory) decides what to do with it.
//!
//! `otel` REQUIRES the `core.unified-call-ready` capability, so configuring `[plugins.otel]`
//! **auto-enables `[plugins.unified]`** (declared plugin dependency → `registry.resolve_active`),
//! and the capability edge orders `unified` before `otel`. `serve` names nothing about OTEL; this
//! is one more middleware in the composed post-effect chain. Presence-enabled by `[plugins.otel]`.

use std::sync::Arc;

use async_trait::async_trait;

use crate::core::runtime::action::{
    Action, ActionKind, ContextUpdate, ImperativeAction, ImperativeEffect,
};
use crate::core::runtime::capability::Capability;
use crate::core::runtime::context::ActionContext;
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;
use crate::otel::{ConsoleOtelService, OpenInferenceSpan, OtelService};

/// The imperative effect that hands one span to the OTEL Service (the open `Custom` plane). Holds
/// its own service handle and performs itself; the executor names nothing.
#[derive(Debug)]
struct EmitSpan {
    service: Arc<dyn OtelService>,
    span: OpenInferenceSpan,
}

#[async_trait]
impl ImperativeEffect for EmitSpan {
    fn kind(&self) -> &'static str {
        "otel.span"
    }
    async fn perform(&self) {
        self.service.consume(self.span.clone());
    }
}

struct OtelMiddleware {
    service: Arc<dyn OtelService>,
}

#[async_trait]
impl Middleware for OtelMiddleware {
    fn name(&self) -> &'static str {
        "otel"
    }
    fn stage(&self) -> Stage {
        Stage::RESPONSE_STREAM // post-effect: runs after `unified` published the canonical state
    }
    fn requires(&self) -> Vec<Capability> {
        // Orders this after `unified` (which provides it). `unified` is auto-enabled by `otel`'s
        // declared dependency, so the capability is always present — this is purely for ordering.
        vec![Capability::UNIFIED_CALL_READY]
    }
    fn surface(&self) -> Surface {
        Surface::Observability // reads the canonical call, never blocks it
    }
    fn category(&self) -> Category {
        Category::Enrichment
    }

    async fn run(&self, ctx: &ActionContext) -> anyhow::Result<Vec<Action>> {
        // CONSUME the canonical shapes `unified` published — no wire re-parsing here. Absent
        // (e.g. a non-2xx answer `unified` didn't canonicalize, or a byte-blind target) → no span.
        // We read defensively rather than declaring `reads()`, so a call with no canonical answer
        // is simply un-spanned, never a chain error.
        let (Some(call), Some(answer)) =
            (ctx.unified_call.as_ref(), ctx.unified_response.as_ref())
        else {
            return Ok(vec![]);
        };
        let span = OpenInferenceSpan::from_unified(call, answer, ctx.model.as_ref());
        // TWO actions, like `usage`: put the span on the OPEN Extensions map (so the post-effect
        // trace shows it generically, by kind + JSON) AND hand it to the OTEL Service (the export).
        Ok(vec![
            Action::gateway(ActionKind::Context(ContextUpdate::Extension(Arc::new(span.clone()))), "otel"),
            Action::gateway(ActionKind::Imperative(ImperativeAction::Custom(Arc::new(EmitSpan {
                    service: Arc::clone(&self.service),
                    span,
                }))), "otel"),
        ])
    }
}

/// Self-registration (F18). The plugin owns its OTEL Service — the console backend by default (a
/// real OTLP/Phoenix collector is the same seam, swapped at the composition root). Constant
/// fingerprint (no plugin-specific config). No wire registry: the canonical parse is `unified`'s job.
pub fn register(r: &mut crate::plugins::PluginRegistry) {
    r.register(
        "otel",
        |_deps| {
            let service: Arc<dyn OtelService> = Arc::new(ConsoleOtelService);
            Ok(crate::plugins::PluginParts::middleware(Arc::new(OtelMiddleware { service })))
        },
        |_cfg| String::new(),
    );
    // `otel` consumes the canonical state `unified` publishes → auto-enable `unified` whenever
    // `otel` is configured. Generic dependency resolution; no hand-wiring in config.
    r.declare_dependencies("otel", &["unified"]);
}

inventory::submit! { crate::plugins::PluginRegistrar(register) }
