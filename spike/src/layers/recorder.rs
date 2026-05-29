//! Recorder — record/replay as ONE Shortcut plugin (FINDING F33; unifies the old
//! `vcr_record` + `vcr_replay`).
//!
//! Mode (`record` | `replay`) comes from `[plugins.recorder]`. It operates on
//! `UnifiedResponse`, so **req/response (`Single`) and SSE (`Stream`)** are one
//! code path. Keyed by `(label, run)` — the **run** lets the same call be
//! recorded many times and replayed deterministically (F32).
//!
//!   * **replay** — a **Shortcut**: look up `(label, run)`; HIT → terminal
//!     `Fulfill(recorded response)`, ending the decision (enrichment + audit
//!     still run on it). MISS → emit nothing; the call dispatches for real.
//!   * **record** — observe-and-write: pass through, persist the real response.
//!
//! Backend = the shared `FixtureStore` (disk or memory — one backend of the
//! cache/store seam).

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use serde::Deserialize;

use crate::domain::names::{AnnotationKey, DimensionKey, DimensionValue, TagKey};
use crate::core::runtime::action::{Action, ActionKind, ContextUpdate, DelegationSource, ReactiveAction};
use crate::core::runtime::context::{ActionContext, SourceKind};
use crate::core::runtime::layer::{Capability, Layer};
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;
use crate::vcr::cassette::{Cassette, CassetteKey, CassetteMetadata};
use crate::vcr::store::FixtureStore;

/// Record (write) or replay (read). From `[plugins.recorder] mode = "…"`.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    #[default]
    Replay,
    Record,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct RecorderConfig {
    #[serde(default)]
    pub mode: Mode,
}

pub struct RecorderLayer {
    pub store: Arc<dyn FixtureStore>,
    pub mode: Mode,
}

impl Layer for RecorderLayer {
    fn name(&self) -> &'static str {
        "recorder"
    }
    fn provides(&self) -> Vec<Capability> {
        vec![]
    }
    fn requires(&self) -> Vec<Capability> {
        vec![Capability::TARGET_RESOLVED, Capability::UNIFIED_CALL_READY]
    }
    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        // The mode picks the shape: a replay Shortcut, or a record observer.
        match self.mode {
            Mode::Replay => vec![Arc::new(ReplayMiddleware { store: self.store.clone() })],
            Mode::Record => vec![Arc::new(RecordMiddleware { store: self.store.clone() })],
        }
    }
}

/// The cassette label (the caller's stable identity for this call).
fn label(ctx: &ActionContext) -> Option<String> {
    ctx.tags.get(&TagKey::new("vcr-cassette")).map(|v| v.0.clone())
}

/// The run id — defaults to `default` (F32). The same call across runs records
/// a distribution of responses; replay is deterministic per run.
fn run(ctx: &ActionContext) -> String {
    ctx.tags.get(&TagKey::new("vcr-run")).map(|v| v.0.clone()).unwrap_or_else(|| "default".to_string())
}

fn key(ctx: &ActionContext, label: &str) -> CassetteKey {
    CassetteKey::new(ctx.tenant.as_ref().map(|t| &t.id), label, &run(ctx))
}

// ── replay: the Shortcut ─────────────────────────────────────────────────────

struct ReplayMiddleware {
    store: Arc<dyn FixtureStore>,
}

