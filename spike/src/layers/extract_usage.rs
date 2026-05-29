//! Extract-Usage Layer — the first link in the enrichment chain.
//!
//! Reads the response (wire-format-aware in real impl) and produces the
//! canonical `Usage { tokens_in, tokens_out, tokens_cached }`. Pure
//! observability — it doesn't change the call; it *attaches a fact* the
//! downstream `pricing` + `audit` Middlewares consume.
//!
//! This is the heart of the corrected abstraction: the pipeline's job is
//! **enrichment** (observe → attach metadata), not transformation. The
//! response body flows on unchanged; `Usage` is metadata alongside it.
//!
//! Ordering: this Layer *provides* `USAGE_EXTRACTED`, which `pricing`
//! *requires*. The Capability DAG therefore guarantees extract-usage runs
//! before pricing — even though both attach at the same Stage. Ordering by
//! dependency, not by name.

use std::sync::Arc;

use async_trait::async_trait;

use crate::domain::cost::Usage;
use crate::domain::unified::UnifiedResponse;
use crate::core::runtime::action::{Action, ActionKind, ContextUpdate, DelegationSource};
use crate::core::runtime::context::{ActionContext, SourceKind};
use crate::core::runtime::layer::{Capability, Layer};
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;

pub struct ExtractUsageLayer;

impl Layer for ExtractUsageLayer {
    fn name(&self) -> &'static str { "extract-usage" }
    fn provides(&self) -> Vec<Capability> { vec![Capability::USAGE_EXTRACTED] }
    fn requires(&self) -> Vec<Capability> { vec![] }
    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        vec![Arc::new(ExtractUsageMiddleware)]
    }
}

struct ExtractUsageMiddleware;

#[async_trait]
impl Middleware for ExtractUsageMiddleware {
    fn name(&self) -> &'static str { "extract-usage" }
    fn stage(&self) -> Stage { Stage::ResponseStream }
    fn surface(&self) -> Surface { Surface::Observability }
    fn category(&self) -> Category { Category::Enrichment }
    fn reads(&self) -> &'static [SourceKind] { &[SourceKind::UnifiedResponse] }

    async fn run(&self, ctx: &ActionContext) -> anyhow::Result<Vec<Action>> {
        // Wire-format-aware extraction. Real impl: each adapter knows where
        // its vendor reports token counts. Spike: read the Single's fields,
        // or estimate from stream length.
        let usage = match ctx.unified_response.as_ref() {
            Some(UnifiedResponse::Single(s)) => Usage {
                tokens_in: s.tokens_in,
                tokens_out: s.tokens_out,
                tokens_cached: 0,
            },
            Some(UnifiedResponse::Stream(deltas)) => {
                // Spike estimate: ~1 token per 4 chars of streamed content.
                let chars: usize = deltas.iter().map(|d| d.content.len()).sum();
                Usage {
                    tokens_in: 0,
                    tokens_out: (chars / 4) as u32,
                    tokens_cached: 0,
                }
            }
            None => Usage::default(),
        };

        Ok(vec![Action {
            kind: ActionKind::Context(ContextUpdate::Usage(usage)),
            delegation_source: DelegationSource::gateway_default("extract-usage.observe"),
            middleware: "extract-usage",
        }])
    }
}

/// Self-registration (FINDING F18): this plugin owns its own construction; the
/// core never names it. Listed once in `layers::registry()`.
pub fn register(r: &mut crate::layers::LayerRegistry) {
    r.register("extract-usage", |_deps| {
        Ok(std::sync::Arc::new(ExtractUsageLayer) as std::sync::Arc<dyn crate::core::runtime::layer::Layer>)
    });
}

// Link-time self-registration (FINDING F18): no central list names this layer.
inventory::submit! { crate::layers::LayerRegistrar(register) }
