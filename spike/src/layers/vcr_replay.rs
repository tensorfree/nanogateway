//! VCR Replay Layer — a **cache read**. (FINDING F16: VCR replay ≈ cache hit.)
//!
//! At Stage `PreDispatch` it looks up a `Cassette` by key:
//!   * **hit**  → emits `ReactiveAction::Fulfill { response }` — serves the
//!     stored response. The Pipeline then skips the Dispatch Stage generically
//!     (a response already exists); response-stream + audit still run.
//!   * **miss** → emits nothing; the call proceeds to real dispatch.
//!
//! It is *not* wired by excluding `dispatch-llm` from the composition (the old
//! design, which forced dispatch to know about VCR). Dispatch knows nothing;
//! this is just a fulfiller that runs before it.
//!
//! Cache key: `{tenant}/{label}` where label = the `vcr-cassette` tag. No tag →
//! no key → treated as a miss (the call dispatches normally).

use std::sync::Arc;

use async_trait::async_trait;

use crate::domain::names::{TagKey, TagValue};
use crate::pipeline::action::{Action, ActionKind, DelegationSource, ReactiveAction};
use crate::pipeline::context::{ActionContext, SourceKind};
use crate::pipeline::layer::{Capability, Layer};
use crate::pipeline::middleware::{Category, Middleware, Surface};
use crate::pipeline::stage::Stage;
use crate::vcr::cassette::CassetteKey;
use crate::vcr::store::FixtureStore;

pub struct VcrReplayLayer {
    pub store: Arc<dyn FixtureStore>,
}

impl Layer for VcrReplayLayer {
    fn name(&self) -> &'static str { "vcr-replay" }
    fn provides(&self) -> Vec<Capability> { vec![] }
    fn requires(&self) -> Vec<Capability> {
        vec![Capability::TARGET_RESOLVED, Capability::UNIFIED_CALL_READY]
    }
    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        vec![Arc::new(VcrReplayMiddleware { store: self.store.clone() })]
    }
    // No `applies_to_route` override: when enabled, the cache-read runs on every
    // route and decides per-call (hit/miss) at runtime — exactly like a cache.
}

struct VcrReplayMiddleware {
    store: Arc<dyn FixtureStore>,
}

#[async_trait]
impl Middleware for VcrReplayMiddleware {
    fn name(&self) -> &'static str { "vcr-replay" }
    fn stage(&self) -> Stage { Stage::PreDispatch }
    fn surface(&self) -> Surface { Surface::Action }
    fn category(&self) -> Category { Category::Dispatch }
    fn reads(&self) -> &'static [SourceKind] {
        &[SourceKind::Target, SourceKind::UnifiedCall]
    }

    async fn run(&self, ctx: &ActionContext) -> anyhow::Result<Vec<Action>> {
        // No label → no cache key → MISS (proceed to real dispatch).
        let Some(label) = cassette_label(ctx) else {
            return Ok(vec![]);
        };
        let tenant = ctx.tenant.as_ref().map(|t| &t.id);
        let key = CassetteKey::new(tenant, label.as_str());

        // MISS → emit nothing; the call dispatches normally.
        let Some(cassette) = self.store.get(&key).await? else {
            return Ok(vec![]);
        };

        // HIT. Drift-check: the inbound UnifiedCall must match the recorded one
        // (spike: equality on the typed value; real impl hashes the bytes). A
        // mismatch is a cache-integrity failure → loud, not a silent stale hit.
        let inbound = ctx.unified_call.as_ref().expect("unified-call read declared");
        if serde_json::to_value(inbound)? != serde_json::to_value(&cassette.request)? {
            anyhow::bail!(
                "vcr-replay: request changed since recording at {} (drift)",
                key
            );
        }

        // Serve the stored response — a fulfill short-circuit. Dispatch is then
        // skipped by the Pipeline (a response already exists); the dispatch
        // Layer never learns this happened.
        Ok(vec![Action {
            kind: ActionKind::Reactive(ReactiveAction::Fulfill { response: cassette.response }),
            delegation_source: DelegationSource::gateway_default("vcr.replay"),
            middleware: "vcr-replay",
        }])
    }
}

fn cassette_label(ctx: &ActionContext) -> Option<TagValue> {
    ctx.tags.get(&TagKey::new("vcr-cassette")).cloned()
}

#[cfg(test)]
mod tests {
    //! Unit tests for `VcrReplayMiddleware`. Uses a `MemoryFixtureStore` —
    //! no filesystem access. Proves the replay path is `fn(State) → Action`
    //! testable without any real upstream.

