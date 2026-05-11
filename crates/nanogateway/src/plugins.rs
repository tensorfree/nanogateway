//! Plugin runtime: build the [`PluginChain`] from `[plugins.*]` config
//! sections via a registry of [`PluginFactory`] instances.
//!
//! Adding a new in-tree plugin type:
//! 1. Implement [`PluginFactory`] in the plugin crate.
//! 2. Add one `Box::new(MyFactory)` line to [`registry`] below.
//!
//! This file no longer needs a match statement growing linearly per
//! plugin type — the framework owns the dispatch, this file owns the
//! ordered list of factories.
//!
//! State backend selection is still driven by the top-level
//! `[state_backend]` config; that capability is shared by every plugin
//! in the chain so it's built once here, not per-factory.

use std::sync::Arc;

use nanogateway_config::{Config, StateBackendConfig};
use nanogateway_plugin::{
    BlobStore, CelEvaluator, InMemoryStateBackend, PluginBuildContext, PluginBuildError,
    PluginChain, PluginChainState, PluginFactory, StateBackend,
};
use nanogateway_plugin_dyn::DynFactory;
use nanogateway_plugin_pricing::PricingFactory;
use nanogateway_plugin_ratelimit::RateLimitFactory;
use nanogateway_plugin_state_redis::{RedisInitError, RedisStateBackend};
use nanogateway_plugin_vcr::VcrFactory;
use nanogateway_plugin_wasm::WasmFactory;
use thiserror::Error;

/// In-tree plugin registry — the binary's full list of buildable plugin
/// types. Order is irrelevant: the actual chain order comes from the
/// order of `[plugins.*]` sections in the user's config (via the
/// `preserve_order` feature on `toml`).
fn registry() -> Vec<Box<dyn PluginFactory>> {
    vec![
        Box::new(RateLimitFactory),
        Box::new(VcrFactory),
        Box::new(PricingFactory),
        Box::new(DynFactory),
        Box::new(WasmFactory),
    ]
}

#[derive(Debug, Error)]
pub enum PluginInitError {
    #[error(transparent)]
    Build(#[from] PluginBuildError),

    #[error("unknown plugin id `{0}`; configured factories: {1}")]
    UnknownPlugin(String, String),

    #[error(
        "`[state_backend] type = \"redis\"` requires a non-empty `url`; \
         either embed a literal or use `url = \"env::NANOGATEWAY_REDIS_URL\"`"
    )]
    RedisUrlMissing,

    #[error("`[state_backend]` env-var `{0}` is not set")]
    RedisEnvVarMissing(String),

    #[error(transparent)]
    Redis(#[from] RedisInitError),
}

/// Bundle returned by [`build_chain`]: the wired middleware state plus
/// any per-plugin handles the binary needs to share with non-chain
/// surfaces (currently: the VCR cassette store, for the admin
/// `/v1/cassettes/*` routes).
pub struct BuiltPlugins {
    pub chain: PluginChainState,
    pub vcr_store: Option<Arc<dyn BlobStore>>,
}

/// Hot-reload: re-parse the config file, rebuild the plugin chain from
/// scratch, atomically swap it into `state`. Returns the new chain
/// length on success. If the rebuild fails, the existing chain is left
/// untouched — the gateway never goes down because of a typo in a
/// reloaded config.
///
/// `vcr_store` is NOT reloaded — the admin port's cassette-delete
/// handle stays pointed at the original store. A reload that changes
/// the VCR store path affects live requests but not admin operations.
/// Operators wanting full re-init should restart the gateway.
pub async fn reload_chain(
    config_path: &std::path::Path,
    state: &PluginChainState,
) -> Result<usize, PluginInitError> {
    let loaded = nanogateway_config::Config::from_file(config_path).map_err(|e| {
        PluginInitError::Build(PluginBuildError::invalid_config(
            "<reload>",
            format!("re-read config failed: {e}"),
        ))
    })?;
    // Reload re-builds the TOML-driven chain and pushes the binary-
    // built plugins (currently: bearer auth) in front of it. Those are
    // tied to runtime state (Postgres pool, moka cache) that hot-reload
    // doesn't refresh — operators wanting to rotate auth state should
    // restart. Stashing them on PluginChainState keeps reload symmetric
    // with boot.
    let prepend = (*state.boot_prepend).clone();
    let Some(built) = build_chain(&loaded.config, prepend).await? else {
        let cel = Arc::new(CelEvaluator::new());
        let backend: Arc<dyn StateBackend> = Arc::new(InMemoryStateBackend::new());
        let empty = Arc::new(PluginChain::new(backend, cel));
        state.replace(empty);
        return Ok(0);
    };
    let new_chain = built.chain.current();
    let len = new_chain.len();
    state.replace(new_chain);
    Ok(len)
}

