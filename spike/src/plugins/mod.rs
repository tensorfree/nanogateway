//! Plugins — one per file. A plugin is a `register` fn that contributes
//! self-describing **Middlewares** (which carry their own Capabilities) and, if
//! it has an execution-plane half, **Effectors**. There is no `Layer` runtime
//! object — the Middleware is the only runtime + ordering unit.
//!
//! Per behavior.md + properties.md → Additivity / Pluggability: each plugin is a
//! small file that self-registers (FINDING F18). Adding a feature = a new file,
//! **zero edits under `src/core/`** — and that is now *enforced*, not asserted:
//!   * the **Stage** axis is an open integer (named constants), so a new lifecycle
//!     position is "pick an integer," never a core enum variant;
//!   * feature *state* rides `ContextUpdate::Extension(Arc<dyn ContextValue>)` (type-keyed)
//!     and a named `Capability` — never a new `ContextUpdate` / `SourceKind` variant;
//!   * the closed core enums are pinned by `tests/core_is_frozen.rs` (`frozen_enums`):
//!     growing one is a COMPILE error, so a feature *cannot* silently extend the core.
//!
//! Two distinct properties, kept apart: **encapsulation** (core names no plugin — the
//! `core_names_no_concrete_plugin_or_provider` guard) and **additivity** (a feature
//! touches no core file — the `frozen_enums` guard). The core is complete and frozen.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use serde::de::DeserializeOwned;

use crate::config::manager::ConfigSnapshot;
use crate::domain::names::PluginName;
use crate::core::runtime::effector::Effector;
use crate::core::runtime::middleware::Middleware;
use crate::core::runtime::services::Services;

// The plugins written SO FAR. Each later chapter adds its own file here — and
// nothing else changes, which is exactly how much a new plugin costs.
pub mod recorder; // Chapter 1 — record/replay
pub mod relay; // Chapter 1 — effect (the floor)
pub mod resolve; // Chapter 1 — ingress (the floor)
pub mod apikey; // Chapter 2 — API-key authentication (credential → Identity)
pub mod authorize; // Chapter 2 — authorization (per-call ACL: identity × target)
pub mod idp; // Chapter 2 — IdP authentication (validate JWT → Identity via CEL)
pub mod delegation; // Chapter 3 — delegation chain (RFC 8693 nested act: who acts for whom)
pub mod credentials; // Chapter 4 — inject the upstream key
pub mod usage; // Chapter 5 — read token usage off the answer (post-effect)
pub mod pricing; // Chapter 6 — cost = usage × rates (post-effect, requires usage-extracted)
pub mod timeout; // Chapter 7 — per-call deadline by CEL, enforced at the effect
pub mod translate; // Chapter 8 — convert wire formats (universal API / fallback / OTEL)
pub mod unified; // Chapter 9 — publish canonical UnifiedCall/UnifiedResponse for downstream readers
pub mod otel; // Chapter 9 — export each call as an OpenInference span (consumes `unified`'s canonical state)
pub mod fallback; // Chapter 10 — re-dispatch to an alternate target through the whole pipeline
pub mod fanout; // Chapter 11 — fan out concurrent candidates + reconcile (best-of-N / first-of-N)
pub mod sanitize; // Chapter 12 — redact PII from the answer before delivery (response-transform)
pub mod mcp; // Chapter 13 — resolve a tool call into a first-class Target::McpTool (governed like an LLM call)
pub mod audit; // Chapter 14 — assemble one replayable record per call (both chains) → the audit sink
pub mod ratelimit; // Chapter 15 — pre-dispatch per-scope rate limit (the SAME middleware governs LLM + tool)
pub mod guard; // Chapter 17 — pre-dispatch request guard (body-size cap → 413)
pub mod tags; // Chapter 18 — advisory client cost-attribution labels (tags.value/v1)
pub mod quota; // rate-limit family — per-tenant request quotas + fairness (on the generic Meter)
pub mod budget; // rate-limit family — per-tenant spend cap (reserve pre / settle post, on the Meter)
pub mod admission; // rate-limit family — pre-auth IP/DDoS blocklist (protect the gateway at the door)
pub mod concurrency; // rate-limit family — global in-flight cap via the serve-level admission seam

/// Runtime dependencies a plugin may need. Bundled into a single struct so
/// instantiation stays string-keyed but plugins that need state get it via a
/// typed handle.
///
/// Per-plugin config lives in `plugins`; each plugin calls
/// `deps.plugin_config::<MyPluginConfig>("my-plugin")` to read its slice with
/// type safety. Plugins that don't need config ignore the field.
/// Runtime dependencies a plugin may need — but the core names NONE of them
/// (FINDING F19). Shared services (session registry, cassette store, …) live in
/// the typed `services` registry; a plugin fetches what it needs by type. Only
/// generic, plugin-agnostic things appear as fields here.
#[derive(Clone)]
pub struct PluginDeps {
    /// Type-keyed shared services, **rebuilt per generation** (resolver, mounts).
    /// The composition root inserts the concrete ones; plugins fetch via
    /// `deps.services.require::<T>()`.
    pub services: Services,
    pub plugins: HashMap<PluginName, serde_yaml::Value>,
}

