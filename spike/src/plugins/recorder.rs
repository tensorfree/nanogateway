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

use crate::cassette::{CassetteKey, Cassettes, FilesystemCassettes, MemoryCassettes, Recording};
use crate::core::runtime::action::{
    Action, ActionKind, ContextUpdate, ImperativeAction, ImperativeEffect,
    ReactiveAction,
};
use crate::core::runtime::context::{ActionContext, SourceKind};
use crate::core::runtime::effector::Effector;
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;
use crate::core::transport::forward::{BodyStream, Response};
use crate::domain::names::{AnnotationKey, PluginName, StatusCode};

/// The request header that opts a call into record/replay; its value is the
/// cassette id. Absent → the recorder is a no-op for that call.
pub const HEADER_VCR: &str = "tensorzero-vcr";
/// The annotation the recorder's middleware leaves on a MISS — read back by the
/// recorder's *effector* after the forward, to record under this key. Both halves
/// of the recorder share this contract; the executor never sees it.
pub const RECORD_KEY_ANNOTATION: &str = "recorder.record-key";

/// Response headers a stored cassette keeps. Replay only needs the content type (to tell
/// an SSE stream from a unary JSON body); the body is re-streamed, so length/encoding are
/// recomputed. Everything else the provider sends is either volatile (`date`, `cf-ray`,
/// `request-id`, the `ratelimit-*` family) or sensitive (`set-cookie`, `anthropic-
/// organization-id`) and has no place in a reviewed, committed fixture. An ALLOWLIST, so a
/// header a future provider adds is dropped by default rather than leaking into git.
const CASSETTE_HEADER_ALLOWLIST: &[&str] = &["content-type"];

/// The recorder's **effector** (execution plane) — now only the REPLAY half. `serve`
/// dispatches a terminal `FetchRecording` here; it serves the stored bytes without
/// dialing. The RECORD half migrated onto the generic post-effect plane (below) —
/// there is no second `after_forward` tee; `serve` tees once and the record middleware
/// rides that, exactly like `usage`.
struct CassetteEffector {
    store: Arc<dyn Cassettes>,
}

#[async_trait]
impl Effector for CassetteEffector {
    async fn fulfill(&self, action: &ReactiveAction) -> Option<Response> {
        let ReactiveAction::FetchRecording { key } = action else { return None };
        let key = CassetteKey::from_raw(key.as_str());
        Some(match self.store.get(&key).await {
            // Replay: the recorded status, headers, and chunks — re-streamed
            // exactly as they came back, never dialing.
            Some(rec) => Response {
                status: rec.status,
                headers: rec.headers,
                body: BodyStream::from_chunks(rec.body),
            },
            // A miss on replay is loud — never a silent upstream hit.
            None => Response::unary(
                StatusCode(404),
                format!("no recording for {}", key.as_str()).into_bytes(),
            ),
        })
    }
}

/// The imperative effect that stores one recording (the open `Custom` plane, F33).
/// Holds its own store; performs itself at EOF. The recording is held in an
/// `Option` and **moved** into the store on `perform` (which fires once) — so the
/// buffered body is copied out of `ctx` exactly once, never re-cloned here. `Debug`
/// by hand — `dyn Cassettes` isn't `Debug`.
struct StoreRecording {
    store: Arc<dyn Cassettes>,
    key: CassetteKey,
    recording: std::sync::Mutex<Option<Recording>>,
}

impl std::fmt::Debug for StoreRecording {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreRecording").field("key", &self.key).finish()
    }
}

#[async_trait]
impl ImperativeEffect for StoreRecording {
    fn kind(&self) -> &'static str {
        "recorder.store"
    }
    async fn perform(&self) {
        // Take the buffer (perform runs once) — move it into the store, no copy.
        let Some(recording) = self.recording.lock().unwrap_or_else(|p| p.into_inner()).take() else {
            return;
        };
        self.store.put(self.key.clone(), recording).await;
    }
}

/// The RECORD half, as a **post-effect middleware** on the generic plane. It reads
/// the collected answer off `ctx.response` (set by `serve`'s single tee at EOF) and the
/// "record under this key" marker the PreEffect half left on a MISS, and emits a
/// store effect. No `after_forward`, no second tee — it rides the same `ResponseStream`
/// plane as `usage`. Observability surface: it never blocks the answer.
struct RecorderRecordMiddleware {
    store: Arc<dyn Cassettes>,
}

