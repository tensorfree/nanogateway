//! Plugin factory registry.
//!
//! The binary builds the [`PluginChain`](crate::PluginChain) from a
//! TOML-driven config (`[plugins.<id>]` sections). To avoid a giant match
//! statement in the binary that grows linearly per plugin type, each
//! plugin crate exposes a [`PluginFactory`] and the binary owns a small
//! ordered list of factories.
//!
//! Adding a new plugin type then means (a) implementing
//! [`PluginFactory`] in the plugin crate and (b) adding one
//! `Box::new(...)` line to the registry vec in the binary. The framework
//! crate stays unaware of concrete plugin types — they only need to
//! satisfy the [`Plugin`](crate::Plugin) trait and provide a factory.
//!
//! **Why not `inventory`-style auto-registration?** Considered. Explicit
//! registration is more debuggable (every plugin loaded is a visible
//! line in the binary), works the same in tests as in prod, and avoids
//! the global-static side-effects that surprise people coming from
//! statically-linked binaries.

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;

use crate::{CelEvaluator, Plugin, StateBackend};

/// Shared capabilities a factory receives when building its plugin.
/// Borrowed for the lifetime of the build call so the same `cel` /
/// `state_backend` instances are reused across plugins in one chain.
pub struct PluginBuildContext<'a> {
    pub cel: &'a CelEvaluator,
    pub state_backend: &'a Arc<dyn StateBackend>,
}

/// What a factory returns to the binary: the plugin itself plus any
/// type-erased handles the binary may want to wire into non-chain
/// surfaces (e.g. VCR exposes its `BlobStore` so the admin port can
/// serve `DELETE /v1/cassettes/...`).
///
/// Use [`with_handle`](Self::with_handle) to publish a handle and
/// [`take_handle`](Self::take_handle) to pull one out by type. Keying by
/// `TypeId` avoids string identifiers (no typos, no namespace conflicts).
pub struct BuiltPlugin {
    pub plugin: Arc<dyn Plugin>,
    handles: HashMap<TypeId, Box<dyn Any + Send + Sync>>,
}

impl BuiltPlugin {
    pub fn new(plugin: Arc<dyn Plugin>) -> Self {
        Self {
            plugin,
            handles: HashMap::new(),
        }
    }

    /// Attach a typed handle for the binary to pick up by type. Overwrites
    /// any previous handle of the same type — each factory should only
    /// publish one of each.
    pub fn with_handle<T: Send + Sync + 'static>(mut self, handle: T) -> Self {
        self.handles.insert(TypeId::of::<T>(), Box::new(handle));
        self
    }

    /// Move the handle out by type. Returns `None` if the factory didn't
    /// publish one of this type.
    pub fn take_handle<T: Send + Sync + 'static>(&mut self) -> Option<T> {
        self.handles
            .remove(&TypeId::of::<T>())
            .and_then(|b| b.downcast::<T>().ok().map(|b| *b))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PluginBuildError {
    #[error("invalid `[plugins.{id}]` config: {message}")]
    InvalidConfig { id: String, message: String },
    #[error("plugin construction failed for `{id}`: {source}")]
    Construction {
        id: String,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
}

impl PluginBuildError {
    pub fn invalid_config(id: impl Into<String>, message: impl Into<String>) -> Self {
        Self::InvalidConfig {
            id: id.into(),
            message: message.into(),
        }
    }

    pub fn construction<E>(id: impl Into<String>, source: E) -> Self
    where
        E: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        Self::Construction {
            id: id.into(),
            source: source.into(),
        }
    }
}

/// Factory each plugin crate implements so the binary can build it from
/// a TOML config block without hard-coding the plugin's type.
///
/// `async_trait` because most plugins need async setup (Redis connect,
/// blob-store init, WASM compile). The dyn-dispatch overhead is paid once
/// per gateway boot, not per request.
#[async_trait]
pub trait PluginFactory: Send + Sync + 'static {
    /// The `[plugins.<id>]` section key this factory handles.
    fn id(&self) -> &'static str;

    /// Build the plugin from the raw TOML value plus shared capabilities.
    async fn build(
        &self,
        cx: PluginBuildContext<'_>,
        raw: toml::Value,
    ) -> Result<BuiltPlugin, PluginBuildError>;
}
