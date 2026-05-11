//! Dynamic plugin loading — Tier 3a, now using `abi_stable`.
//!
//! Loads a `.so` / `.dylib` / `.dll` at runtime and wraps its exported
//! `abi_stable` prefix-type as a [`nanogateway_plugin::Plugin`] trait
//! object. `abi_stable`'s `RootModule::load_from_file` validates:
//! - The library's `abi_stable` version matches the loader's.
//! - The full type-layout hash of the exported prefix type matches.
//!
//! That second check is the upgrade from the hand-rolled C ABI this
//! crate previously shipped — adding a field, reordering fields, or
//! changing a function signature is caught at load time with a precise
//! error (instead of silent UB).
//!
//! ## What's still demo-grade
//!
//! - The trait the plugin exports is a `PrefixType` (function table)
//!   with `extern "C"` callbacks, **not** a `#[sabi_trait]` trait
//!   object. The async-trait + `sabi_trait` combination needs a
//!   sync-to-async bridge that we haven't built yet; the prefix-type
//!   shape we use here suffices for the request-side header-injection
//!   demo and lets the host run the foreign code synchronously inside
//!   `catch_unwind`.
//!
//! - `Phase::OnResponseChunk` / `OnResponseEnd` aren't exposed across
//!   the FFI yet — Tier 3a plugins are request-side only in v0.1. The
//!   plan doc tracks adding those.
//!
//! - `tokio::task::block_in_place` would be needed if the FFI call did
//!   any meaningful work; today the demo just stores headers in a
//!   `HashMap` so we sidestep this. Production Tier 3a should wrap the
//!   FFI call in `spawn_blocking`.

use std::path::Path;
use std::sync::Arc;

use abi_stable::declare_root_module_statics;
use abi_stable::library::{LibraryError, RootModule};
use abi_stable::package_version_strings;
use abi_stable::sabi_types::{RMut, VersionStrings};
use abi_stable::std_types::{RSlice, RStr};
use abi_stable::StableAbi;
use async_trait::async_trait;
use std::ffi::c_void;
use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use nanogateway_plugin::{Decision, Phase, Plugin, RequestCtx, ResponseBody};
use thiserror::Error;

/// Decision codes returned across the FFI line. Distinct from the host
/// [`Decision`] enum because that one isn't `repr(C)`-safe.
pub const DECISION_CONTINUE: i32 = 0;
pub const DECISION_REJECT_403: i32 = 1;

/// Request context handed to the guest's `on_request`. Lives on the
/// host's stack; the guest reads `path` and writes headers via the
/// supplied callback. `headers` is an opaque host handle the guest
/// passes back unchanged to `add_header` — `HeaderMap` isn't
/// `StableAbi` so we can't carry it as a typed reference.
#[repr(C)]
#[derive(StableAbi)]
pub struct DynRequestContext {
    /// Request path including any query string.
    pub path: RStr<'static>,
    /// Host-supplied callback. The guest calls it once per header it
    /// wants to add to the upstream request. The third argument is
    /// `headers` from this context, treated as opaque on the guest
    /// side.
    pub add_header: extern "C" fn(RSlice<'_, u8>, RSlice<'_, u8>, OpaqueHeadersHandle),
    /// Opaque pointer to the host's `HeaderMap`. The guest must NOT
    /// dereference this — it's only valid through the supplied
    /// callback. Wrapped so `StableAbi` is satisfied via the
    /// `unsafe_opaque_field` machinery.
    pub headers: OpaqueHeadersHandle,
}

/// Newtype around a raw pointer to the host's `HeaderMap`. Marked
/// `StableAbi` because pointers are ABI-stable on every platform we
/// care about; the guest treats this as a black box.
#[repr(transparent)]
#[derive(Copy, Clone, StableAbi)]
pub struct OpaqueHeadersHandle {
    ptr: *mut c_void,
}

unsafe impl Send for OpaqueHeadersHandle {}
unsafe impl Sync for OpaqueHeadersHandle {}

/// The vtable a guest cdylib exports. `#[sabi(kind(Prefix(...)))]`
/// turns this into a prefix-type — fields after `#[sabi(last_prefix_field)]`
/// can be added in newer guests without breaking older hosts (the
/// accessor returns `Option<FieldType>` when the field is missing,
/// or panics if `#[sabi(missing_field(panic))]` is set).
#[repr(C)]
#[derive(StableAbi)]
#[sabi(kind(Prefix(prefix_ref = DynPluginRef)))]
#[sabi(missing_field(panic))]
pub struct DynPluginMod {
    /// Plugin identifier, stable for the lifetime of the cdylib.
    pub id: RStr<'static>,