#[async_trait]
impl Middleware for ReplayMiddleware {
    fn name(&self) -> &'static str {
        "recorder-replay"
    }
    fn stage(&self) -> Stage {
        Stage::PreDispatch
    }
    fn surface(&self) -> Surface {
        Surface::Action
    }
    fn category(&self) -> Category {
        Category::Dispatch
    }
    fn reads(&self) -> &'static [SourceKind] {
        &[SourceKind::Target, SourceKind::UnifiedCall]
    }

    async fn run(&self, ctx: &ActionContext) -> anyhow::Result<Vec<Action>> {
        let Some(label) = label(ctx) else {
            return Ok(vec![]); // no label → no key → miss → real dispatch
        };
        let key = key(ctx, &label);
        let Some(cassette) = self.store.get(&key).await? else {
            return Ok(vec![]); // cache miss → proceed to real dispatch
        };
        // Drift: the inbound call must match what was recorded (integrity).
        // Show BOTH requests so the offending field (a stray UUID, a timestamp)
        // is visible — never serve a stale hit on a request that changed.
        let inbound = ctx.unified_call.as_ref().expect("unified-call read declared");
        let inbound_json = serde_json::to_value(inbound)?;
        let recorded_json = serde_json::to_value(&cassette.request)?;
        if inbound_json != recorded_json {
            anyhow::bail!(
                "recorder: request changed since recording at {} (drift)\n  recorded: {}\n  inbound:  {}",
                key,
                recorded_json,
                inbound_json
            );
        }
        // HIT → terminal Fulfill (the Shortcut). Enrichment + audit still run.
        Ok(vec![Action {
            kind: ActionKind::Reactive(ReactiveAction::Fulfill { response: cassette.response }),
            delegation_source: DelegationSource::gateway_default("recorder.replay"),
            middleware: "recorder-replay",
        }])
    }
}

// ── record: observe + write ──────────────────────────────────────────────────

struct RecordMiddleware {
    store: Arc<dyn FixtureStore>,
}

#[async_trait]
impl Middleware for RecordMiddleware {
    fn name(&self) -> &'static str {
        "recorder-record"
    }
    fn stage(&self) -> Stage {
        Stage::ResponseStream
    }
    fn surface(&self) -> Surface {
        Surface::Observability
    }
    fn category(&self) -> Category {
        Category::Observability
    }
    fn reads(&self) -> &'static [SourceKind] {
        &[SourceKind::Target, SourceKind::UnifiedCall, SourceKind::UnifiedResponse]
    }

    async fn run(&self, ctx: &ActionContext) -> anyhow::Result<Vec<Action>> {
        let Some(label) = label(ctx) else {
            return Ok(vec![]); // nothing to key the recording by
        };
        let key = key(ctx, &label);
        let request = ctx.unified_call.clone().expect("unified-call read declared");
        let response = ctx
            .unified_response
            .clone()
            .ok_or_else(|| anyhow::anyhow!("recorder: no UnifiedResponse to record"))?;
        let target = ctx.target.as_ref().expect("target read declared");

        let mut dimensions: BTreeMap<DimensionKey, DimensionValue> = BTreeMap::new();
        if let Some(t) = &ctx.tenant {
            dimensions.insert(DimensionKey::new("tenant"), DimensionValue::new(t.id.0.clone()));
        }
        dimensions.insert(DimensionKey::new("target"), DimensionValue::new(target.key().0));

        self.store
            .put(Cassette {
                schema_version: Cassette::CURRENT_SCHEMA,
                key: key.clone(),
                recorded_at: Utc::now(),
                request,
                response,
                metadata: CassetteMetadata { target: target.key(), dimensions },
            })
            .await
            .map_err(|e| anyhow::anyhow!("recorder: store put failed: {}", e))?;

        Ok(vec![Action {
            kind: ActionKind::Context(ContextUpdate::Annotation {
                key: AnnotationKey::new("recorder.recorded"),
                value: serde_json::json!({ "cassette_key": key.as_str() }),
            }),
            delegation_source: DelegationSource::gateway_default("recorder.record"),
            middleware: "recorder-record",
        }])
    }
}

/// Self-registration (F18): one plugin, mode picks record vs replay.
pub fn register(r: &mut crate::layers::LayerRegistry) {
    r.register("recorder", |deps| {
        let cfg: RecorderConfig = deps.plugin_config("recorder")?.unwrap_or_default();
        let store = deps.services.require::<crate::vcr::store::FixtureStoreHandle>()?;
        Ok(std::sync::Arc::new(RecorderLayer { store: store.0.clone(), mode: cfg.mode })
            as std::sync::Arc<dyn crate::core::runtime::layer::Layer>)
    });
}

inventory::submit! { crate::layers::LayerRegistrar(register) }
