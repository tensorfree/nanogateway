//! Plugin framework for the nanogateway request pipeline.
//!
//! The gateway proxies every request through an ordered chain of plugins.
//! Each plugin implements [`Plugin`] and runs at one or more named [`Phase`]s
//! (today: only [`Phase::PostAuth`]). A plugin can let the request continue,
//! reject it with a synthesized response, or modify it before the next plugin
//! runs.
//!
//! Plugins share two capabilities supplied by the framework:
//! - A [`StateBackend`] for atomic counters, KV reads/writes, and TTL.
//! - A [`CelEvaluator`] for declarative policy expressions over a typed
//!   [`EvalContext`] derived from the request.
//!
//! This crate is intentionally storage- and policy-engine-light: it ships an
//! in-memory backend ([`InMemoryStateBackend`]) for single-pod deployments
//! and integration tests; a Redis-backed implementation lives in a follow-up
//! crate. The CEL evaluator wraps `cel-interpreter` so plugins don't see the
//! upstream API surface directly.

mod blob;
mod blob_memory;
mod cel;
mod chain;
mod ctx;
mod plugin;
mod registry;
mod state;
mod state_memory;

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

pub use blob::{Blob, BlobError, BlobStore};
pub use blob_memory::InMemoryBlobStore;
pub use cel::{CelError, CelEvaluator, CelValue, CompiledExpr};
pub use chain::{PluginChain, PluginChainState, plugin_chain_middleware};
pub use ctx::{EvalContext, Identity, RequestCtx, RequestSnapshot, TagMap};
pub use plugin::{Decision, Phase, Plugin, ResponseBody, ResponseSummary};
pub use registry::{BuiltPlugin, PluginBuildContext, PluginBuildError, PluginFactory};
pub use state::{HealthStatus, StateBackend, StateError};
pub use state_memory::InMemoryStateBackend;
