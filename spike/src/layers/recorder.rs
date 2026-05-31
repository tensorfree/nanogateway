//! Recorder — record/replay as a chain plugin, on RAW bytes (stream or unary).
//!
//! This is what makes **LLM CI testing a capability of the gateway itself**:
//! record real calls against the model once, replay them deterministically in
//! CI — on the *same binary you ship*, no separate harness.
//!
//! It's a Shortcut plugin (F33), gated by the request: a call carrying the
//! `tensorzero-vcr: <cassette-id>` header is keyed by `(id, hash(request))`.
//!   * **HIT** → terminal `FetchRecording { key }` — `serve` returns the recorded
//!     bytes and the upstream is NEVER dialed (no parsing, no model call).
//!   * **MISS** → leave a "record under this key" annotation; the call forwards
//!     for real and `serve` tees the raw response into the cassette.
//!   * **no header** → no-op; a normal passthrough.
//!
//! Raw bytes only — no `UnifiedResponse`, wire-format-agnostic. The cassette
//! backend (`Cassettes`) is the shared store seam (cache / wire / translation
//! will reuse it).

use std::sync::Arc;

use async_trait::async_trait;

use serde::Deserialize;

use crate::cassette::{CassetteKey, Cassettes, CassettesHandle, FilesystemCassettes, MemoryCassettes, Recording};
use crate::core::runtime::action::{Action, ActionKind, ContextUpdate, DelegationSource, ReactiveAction};
use crate::core::runtime::context::{ActionContext, SourceKind};
use crate::core::runtime::effector::{Annotations, Effector};
use crate::core::runtime::layer::{Capability, Layer};
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;
use crate::core::transport::forward::{BodyStream, Response};
use crate::domain::names::{AnnotationKey, StatusCode};

/// The request header that opts a call into record/replay; its value is the
/// cassette id. Absent → the recorder is a no-op for that call.
pub const HEADER_VCR: &str = "tensorzero-vcr";
/// The annotation the recorder's middleware leaves on a MISS — read back by the
/// recorder's *effector* after the forward, to record under this key. Both halves
/// of the recorder share this contract; the executor never sees it.
pub const RECORD_KEY_ANNOTATION: &str = "recorder.record-key";

pub struct RecorderLayer {
    store: Arc<dyn Cassettes>,
}

impl Layer for RecorderLayer {
    fn name(&self) -> &'static str {
        "recorder"
    }
    fn provides(&self) -> Vec<Capability> {
        vec![]
    }
    fn requires(&self) -> Vec<Capability> {
        vec![]
    }
    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        vec![Arc::new(RecorderMiddleware { store: self.store.clone() })]
    }
    fn effector(&self) -> Option<Arc<dyn Effector>> {
        // The execution-plane half: replay a HIT, tee a MISS — sharing the store.
        Some(Arc::new(CassetteEffector { store: self.store.clone() }))
    }
}

/// The recorder's **effector** (execution plane). `serve` dispatches here, so it
/// never names cassettes: this fulfills a `FetchRecording` (replay from the store)
/// and tees a forwarded response into the store when the middleware marked a MISS.
struct CassetteEffector {
    store: Arc<dyn Cassettes>,
}

#[async_trait]
impl Effector for CassetteEffector {
    async fn fulfill(&self, action: &ReactiveAction) -> Option<Response> {
        let ReactiveAction::FetchRecording { key } = action else { return None };
        let key = CassetteKey::from_raw(key.as_str());
        Some(match self.store.get(&key).await {
            // Replay: the recorded chunks, re-streamed exactly — never dialing.
            Some(rec) => Response { status: rec.status, body: BodyStream::from_chunks(rec.body) },
            // A miss on replay is loud — never a silent upstream hit.
            None => Response {
                status: StatusCode(404),
                body: BodyStream::text(format!("no recording for {}", key.as_str())),
            },
        })
    }

