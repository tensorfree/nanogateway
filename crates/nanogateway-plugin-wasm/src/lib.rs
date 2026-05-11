//! WASM-sandboxed plugin loader — proof-of-concept Tier 3b.
//!
//! Loads a `.wasm` module via `wasmtime`. Provides a tiny host ABI:
//! - **Imports** the guest can call: `nanogateway.add_header(name_ptr,
//!   name_len, value_ptr, value_len)`.
//! - **Exports** the host calls: `on_request(path_ptr, path_len) -> i32`
//!   plus the standard `alloc(size) -> ptr` so the host can place the
//!   request path into the guest's linear memory before invoking
//!   `on_request`.
//!
//! Returns `0` to continue, `1` to reject with HTTP 403. Same shape as
//! the native dynamic-loading demo so plugin authors can target either
//! environment with minimal API drift.
//!
//! **Demo, not production.** Real Tier 3b should use the **proxy-wasm**
//! ABI (the de facto standard from Envoy / Istio) so customer plugins
//! work across multiple gateway implementations. This crate ships a
//! purpose-built ABI to demonstrate the wasmtime integration end-to-end
//! in ~200 LOC; the proxy-wasm port lands in v2.1.

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use nanogateway_plugin::{Decision, Phase, Plugin, RequestCtx, ResponseBody};
use thiserror::Error;
use tokio::sync::Mutex;
use wasmtime::{Caller, Engine, Linker, Memory, Module, Store, TypedFunc};

