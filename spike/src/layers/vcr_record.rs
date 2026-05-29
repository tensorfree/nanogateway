//! VCR Record Layer — saves the real response to a cassette.
//!
//! Pure observer at Stage `ResponseStream` (Surface::Observability). Real
//! dispatch runs unchanged; this Middleware reads `ctx.unified_response` and
//! `ctx.unified_call` and persists a `Cassette` to the store. Failure here
//! is logged but doesn't halt the call (observability rule from the docs).

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;

use crate::domain::names::{AnnotationKey, DimensionKey, DimensionValue, TagKey};
use crate::pipeline::action::{Action, ActionKind, ContextUpdate, DelegationSource};
use crate::pipeline::context::{ActionContext, SourceKind};
use crate::pipeline::layer::{Capability, Layer};
use crate::pipeline::middleware::{Category, Middleware, Surface};
use crate::pipeline::stage::Stage;
use crate::vcr::cassette::{Cassette, CassetteKey, CassetteMetadata};
use crate::vcr::store::FixtureStore;

pub struct VcrRecordLayer {
    pub store: Arc<dyn FixtureStore>,
}

impl Layer for VcrRecordLayer {
    fn name(&self) -> &'static str { "vcr-record" }
    fn provides(&self) -> Vec<Capability> { vec![] }
    fn requires(&self) -> Vec<Capability> {
        vec![Capability::TARGET_RESOLVED, Capability::UNIFIED_CALL_READY]
    }
    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        vec![Arc::new(VcrRecordMiddleware { store: self.store.clone() })]
    }
    // No `applies_to_route` override: when enabled, the cache-write observes
    // every response and persists it — a cache populating itself on misses.
}

struct VcrRecordMiddleware {
    store: Arc<dyn FixtureStore>,
}

#[async_trait]
impl Middleware for VcrRecordMiddleware {
    fn name(&self) -> &'static str { "vcr-record" }
    fn stage(&self) -> Stage { Stage::ResponseStream }
    fn surface(&self) -> Surface { Surface::Observability }
    fn category(&self) -> Category { Category::Observability }
    fn reads(&self) -> &'static [SourceKind] {
        &[SourceKind::Target, SourceKind::UnifiedCall, SourceKind::UnifiedResponse]
    }

    async fn run(&self, ctx: &ActionContext) -> anyhow::Result<Vec<Action>> {
        let label = ctx
            .tags
            .get(&TagKey::new("vcr-cassette"))
            .ok_or_else(|| {
                anyhow::anyhow!("vcr-record: `vcr-cassette` tag required for record mode")
            })?;
        let tenant = ctx.tenant.as_ref().map(|t| &t.id);
        let key = CassetteKey::new(tenant, label.as_str());

        let request = ctx.unified_call.clone().expect("unified-call read declared");
        let response = ctx
            .unified_response
            .clone()
            .ok_or_else(|| anyhow::anyhow!("vcr-record: no UnifiedResponse to record"))?;
        let target = ctx.target.as_ref().expect("target read declared");

        let mut dimensions: BTreeMap<DimensionKey, DimensionValue> = BTreeMap::new();
        if let Some(t) = &ctx.tenant {
            dimensions.insert(DimensionKey::new("tenant"), DimensionValue::new(t.id.0.clone()));
        }
        dimensions.insert(DimensionKey::new("target"), DimensionValue::new(target.key().0));

        let cassette = Cassette {
            schema_version: Cassette::CURRENT_SCHEMA,
            key: key.clone(),
            recorded_at: Utc::now(),
            request,
            response,
            metadata: CassetteMetadata {
                target: target.key(),
                dimensions,
            },
        };

        // vcr-record is Surface::Observability — it writes to an
        // observability sink (the FixtureStore). Per behavior.md → "How the
        // two governance surfaces attach": observability Middlewares are
        // allowed to write to their sinks; this is the analog of writing
        // to an OTel exporter. The Cassette persist happens synchronously
        // here because the streaming-aware recording needs to capture the
        // response before the call returns.
        self.store
            .put(cassette)
            .await
            .map_err(|e| anyhow::anyhow!("vcr-record: store put failed: {}", e))?;

        // Emit an Annotation so the audit envelope captures "a cassette was
        // recorded at this key" — observable in the recorded Action stream.
        Ok(vec![Action {
            kind: ActionKind::Context(ContextUpdate::Annotation {
                key: AnnotationKey::new("vcr.recorded"),
                value: serde_json::json!({ "cassette_key": key.as_str() }),
            }),
            delegation_source: DelegationSource::gateway_default("vcr.record"),
            middleware: "vcr-record",
        }])
    }
}

/// Self-registration (FINDING F18): the cache-write plugin owns its store wiring.
pub fn register(r: &mut crate::layers::LayerRegistry) {
    r.register("vcr-record", |deps| {
        let store = deps.services.require::<crate::vcr::store::FixtureStoreHandle>()?;
        Ok(std::sync::Arc::new(VcrRecordLayer { store: store.0.clone() }) as std::sync::Arc<dyn crate::pipeline::layer::Layer>)
    });
}

// Link-time self-registration (FINDING F18): no central list names this layer.
inventory::submit! { crate::layers::LayerRegistrar(register) }