    async fn after_forward(&self, annotations: &Annotations, response: Response) -> Response {
        // Record only if the middleware left the "record under this key" marker.
        let Some(key) = annotations
            .get(&AnnotationKey::new(RECORD_KEY_ANNOTATION))
            .and_then(|v| v.as_str())
        else {
            return response;
        };
        // Capture the response preserving chunk boundaries, store it, and re-stream
        // the same chunks back to the caller (a unary body is just one chunk).
        let status = response.status;
        let chunks = response.body.collect_chunks().await;
        self.store.put(CassetteKey::from_raw(key), Recording { status, body: chunks.clone() }).await;
        Response { status, body: BodyStream::from_chunks(chunks) }
    }
}

struct RecorderMiddleware {
    store: Arc<dyn Cassettes>,
}

#[async_trait]
impl Middleware for RecorderMiddleware {
    fn name(&self) -> &'static str {
        "recorder"
    }
    fn stage(&self) -> Stage {
        Stage::PreDispatch // before Dispatch: a HIT shortcuts the forward entirely
    }
    fn surface(&self) -> Surface {
        Surface::Action
    }
    fn category(&self) -> Category {
        Category::Dispatch
    }
    fn reads(&self) -> &'static [SourceKind] {
        &[] // reads ctx.request directly
    }

    async fn run(&self, ctx: &ActionContext) -> anyhow::Result<Vec<Action>> {
        // Gated by the request: no VCR header → not our business.
        let Some(req) = ctx.request.as_ref() else { return Ok(vec![]) };
        let Some(id) = req.headers.get(HEADER_VCR) else { return Ok(vec![]) };

        let key = CassetteKey::of(&id.0, req);
        let action = if self.store.get(&key).await.is_some() {
            // HIT → replay: serve the recording, never dial the upstream. The core
            // action carries the key as an opaque string; only this plugin (and
            // `serve`, executing it) knows it's a CassetteKey.
            ActionKind::Reactive(ReactiveAction::FetchRecording { key: key.as_str().to_string() })
        } else {
            // MISS → mark for recording; the call forwards and `serve` tees it.
            ActionKind::Context(ContextUpdate::Annotation {
                key: AnnotationKey::new(RECORD_KEY_ANNOTATION),
                value: serde_json::Value::String(key.as_str().to_string()),
            })
        };

        Ok(vec![Action {
            kind: action,
            delegation_source: DelegationSource::gateway_default("recorder"),
            middleware: "recorder",
        }])
    }
}

/// The recorder's config slice — picks the cassette **backend**. Read from
/// `[plugins.recorder]`; the *presence* of that block is what turns the recorder
/// on (no `enable` list anywhere). Default backend: in-memory.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RecorderConfig {
    #[serde(default)]
    pub backend: Backend,
}

/// Which `Cassettes` backend to instantiate. The interface is `Cassettes`; this
/// chooses the impl. A real S3/DB backend slots in here without touching the chain.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Backend {
    /// In-process (lost on restart) — the default.
    #[default]
    Memory,
    /// One JSON file per recording under `dir` (survives restarts).
    Filesystem { dir: String },
}

impl Backend {
    fn build(&self) -> Arc<dyn Cassettes> {
        match self {
            Backend::Memory => Arc::new(MemoryCassettes::default()),
            Backend::Filesystem { dir } => Arc::new(FilesystemCassettes::new(dir)),
        }
    }
}

/// Self-registration (F18): the recorder is on because its `[plugins.recorder]`
/// block exists; it reads that block to pick its backend and **owns** the store,
/// creating it once in the *persistent* registry (`get_or_insert`) so it survives
/// a hot reload (F39) — the gateway never creates or names it. Both halves of the
/// recorder (the chain middleware + the effector) share this one store.
pub fn register(r: &mut crate::layers::LayerRegistry) {
    r.register("recorder", |deps| {
        let cfg = deps.plugin_config::<RecorderConfig>("recorder")?.unwrap_or_default();
        let store = deps
            .persistent
            .get_or_insert::<CassettesHandle>(|| Arc::new(CassettesHandle(cfg.backend.build())));
        Ok(Arc::new(RecorderLayer { store: store.0.clone() }) as Arc<dyn Layer>)
    });
}

inventory::submit! { crate::layers::LayerRegistrar(register) }