#[derive(Debug, Error)]
pub enum WasmLoadError {
    #[error("failed to read WASM module from `{path}`: {source}")]
    Read {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to compile WASM module: {0}")]
    Compile(#[source] wasmtime::Error),
    #[error("failed to instantiate WASM module: {0}")]
    Instantiate(#[source] wasmtime::Error),
    #[error("WASM module missing required export `{0}`")]
    MissingExport(&'static str),
}

/// Per-instance state the host attaches to each WASM call. Header
/// injections from the guest land here; the loader sweeps them onto the
/// `RequestCtx::request.headers` after the call returns.
struct CallState {
    pending_headers: Vec<(Vec<u8>, Vec<u8>)>,
}

pub struct WasmPlugin {
    id: String,
    engine: Engine,
    module: Module,
    linker: Linker<CallState>,
}

impl WasmPlugin {
    /// Compile a `.wasm` file from disk. The compilation result is
    /// cached on the [`WasmPlugin`]; per-request instantiation is cheap
    /// (microseconds for small modules).
    pub fn load(plugin_id: impl Into<String>, path: &Path) -> Result<Arc<Self>, WasmLoadError> {
        let bytes = std::fs::read(path).map_err(|source| WasmLoadError::Read {
            path: path.display().to_string(),
            source,
        })?;
        let engine = Engine::default();
        let module = Module::from_binary(&engine, &bytes).map_err(WasmLoadError::Compile)?;
        let mut linker: Linker<CallState> = Linker::new(&engine);

        // Host function: `nanogateway.add_header(name_ptr, name_len,
        // value_ptr, value_len)`. The guest writes into its own linear
        // memory, then calls us with offsets; we read back and stash for
        // the loader to apply after the call.
        linker
            .func_wrap(
                "nanogateway",
                "add_header",
                |mut caller: Caller<'_, CallState>,
                 name_ptr: u32,
                 name_len: u32,
                 value_ptr: u32,
                 value_len: u32| {
                    let Some(memory) = caller.get_export("memory").and_then(|e| e.into_memory())
                    else {
                        tracing::warn!("WASM plugin called add_header but exports no `memory`");
                        return;
                    };
                    let data = memory.data(&caller);
                    let (Some(name), Some(value)) = (
                        slice_or_log(data, name_ptr, name_len, "add_header name"),
                        slice_or_log(data, value_ptr, value_len, "add_header value"),
                    ) else {
                        return;
                    };
                    let (name, value) = (name.to_vec(), value.to_vec());
                    caller.data_mut().pending_headers.push((name, value));
                },
            )
            .map_err(WasmLoadError::Instantiate)?;

        Ok(Arc::new(Self {
            id: plugin_id.into(),
            engine,
            module,
            linker,
        }))
    }
}

fn slice_or_log<'a>(data: &'a [u8], ptr: u32, len: u32, label: &str) -> Option<&'a [u8]> {
    let start = ptr as usize;
    let end = start.checked_add(len as usize)?;
    if end > data.len() {
        tracing::warn!(label, "WASM {label}: out-of-bounds memory slice");
        return None;
    }
    Some(&data[start..end])
}

const PHASES: &[Phase] = &[Phase::PostAuth];

#[async_trait]
impl Plugin for WasmPlugin {
    fn id(&self) -> &str {
        &self.id
    }

    fn phases(&self) -> &[Phase] {
        PHASES
    }

    async fn on_request(&self, ctx: &mut RequestCtx, _phase: Phase) -> Decision {
        // Per-request instance + store. wasmtime instances are cheap;
        // sharing one across requests would force synchronization on
        // the guest's memory which would be both fragile and slow.
        let mut store = Store::new(
            &self.engine,
            CallState {
                pending_headers: Vec::new(),
            },
        );
        let instance = match self.linker.instantiate(&mut store, &self.module) {
            Ok(i) => i,
            Err(err) => {
                tracing::error!(plugin = %self.id, error = ?err, "WASM instantiate failed; failing open");
                return Decision::Continue;
            }
        };

        // Write the request path into the guest's linear memory at the
        // start of its `alloc` region, then call `on_request(ptr, len)`.
        let memory: Memory = match instance.get_memory(&mut store, "memory") {
            Some(m) => m,
            None => {
                tracing::error!(plugin = %self.id, "WASM module exports no `memory`; failing open");
                return Decision::Continue;
            }
        };
        let alloc: TypedFunc<u32, u32> =
            match instance.get_typed_func::<u32, u32>(&mut store, "alloc") {
                Ok(f) => f,
                Err(err) => {
                    tracing::error!(plugin = %self.id, error = ?err, "WASM module missing `alloc`");
                    return Decision::Continue;
                }
            };
        let on_request: TypedFunc<(u32, u32), i32> = match instance
            .get_typed_func::<(u32, u32), i32>(&mut store, "on_request")
        {
            Ok(f) => f,
            Err(err) => {
                tracing::error!(plugin = %self.id, error = ?err, "WASM module missing `on_request`");
                return Decision::Continue;
            }
        };

        let path = ctx.request.path.as_bytes();
        let path_len = path.len() as u32;
        let ptr = match alloc.call(&mut store, path_len) {
            Ok(p) => p,
            Err(err) => {
                tracing::error!(plugin = %self.id, error = ?err, "WASM alloc failed");
                return Decision::Continue;
            }
        };
        // Write the path into guest memory at the returned ptr.
        memory
            .write(&mut store, ptr as usize, path)
            .unwrap_or_else(|err| {
                tracing::error!(plugin = %self.id, error = ?err, "WASM memory write failed");
            });

        let decision_code = match on_request.call(&mut store, (ptr, path_len)) {
            Ok(code) => code,
            Err(err) => {
                tracing::error!(plugin = %self.id, error = ?err, "WASM on_request errored; failing open");
                return Decision::Continue;
            }
        };

        // Apply any header injections the guest queued.
        let pending = std::mem::take(&mut store.data_mut().pending_headers);
        for (name, value) in pending {
            apply_header(&mut ctx.request.headers, &name, &value, &self.id);
        }

        match decision_code {
            0 => Decision::Continue,
            1 => Decision::Respond {
                status: StatusCode::FORBIDDEN,
                headers: Vec::new(),
                body: ResponseBody::Buffered(Bytes::from_static(b"rejected by WASM plugin")),
            },
            other => {
                tracing::warn!(plugin = %self.id, code = other, "WASM plugin returned unknown decision");
                Decision::Continue
            }
        }
    }
}

fn apply_header(headers: &mut HeaderMap, name: &[u8], value: &[u8], plugin_id: &str) {
    let (Ok(hname), Ok(hvalue)) = (HeaderName::from_bytes(name), HeaderValue::from_bytes(value))
    else {
        tracing::warn!(plugin = %plugin_id, "WASM plugin tried to inject an invalid header");
        return;
    };
    headers.insert(hname, hvalue);
}

// Kill the unused-import warning on `Mutex` if a future revision drops
// the per-request locking path; today the per-instance store handles
// concurrency since each request gets its own Store.
#[allow(dead_code)]
fn _keep_mutex_dep<T>() -> Option<Mutex<T>> {
    None
}

// ---- Plugin factory --------------------------------------------------------

pub const WASM_ID: &str = "wasm";

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct WasmPluginConfig {
    path: String,
    #[serde(default)]
    id: Option<String>,
}

pub struct WasmFactory;

#[async_trait]
impl nanogateway_plugin::PluginFactory for WasmFactory {
    fn id(&self) -> &'static str {
        WASM_ID
    }

    async fn build(
        &self,
        _cx: nanogateway_plugin::PluginBuildContext<'_>,
        raw: toml::Value,
    ) -> Result<nanogateway_plugin::BuiltPlugin, nanogateway_plugin::PluginBuildError> {
        let cfg: WasmPluginConfig = raw.try_into().map_err(|e: toml::de::Error| {
            nanogateway_plugin::PluginBuildError::invalid_config(self.id(), e.to_string())
        })?;
        let plugin_id = cfg.id.unwrap_or_else(|| "wasm".to_owned());
        let plugin = WasmPlugin::load(plugin_id, Path::new(&cfg.path))
            .map_err(|e| nanogateway_plugin::PluginBuildError::construction(self.id(), e))?;
        tracing::info!(plugin = "wasm", path = %cfg.path, "WASM plugin loaded");
        Ok(nanogateway_plugin::BuiltPlugin::new(plugin))
    }
}
