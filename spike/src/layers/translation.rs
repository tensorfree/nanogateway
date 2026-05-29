//! Translation Layer — bidirectional UnifiedCall ↔ WireFormat.
//!
//! Per the user's spike request: *"one 'unified' type that support the
//! translation layer (we need bidirectional Model <-> Unified)"*.
//!
//! Inbound: parse vendor Wire Format into UnifiedCall. Outbound: serialize
//! UnifiedCall into the picked Deployment's Wire Format. Symmetrically for
//! UnifiedResponse on the response path.
//!
//! Per targets.md → Translation: produces a `TranslationVerdict` (proceed /
//! proceed-with-degradation / reject-and-fall-back) recorded in audit. The
//! spike emits a trivial `Proceed` verdict; real impl would diff source +
//! target `CapabilityMatrix`es and surface fidelity gaps.

use std::sync::Arc;

use async_trait::async_trait;

use crate::domain::targets::TranslationVerdict;
use crate::core::runtime::action::{Action, ActionKind, ContextUpdate, DelegationSource};
use crate::core::runtime::context::{ActionContext, SourceKind};
use crate::core::runtime::layer::{Capability, Layer};
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;

pub struct TranslationLayer;

impl Layer for TranslationLayer {
    fn name(&self) -> &'static str { "translation" }
    fn provides(&self) -> Vec<Capability> { vec![Capability::UNIFIED_CALL_READY] }
    fn requires(&self) -> Vec<Capability> { vec![Capability::TARGET_RESOLVED] }
    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        vec![Arc::new(TranslationMiddleware)]
    }
}

struct TranslationMiddleware;

#[async_trait]
impl Middleware for TranslationMiddleware {
    fn name(&self) -> &'static str { "translation" }
    fn stage(&self) -> Stage { Stage::Translate }
    fn surface(&self) -> Surface { Surface::Action }
    fn category(&self) -> Category { Category::Transform }
    fn reads(&self) -> &'static [SourceKind] {
        &[SourceKind::Target, SourceKind::UnifiedCall]
    }

    async fn run(&self, _ctx: &ActionContext) -> anyhow::Result<Vec<Action>> {
        // Spike: assume the inbound parser (in `wire/`) already produced a
        // UnifiedCall before Stage 0; the Translate Stage just records the
        // TranslationVerdict shape. Real impl would diff capability matrices
        // and produce ProceedWithDegradation { gaps } where applicable.
        let verdict = TranslationVerdict::Proceed;

        Ok(vec![Action {
            kind: ActionKind::Context(ContextUpdate::TranslationVerdict(verdict)),
            delegation_source: DelegationSource::gateway_default("translation.proceed"),
            middleware: "translation",
        }])
    }
}

/// Self-registration (FINDING F18): this plugin owns its own construction; the
/// core never names it. Listed once in `layers::registry()`.
pub fn register(r: &mut crate::layers::LayerRegistry) {
    r.register("translation", |_deps| {
        Ok(std::sync::Arc::new(TranslationLayer) as std::sync::Arc<dyn crate::core::runtime::layer::Layer>)
    });
}

// Link-time self-registration (FINDING F18): no central list names this layer.
inventory::submit! { crate::layers::LayerRegistrar(register) }