/// Build the plugin chain from `config.plugins`. Returns `Ok(None)` when
/// no `[plugins.*]` sections are present *and* no `prepend` was supplied
/// — callers branch on that to skip mounting the middleware entirely.
///
/// `prepend` is for plugins the binary builds outside the TOML factory
/// registry (e.g. bearer auth, which takes a live Postgres pool +
/// moka cache rather than a TOML config block). They run **first**
/// in the chain so subsequent plugins observe the identity / extensions
/// they set.
pub async fn build_chain(
    config: &Config,
    prepend: Vec<Arc<dyn nanogateway_plugin::Plugin>>,
) -> Result<Option<BuiltPlugins>, PluginInitError> {
    if config.plugins.is_empty() && prepend.is_empty() {
        return Ok(None);
    }

    let cel = Arc::new(CelEvaluator::new());
    let state_backend = build_state_backend(&config.state_backend).await?;
    tracing::info!(
        backend = state_backend.name(),
        multi_pod = state_backend.supports_multi_pod(),
        "state backend initialized"
    );
    let mut chain = PluginChain::new(Arc::clone(&state_backend), Arc::clone(&cel));
    let mut vcr_store: Option<Arc<dyn BlobStore>> = None;

    // Binary-built plugins go first. Keep a copy so hot-reload can
    // re-push the same instances onto the rebuilt chain — see the
    // `with_boot_prepend` call below.
    let prepend_for_state = prepend.clone();
    for plugin in prepend {
        chain.push(plugin);
    }

    let factories = registry();
    let known_ids = factories
        .iter()
        .map(|f| f.id())
        .collect::<Vec<_>>()
        .join(", ");

    for (id, raw) in &config.plugins {
        let Some(factory) = factories.iter().find(|f| f.id() == id.as_str()) else {
            return Err(PluginInitError::UnknownPlugin(id.clone(), known_ids));
        };
        let cx = PluginBuildContext {
            cel: &cel,
            state_backend: &state_backend,
        };
        let mut built = factory.build(cx, raw.clone()).await?;

        // Pick up well-known handles. Adding a new handle type here is the
        // only registry-side cost of a plugin publishing one; everything
        // else stays in the plugin crate.
        if vcr_store.is_none()
            && let Some(store) = built.take_handle::<Arc<dyn BlobStore>>()
        {
            vcr_store = Some(store);
        }

        chain.push(built.plugin);
    }

    if chain.is_empty() {
        Ok(None)
    } else {
        tracing::info!(plugins = chain.len(), "plugin chain initialized");
        // `boot_prepend` lives on the chain state so hot-reload can
        // re-push the binary-built plugins (bearer auth, …) in front of
        // every reloaded chain — see `reload_chain`.
        Ok(Some(BuiltPlugins {
            chain: PluginChainState::new(Arc::new(chain))
                .with_boot_prepend(prepend_for_state),
            vcr_store,
        }))
    }
}

/// Materialize `[state_backend]` into a live `Arc<dyn StateBackend>`.
/// The Redis path opens an auto-reconnecting connection manager eagerly
/// so a misconfigured URL fails startup, not the first inbound request.
async fn build_state_backend(
    cfg: &StateBackendConfig,
) -> Result<Arc<dyn StateBackend>, PluginInitError> {
    match cfg {
        StateBackendConfig::InMemory => Ok(Arc::new(InMemoryStateBackend::new())),
        StateBackendConfig::Redis { url } => {
            let resolved = resolve_url_source(url)?;
            let backend = RedisStateBackend::connect(&resolved).await?;
            Ok(Arc::new(backend))
        }
    }
}

/// Translate `"env::FOO"` to the value of env-var `FOO`; pass anything else
/// through verbatim. Mirrors the source-string pattern the credential
/// config already uses so operators see a single convention.
fn resolve_url_source(value: &str) -> Result<String, PluginInitError> {
    if value.is_empty() {
        return Err(PluginInitError::RedisUrlMissing);
    }
    if let Some(var) = value.strip_prefix("env::") {
        match std::env::var(var) {
            Ok(s) if !s.is_empty() => Ok(s),
            _ => Err(PluginInitError::RedisEnvVarMissing(var.to_owned())),
        }
    } else {
        Ok(value.to_owned())
    }
}