impl PluginDeps {
    /// Read a plugin's typed config slice. Returns `Ok(None)` when there is **no
    /// config block** for this plugin. A *content-required* plugin (e.g. `pricing`)
    /// makes its config a required field and turns `None`/a malformed slice into
    /// an `Err` (`.ok_or_else(…)?`) — it never `unwrap_or_default()`s a plugin
    /// into existence. (Under the presence model a configured plugin always has a
    /// block, so `None` here means a genuine misconfiguration.) `Err` if the slice
    /// exists but doesn't parse as the expected type.
    pub fn plugin_config<T: DeserializeOwned>(&self, name: &str) -> Result<Option<T>> {
        let key = PluginName::new(name);
        match self.plugins.get(&key) {
            None => Ok(None),
            Some(value) => Ok(Some(
                serde_yaml::from_value(value.clone())
                    .with_context(|| format!("invalid config for plugin '{}'", name))?,
            )),
        }
    }
}

/// A plugin's HTTP **control-plane** surface: a Router it owns, mounted by the
/// server under `prefix` (`/api/v1/plugins/<name>`) — *beside* the proxy fallback,
/// never inside it. The router is **state-applied** (`Router<()>`), so the server
/// nests it as a plain Service. See targets.md "two ingress roots" + behavior.md
/// "a Plugin contributes at two planes". HTTP-specific by nature: a non-HTTP
/// deployment simply gets no routes.
#[derive(Clone)]
pub struct RouteBundle {
    /// The subtree this plugin owns, e.g. `/api/v1/plugins/apikey`.
    pub prefix: String,
    pub router: axum::Router,
}

/// What a plugin contributes to the running gateway, across two planes. On the data
/// plane: `middlewares` (runtime and ordering units carrying their own Capabilities)
/// and `effectors` (the execution-plane replay/record side). On the control plane:
/// `routes`, the plugin's own HTTP management surface. A plugin's `register` closure
/// builds these from deps and its config slice, sharing state freely (the api-key
/// plugin hands one `AuthService` to its middleware and its mint/revoke routes).
#[derive(Default)]
pub struct PluginParts {
    pub middlewares: Vec<Arc<dyn Middleware>>,
    pub effectors: Vec<Arc<dyn Effector>>,
    pub routes: Vec<RouteBundle>,
    /// Response-transform-plane parts (F): rewrite the answer before delivery (translation
    /// re-serializing to the client's format). `serve` runs them generically.
    pub response_transformers: Vec<Arc<dyn crate::core::runtime::effector::ResponseTransformer>>,
    /// Selection-plane parts: best-of-N reconcilers. `serve` runs the applicable one over the N
    /// concurrently-collected candidate answers to pick the winner; the engine owns fan-out +
    /// accounting.
    pub selectors: Vec<Arc<dyn crate::core::runtime::effector::Selector>>,
    /// Routing-plane parts: where a call goes (one target / fallback chain / fan-out). The kernel
    /// runs the contributed strategies at one defined point (post-resolve, pre-dial) and executes
    /// the first `RoutePlan` produced. A distinct contract from `middlewares` — routing gets a
    /// SCOPED `RoutingView`, not the full `ActionContext`, so live routing state never leaks onto
    /// every middleware's input.
    pub routing: Vec<Arc<dyn crate::core::runtime::routing::RoutingStrategy>>,
    /// Admission-plane parts: accept/reject a request BEFORE it enters the pipeline (before
    /// identity), optionally holding a request-spanning slot (a concurrency gauge). `serve` runs
    /// these at the very top. A distinct contract because a fire-once `Middleware` cannot hold a
    /// slot across the whole request.
    pub admission: Vec<Arc<dyn crate::core::runtime::admission::AdmissionController>>,
}

impl PluginParts {
    /// The common case: one Middleware, no effector, no routes.
    pub fn middleware(mw: Arc<dyn Middleware>) -> Self {
        Self { middlewares: vec![mw], ..Default::default() }
    }

    /// One routing strategy, nothing else — the `fallback`/`fanout` shape.
    pub fn routing(strategy: Arc<dyn crate::core::runtime::routing::RoutingStrategy>) -> Self {
        Self { routing: vec![strategy], ..Default::default() }
    }
}

/// How a plugin builds its parts from runtime deps + its own config slice. The
/// core never sees the construction logic. Non-capturing `fn` — a plugin module
/// hands one to the registry in its `register()`.
pub type PluginBuilder = fn(&PluginDeps) -> Result<PluginParts>;