#[async_trait]
impl Middleware for RecorderRecordMiddleware {
    fn name(&self) -> &'static str {
        "recorder"
    }
    fn stage(&self) -> Stage {
        Stage::RESPONSE_STREAM
    }
    fn surface(&self) -> Surface {
        Surface::Observability
    }
    fn category(&self) -> Category {
        Category::Observability
    }
    fn reads(&self) -> &'static [SourceKind] {
        &[] // reads ctx.response + ctx.annotations directly
    }

    async fn run(&self, ctx: &ActionContext) -> anyhow::Result<Vec<Action>> {
        // Only if the PreEffect half marked a MISS ("record under this key").
        let Some(key) = ctx
            .annotations
            .get(&AnnotationKey::new(RECORD_KEY_ANNOTATION))
            .and_then(|v| v.as_str())
        else {
            return Ok(vec![]);
        };
        let Some(resp) = ctx.response.as_ref() else { return Ok(vec![]) };
        // Record SUCCESS only — a transient 5xx/429 must never become a canonical
        // fixture that replays the error forever. Same discipline as before.
        if !(200..300).contains(&resp.status.0) {
            return Ok(vec![]);
        }
        // The recording keeps chunk boundaries (faithful replay) — `serve` accumulated
        // them into `ctx.response.chunks`. Headers are scrubbed to the allowlist: a
        // committed cassette must be deterministic and secret-free, so we keep only what
        // replay needs (the content type — SSE vs JSON) and drop everything else the
        // provider sent (volatile: date / cf-ray / request-id / ratelimit-*; sensitive:
        // set-cookie / org-id). Allowlist, so a new provider header is dropped by default.
        let headers = resp
            .headers
            .iter()
            .filter(|(k, _)| CASSETTE_HEADER_ALLOWLIST.iter().any(|a| k.eq_ignore_ascii_case(a)))
            .collect();
        let recording = Recording { status: resp.status, headers, body: resp.chunks.clone() };
        Ok(vec![Action::gateway(ActionKind::Imperative(ImperativeAction::Custom(Arc::new(StoreRecording {
                store: Arc::clone(&self.store),
                key: CassetteKey::from_raw(key),
                recording: std::sync::Mutex::new(Some(recording)),
            }))), "recorder")])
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
        Stage::FULFILL // before Effect: a HIT shortcuts the forward entirely
    }
    fn surface(&self) -> Surface {
        Surface::Action
    }
    fn category(&self) -> Category {
        Category::Effect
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

        Ok(vec![Action::gateway(action, "recorder")])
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
/// block exists; it reads that block to pick its backend and **owns** the store.
/// The store lives in the recorder INSTANCE — and because hot reload reuses the
/// instance whenever the recorder's config is unchanged (F39), the store survives
/// a reload with no side-bag: a plugin owns its own state. Both halves of the
/// recorder (the chain Middleware + the Effector) share this one store.
pub fn register(r: &mut crate::plugins::PluginRegistry) {
    r.register(
        "recorder",
        |deps| {
            // Presence-enabled with an OPTIONAL setting: the `[plugins.recorder]`
            // block exists (that's why we're building), and `backend` defaults to
            // in-memory — a fully WORKING recorder, not a no-op.
            let cfg = deps.plugin_config::<RecorderConfig>("recorder")?.unwrap_or_default();
            let store = cfg.backend.build();
            Ok(crate::plugins::PluginParts {
                middlewares: vec![
                    // PreEffect: HIT → replay shortcut; MISS → mark for recording.
                    Arc::new(RecorderMiddleware { store: Arc::clone(&store) }),
                    // ResponseStream: on a marked MISS, store the collected answer.
                    Arc::new(RecorderRecordMiddleware { store: Arc::clone(&store) }),
                ],
                // Execution plane: only the replay (fulfill) half remains an effector.
                effectors: vec![Arc::new(CassetteEffector { store })],
                routes: vec![],
                ..Default::default()
            })
        },
        // The recorder depends only on its own `[plugins.recorder]` block — change
        // the backend and the store must be rebuilt; leave it and the instance
        // (cassettes and all) is reused across a reload.
        |cfg| serde_json::to_string(&cfg.plugins.get(&PluginName::new("recorder"))).unwrap_or_default(),
    );
}

inventory::submit! { crate::plugins::PluginRegistrar(register) }