    /// Called once per inbound request. Sync — the guest cannot await.
    /// Production v0.2 will add an async variant via `sabi_trait`.
    #[sabi(last_prefix_field)]
    pub on_request: extern "C" fn(RMut<'_, DynRequestContext>) -> i32,
}

impl RootModule for DynPluginRef {
    declare_root_module_statics! {DynPluginRef}
    const BASE_NAME: &'static str = "nanogateway_plugin_dyn";
    const NAME: &'static str = "nanogateway_plugin_dyn";
    const VERSION_STRINGS: VersionStrings = package_version_strings!();
}

/// `PrefixTypeTrait` re-export so guest crates don't have to depend on
/// `abi_stable` directly to call `.leak_into_prefix()`. (They do today
/// for the `StableAbi` derive, but this keeps the call-site shorter.)
pub use abi_stable::prefix_type::PrefixTypeTrait as _DynPluginPrefixTrait;

#[derive(Debug, Error)]
pub enum DynLoadError {
    #[error("failed to load dynamic library `{path}`: {source}")]
    Load { path: String, source: LibraryError },
    #[error("dynamic plugin panicked during a request: failing open")]
    PanickedAtRegister,
}

pub struct DynPlugin {
    id: String,
    module: DynPluginRef,
}

unsafe impl Send for DynPlugin {}
unsafe impl Sync for DynPlugin {}

impl DynPlugin {
    /// Load a `.so` / `.dylib` / `.dll` and validate its ABI against
    /// what this binary expects. The `abi_stable` machinery (a) checks
    /// the library's abi_stable runtime version, (b) checks the type
    /// layout of `DynPluginRef` against the layout hash this binary
    /// was compiled against. Mismatches surface as a typed
    /// [`LibraryError`] with a precise diagnostic.
    pub fn load(path: &Path) -> Result<Arc<Self>, DynLoadError> {
        let path_str = path.display().to_string();
        let module = DynPluginRef::load_from_file(path).map_err(|source| DynLoadError::Load {
            path: path_str.clone(),
            source,
        })?;
        let id = module.id().as_str().to_owned();
        tracing::info!(plugin = %id, path = %path_str, "dynamic plugin loaded");
        Ok(Arc::new(Self { id, module }))
    }
}

const PHASES: &[Phase] = &[Phase::PostAuth];

#[async_trait]
impl Plugin for DynPlugin {
    fn id(&self) -> &str {
        &self.id
    }

    fn phases(&self) -> &[Phase] {
        PHASES
    }

    async fn on_request(&self, ctx: &mut RequestCtx, _phase: Phase) -> Decision {
        // `path_static` extends `&str`'s lifetime to `'static` for the
        // duration of the FFI call. Sound only because (a) the guest
        // can't store the RStr past `on_request` (no escape hatch in
        // the ABI), and (b) the host owns `ctx.request.path` for the
        // entire call. A future sabi_trait-based ABI would carry the
        // lifetime explicitly.
        let path_static: RStr<'static> =
            unsafe { std::mem::transmute(RStr::from_str(ctx.request.path.as_str())) };
        let headers = OpaqueHeadersHandle {
            ptr: (&raw mut ctx.request.headers).cast::<c_void>(),
        };

        let mut dyn_ctx = DynRequestContext {
            path: path_static,
            add_header: add_header_callback,
            headers,
        };

        let on_request = self.module.on_request();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            (on_request)(RMut::new(&mut dyn_ctx))
        }));

        match result {
            Ok(DECISION_CONTINUE) => Decision::Continue,
            Ok(DECISION_REJECT_403) => Decision::Respond {
                status: StatusCode::FORBIDDEN,
                headers: Vec::new(),
                body: ResponseBody::Buffered(Bytes::from_static(b"rejected by dynamic plugin")),
            },
            Ok(other) => {
                tracing::warn!(
                    plugin = %self.id,
                    code = other,
                    "dynamic plugin returned unknown decision code; failing open"
                );
                Decision::Continue
            }
            Err(_) => {
                tracing::error!(
                    plugin = %self.id,
                    "dynamic plugin panicked across the FFI boundary; failing open"
                );
                Decision::Continue
            }
        }
    }
}

/// Host-side header-injection callback. The guest passes the opaque
/// handle back unchanged; we cast it back to `&mut HeaderMap`. We do
/// the `HeaderName` / `HeaderValue` validation here — letting a
/// malformed value land in the host's HeaderMap would be a soundness
/// footgun.
extern "C" fn add_header_callback(
    name: RSlice<'_, u8>,
    value: RSlice<'_, u8>,
    headers: OpaqueHeadersHandle,
) {
    if headers.ptr.is_null() {
        return;
    }
    let (Ok(hname), Ok(hvalue)) = (
        HeaderName::from_bytes(name.as_slice()),
        HeaderValue::from_bytes(value.as_slice()),
    ) else {
        return;
    };
    // SAFETY: the host built this handle from a live `&mut HeaderMap`
    // a few stack frames up; it's valid for the lifetime of the
    // `on_request` call (which we're inside of via catch_unwind).
    let headers: &mut HeaderMap = unsafe { &mut *(headers.ptr.cast::<HeaderMap>()) };
    headers.insert(hname, hvalue);
}

// ---- Plugin factory --------------------------------------------------------

pub const DYN_ID: &str = "dyn";

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DynPluginConfig {
    path: String,
}

pub struct DynFactory;

#[async_trait::async_trait]
impl nanogateway_plugin::PluginFactory for DynFactory {
    fn id(&self) -> &'static str {
        DYN_ID
    }

    async fn build(
        &self,
        _cx: nanogateway_plugin::PluginBuildContext<'_>,
        raw: toml::Value,
    ) -> Result<nanogateway_plugin::BuiltPlugin, nanogateway_plugin::PluginBuildError> {
        let cfg: DynPluginConfig = raw.try_into().map_err(|e: toml::de::Error| {
            nanogateway_plugin::PluginBuildError::invalid_config(self.id(), e.to_string())
        })?;
        let plugin = DynPlugin::load(Path::new(&cfg.path))
            .map_err(|e| nanogateway_plugin::PluginBuildError::construction(self.id(), e))?;
        tracing::info!(plugin = "dyn", path = %cfg.path, "dynamic plugin loaded");
        Ok(nanogateway_plugin::BuiltPlugin::new(plugin))
    }
}