/// A plugin's **config fingerprint**: a string that changes iff the config
/// *inputs this plugin consumes* changed. It's how hot reload stays granular —
/// the gateway reuses a plugin's existing instance (state and all) when its
/// fingerprint is unchanged, and rebuilds only when it differs. The plugin
/// DECLARES its inputs here: `relay` reads nothing (constant); `resolve` reads
/// the providers map; `recorder` reads its own config slice. Over-broad
/// is safe (an extra rebuild costs nothing); too-narrow risks reusing a stale
/// instance — so when in doubt, include more. The core never interprets the
/// string; it only compares it for equality, so it still names no plugin.
pub type PluginFingerprint = fn(&ConfigSnapshot) -> String;

/// Name → (builder, fingerprint). The dual of `providers::ProviderRegistry`
/// (FINDING F18): adding a plugin is a new file + one `register` call — never a
/// `match` arm, never a core edit. Each plugin owns its own construction *and*
/// declares which config it depends on (the fingerprint).
#[derive(Default)]
pub struct PluginRegistry {
    builders: HashMap<PluginName, (PluginBuilder, PluginFingerprint)>,
    /// Plugin-level dependencies: `name → the plugins it needs active`. A consumer that reads
    /// another plugin's contribution (e.g. `otel` reads the canonical state `unified` publishes)
    /// declares it here; [`resolve_active`](Self::resolve_active) then auto-enables the producer
    /// transitively, so the operator never wires the dependency by hand. (The Capability DAG still
    /// ORDERS them; this is about PRESENCE.)
    deps: HashMap<PluginName, Vec<PluginName>>,
}

impl PluginRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// A plugin registers itself under its name, with how to build it AND how to
    /// fingerprint the config it depends on. Construction + dependency declaration
    /// live WITH the plugin, not here.
    pub fn register(&mut self, name: &str, builder: PluginBuilder, fingerprint: PluginFingerprint) {
        self.builders.insert(PluginName::new(name), (builder, fingerprint));
    }

    /// Declare that `name` depends on `deps` being active — they're auto-enabled whenever `name`
    /// is. Generic: `otel` depends on `unified`; a future `unified` could depend on `usage`/
    /// `pricing`; the closure resolves the whole chain. Called from a plugin's `register`.
    pub fn declare_dependencies(&mut self, name: &str, deps: &[&str]) {
        self.deps
            .insert(PluginName::new(name), deps.iter().map(|d| PluginName::new(*d)).collect());
    }

    /// Expand a configured-active set to its TRANSITIVE dependency closure, in a deterministic
    /// order (dependencies appended after the plugins that pull them in; the Capability DAG does
    /// the real ordering at composition). A plugin enabled by config or by a declared dependency
    /// is included exactly once; cycles terminate via the visited set.
    pub fn resolve_active(&self, initial: Vec<PluginName>) -> Vec<PluginName> {
        let mut out: Vec<PluginName> = Vec::new();
        let mut stack: Vec<PluginName> = initial;
        stack.reverse(); // preserve the initial order as we pop
        while let Some(name) = stack.pop() {
            if out.contains(&name) {
                continue;
            }
            out.push(name.clone());
            if let Some(deps) = self.deps.get(&name) {
                // Push deps so they resolve after the current plugin; reverse keeps their order.
                for dep in deps.iter().rev() {
                    if !out.contains(dep) {
                        stack.push(dep.clone());
                    }
                }
            }
        }
        out
    }

    fn lookup(&self, name: &PluginName) -> Result<&(PluginBuilder, PluginFingerprint)> {
        self.builders.get(name).ok_or_else(|| {
            let mut known: Vec<&str> = self.builders.keys().map(|k| k.as_str()).collect();
            known.sort();
            anyhow!(
                "config names unknown plugin '{}' — none is registered. Known plugins: {:?}",
                name,
                known
            )
        })
    }

    /// Build the configured plugin's parts by name. Fails — by NAME, listing what
    /// IS known — if config names a plugin none registered.
    pub fn build(&self, name: &PluginName, deps: &PluginDeps) -> Result<PluginParts> {
        (self.lookup(name)?.0)(deps)
    }

    /// The plugin's config fingerprint under this snapshot — the gateway compares
    /// it across generations to decide reuse vs rebuild.
    pub fn fingerprint(&self, name: &PluginName, cfg: &ConfigSnapshot) -> Result<String> {
        Ok((self.lookup(name)?.1)(cfg))
    }
}

/// A plugin module self-registers by submitting one of these (FINDING F18).
/// There is NO central list: the registry is assembled from every submission at
/// link time. Adding a plugin = a new file with a `submit!` — the `core/` runtime
/// and this module never change. The only thing the core fixes is the
/// `Stage` enum (the invariant middleware path); a plugin declares which Stage
/// it attaches to via `Middleware::stage()`.
pub struct PluginRegistrar(pub fn(&mut PluginRegistry));
inventory::collect!(PluginRegistrar);

/// Assemble the registry from all link-time self-registrations.
pub fn registry() -> PluginRegistry {
    let mut r = PluginRegistry::new();
    for registrar in inventory::iter::<PluginRegistrar> {
        (registrar.0)(&mut r);
    }
    r
}