    use super::*;
    use crate::domain::names::TagValue;
    use crate::domain::unified::{Delta, UnifiedResponse};
    use crate::pipeline::test_fixtures::{llm_target, synthetic_context};
    use crate::vcr::cassette::{Cassette, CassetteMetadata};
    use crate::vcr::store::MemoryFixtureStore;
    use chrono::Utc;
    use std::collections::BTreeMap;

    fn middleware_with_seeded_cassette(label: &str, response: UnifiedResponse) -> (VcrReplayMiddleware, ActionContext) {
        let store: Arc<dyn FixtureStore> = Arc::new(MemoryFixtureStore::default());
        let mut ctx = synthetic_context(llm_target("claude@anthropic"));
        ctx.tags.insert(TagKey::new("vcr-cassette"), TagValue::new(label));
        let request = ctx.unified_call.clone().unwrap();
        let key = CassetteKey::new(ctx.tenant.as_ref().map(|t| &t.id), label);
        let cassette = Cassette {
            schema_version: Cassette::CURRENT_SCHEMA,
            key,
            recorded_at: Utc::now(),
            request,
            response,
            metadata: CassetteMetadata {
                target: ctx.target.as_ref().unwrap().key(),
                dimensions: BTreeMap::new(),
            },
        };
        // Seed the store synchronously via block_on.
        futures::executor::block_on(store.put(cassette)).unwrap();
        (VcrReplayMiddleware { store }, ctx)
    }

    #[tokio::test]
    async fn hit_fulfills_with_recorded_response() {
        let response = UnifiedResponse::Stream(vec![
            Delta { content: "one".into() },
            Delta { content: " two".into() },
        ]);
        let (mw, ctx) = middleware_with_seeded_cassette("test-label", response);
        let actions = mw.run(&ctx).await.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0].kind {
            ActionKind::Reactive(ReactiveAction::Fulfill {
                response: UnifiedResponse::Stream(deltas),
            }) => {
                assert_eq!(deltas.len(), 2);
                assert_eq!(deltas[0].content, "one");
            }
            other => panic!("expected Fulfill with Stream response, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn misses_silently_without_label() {
        // No vcr-cassette tag → no cache key → MISS (empty actions, the call
        // proceeds to real dispatch). A cache read never errors on a miss.
        let store: Arc<dyn FixtureStore> = Arc::new(MemoryFixtureStore::default());
        let ctx = synthetic_context(llm_target("claude@anthropic"));
        let mw = VcrReplayMiddleware { store };
        let actions = mw.run(&ctx).await.unwrap();
        assert!(actions.is_empty(), "missing label is a cache miss, not an error");
    }

    #[tokio::test]
    async fn misses_silently_when_no_cassette() {
        let store: Arc<dyn FixtureStore> = Arc::new(MemoryFixtureStore::default());
        let mut ctx = synthetic_context(llm_target("claude@anthropic"));
        ctx.tags.insert(TagKey::new("vcr-cassette"), TagValue::new("absent"));
        let mw = VcrReplayMiddleware { store };
        let actions = mw.run(&ctx).await.unwrap();
        assert!(actions.is_empty(), "no cassette is a cache miss, not an error");
    }

    #[tokio::test]
    async fn fails_loud_on_drift_when_request_changed() {
        let response = UnifiedResponse::Stream(vec![Delta { content: "x".into() }]);
        let (mw, mut ctx) = middleware_with_seeded_cassette("drift-test", response);
        // Mutate the in-flight UnifiedCall — the recorded one will no longer match.
        ctx.unified_call.as_mut().unwrap().messages[0].content = "DIFFERENT".into();
        let err = mw.run(&ctx).await.unwrap_err();
        assert!(err.to_string().contains("drift"));
    }
}

/// Self-registration (FINDING F18): the cache-read plugin owns its store wiring.
pub fn register(r: &mut crate::layers::LayerRegistry) {
    r.register("vcr-replay", |deps| {
        let store = deps.services.require::<crate::vcr::store::FixtureStoreHandle>()?;
        Ok(std::sync::Arc::new(VcrReplayLayer { store: store.0.clone() }) as std::sync::Arc<dyn crate::pipeline::layer::Layer>)
    });
}

// Link-time self-registration (FINDING F18): no central list names this layer.
inventory::submit! { crate::layers::LayerRegistrar(register) }
