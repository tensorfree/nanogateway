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

use crate::cassette::{CassetteKey, Cassettes, CassettesHandle};
use crate::core::runtime::action::{Action, ActionKind, ContextUpdate, DelegationSource, ReactiveAction};
use crate::core::runtime::context::{ActionContext, SourceKind};
use crate::core::runtime::layer::{Capability, Layer};
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;
use crate::domain::names::AnnotationKey;

/// The request header that opts a call into record/replay; its value is the
/// cassette id. Absent → the recorder is a no-op for that call.
pub const HEADER_VCR: &str = "tensorzero-vcr";
/// The annotation the recorder leaves on a miss (read by `Gateway::serve`).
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

/// Self-registration (F18): the recorder reads the cassette store the gateway
/// injected; it never names a backend.
pub fn register(r: &mut crate::layers::LayerRegistry) {
    r.register("recorder", |deps| {
        let store = deps.services.require::<CassettesHandle>()?;
        Ok(Arc::new(RecorderLayer { store: store.0.clone() }) as Arc<dyn Layer>)
    });
}

inventory::submit! { crate::layers::LayerRegistrar(register) }
