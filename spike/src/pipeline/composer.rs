//! Composer — DAG resolution + per-call Pipeline composition.
//!
//! Per behavior.md → Pipeline composition is per-call resolved:
//!   * Stage 0 (ingress): the **route** determines the *base composition* —
//!     precomputed at gateway start for each registered route.
//!   * Stages 1–2 (auth-resolve, scope-resolve): the composition is *refined*
//!     once Tenant + Workspace + Identity attributes are known.
//!   * After Stage 2, composition is frozen for the call.
//!
//! Per properties.md → Determinism: Layer dependency resolution is a
//! topological sort over the Capability DAG. Missing or circular dependencies
//! fail-fast at boot. Tie-breaks use a deterministic hash of the Middleware name.
//!
//! Per properties.md → Hot reload (MVCC): `Composition` is wrapped in `Arc`;
//! new config produces a new `Arc<Composition>`; in-flight calls keep their
//! reference; old composition is released when refcount hits zero. The actual
//! Layer-drain GC is a TODO (see `version.rs`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use anyhow::{anyhow, Context as _, Result};

use super::context::ActionContext;
use super::layer::{Capability, Layer, RouteContext};
use super::middleware::Middleware;
use super::stage::Stage;
use crate::config::provider::ConfigSnapshot;
use crate::domain::names::RoutePath;
use crate::layers::{self, LayerDeps};

/// A resolved Middleware composition for one route. Ordered per Stage; within
/// a Stage, deterministic order via topological sort of Capability dependencies
/// (tie-broken by Middleware name hash).
pub struct Composition {
    pub route: RoutePath,
    pub by_stage: BTreeMap<Stage, Vec<Arc<dyn Middleware>>>,
}

impl Composition {
    pub fn middlewares_at(&self, stage: Stage) -> &[Arc<dyn Middleware>] {
        self.by_stage.get(&stage).map(|v| v.as_slice()).unwrap_or(&[])
    }
}

/// The Composer holds the resolved Layer set and produces per-route
/// `Arc<Composition>`s. New config → rebuild via `Composer::build()` — the new
/// Composer holds a *new* Arc per route; in-flight calls referencing the old
/// Arc are unaffected.
#[derive(Clone)]
pub struct Composer {
    /// Per-route base composition. Cloned (Arc) by callers on Stage 0.
    routes: Arc<HashMap<RoutePath, Arc<Composition>>>,
    /// Registered Layers — kept for refinement at Stage 1-2 (per-Tenant Layer
    /// enablement could add Middlewares post-auth).
    #[allow(dead_code)]
    layers: Arc<Vec<Arc<dyn Layer>>>,
}

impl Composer {
    /// Build the Composer from a config snapshot. Fail-fast on missing or
    /// circular Capability dependencies (per properties.md → Determinism).
    pub fn build(snapshot: &ConfigSnapshot, deps: &LayerDeps) -> Result<Self> {
        // Instantiate Layers from the config. In real code each Layer would
        // come from a plugin registry; the spike hardcodes them.
        // Layers self-register (FINDING F18): no god-`match`. The registry is
        // the dual of `providers::registry()`; the Composer just builds the
        // enabled set by name. Construction logic lives WITH each plugin.
        let layer_registry = layers::registry();
        let mut layer_objs: Vec<Arc<dyn Layer>> = Vec::new();
        for layer_name in &snapshot.enable {
            let layer = layer_registry
                .build(layer_name, deps)
                .with_context(|| format!("building layer '{}'", layer_name))?;
            layer_objs.push(layer);
        }

        // DAG resolution: provided Capabilities → providers.
        let mut providers: HashMap<Capability, Vec<usize>> = HashMap::new();
        for (idx, layer) in layer_objs.iter().enumerate() {
            for cap in layer.provides() {
                providers.entry(cap).or_default().push(idx);
            }
        }

        // Check requires resolves to providers; fail-fast on missing.
        for layer in &layer_objs {
            for req in layer.requires() {
                if !providers.contains_key(&req) {
                    return Err(anyhow!(
                        "layer '{}' requires capability '{}' but no layer provides it",
                        layer.name(),
                        req.0
                    ));
                }
            }
        }

        // Topological sort over Layer dependencies. Detect cycles.
        let order = topo_sort_layers(&layer_objs, &providers)?;

        // FINDING F4: the route surface is a PROJECTION of configured Providers.
        // Instantiate each Provider, then resolve the routes it mounts through
        // the RouteTable — which FAILS FAST on mount conflicts (FINDING F12),
        // naming both colliding sources. No silent last-write-wins. No
        // Provider → no route.
        use crate::domain::provider::Provider;
        use crate::pipeline::route_table::{MountSource, RouteTable};
        // Vendor identity is code (F13): config references a known provider by
        // key; the registry builds it with its baked-in transport/wire/catalog.
        let registry = crate::providers::registry();
        let backends: Vec<Box<dyn Provider>> = snapshot
            .providers
            .iter()
            .map(|key| registry.build(key))
            .collect::<Result<_>>()?;
        let table = RouteTable::resolve(
            backends
                .iter()
                .map(|p| (MountSource::provider(&p.id().0), p.routes())),
        )
        .map_err(|conflict| anyhow!("{}", conflict))?;

        // Per resolved route, build the base composition. A Layer keys its
        // applicability on path/domain only — the core passes no plugin
        // vocabulary (F15). Per-call behavior (cache hit/replay) is decided at
        // runtime by the plugin, not by composition.
        let mut routes: HashMap<RoutePath, Arc<Composition>> = HashMap::new();
        for mount in table.mounts() {
            let route_ctx = RouteContext {
                path: &mount.path,
                domain: mount.domain,
            };
            let applicable: Vec<&Arc<dyn Layer>> = order
                .iter()
                .map(|&i| &layer_objs[i])
                .filter(|l| l.applies_to_route(&route_ctx))
                .collect();

            // `applicable` is already in topological (Capability-DAG) order,
            // with ties broken deterministically by Layer name in the topo
            // sort. Pushing in that order preserves DAG order *within* each
            // Stage too — so a Middleware that requires a Capability runs
            // after the Middleware that provides it, even at the same Stage.
            //
            // (Earlier this re-sorted by Middleware name, which destroyed DAG
            // order — `extract-usage` ran before `pricing` only by alphabetical
            // luck. Now it's a real dependency: pricing requires USAGE_EXTRACTED.)
            let mut by_stage: BTreeMap<Stage, Vec<Arc<dyn Middleware>>> = BTreeMap::new();
            for layer in &applicable {
                for mw in layer.middlewares() {
                    by_stage.entry(mw.stage()).or_default().push(mw);
                }
            }

            let composition = Arc::new(Composition {
                route: mount.path.clone(),
                by_stage,
            });
            routes.insert(mount.path.clone(), composition);
        }

        Ok(Self {
            routes: Arc::new(routes),
            layers: Arc::new(layer_objs),
        })
    }

    pub fn route_count(&self) -> usize {
        self.routes.len()
    }

    /// Resolve base composition for a route — Stage 0.
    /// Per behavior.md: precomputed; *lookup* at call time, not rebuild.
    pub fn base_composition(&self, route: &RoutePath) -> Option<Arc<Composition>> {
        self.routes.get(route).cloned()
    }

    /// Refine after Stage 2. Spike simplification: identity refinement is a
    /// no-op — base composition is used as-is. The real implementation would
    /// add per-Tenant / per-Workspace Layers here.
    pub fn refine(
        &self,
        base: Arc<Composition>,
        _ctx: &ActionContext,
    ) -> Arc<Composition> {
        base
    }
}

fn topo_sort_layers(
    layers: &[Arc<dyn Layer>],
    providers: &HashMap<Capability, Vec<usize>>,
) -> Result<Vec<usize>> {
    // Kahn's algorithm. Stable: ties broken by Layer name for determinism.
    let n = layers.len();
    let mut in_degree: HashMap<usize, usize> = (0..n).map(|i| (i, 0)).collect();
    let mut edges: HashMap<usize, HashSet<usize>> = HashMap::new();
    for (idx, layer) in layers.iter().enumerate() {
        for req in layer.requires() {
            for &provider_idx in providers.get(&req).unwrap_or(&Vec::new()) {
                if provider_idx != idx {
                    edges.entry(provider_idx).or_default().insert(idx);
                    *in_degree.entry(idx).or_insert(0) += 1;
                }
            }
        }
    }
    let mut frontier: Vec<usize> = (0..n).filter(|i| in_degree[i] == 0).collect();
    frontier.sort_by_key(|&i| layers[i].name());
    let mut out = Vec::new();
    while let Some(idx) = frontier.pop() {
        out.push(idx);
        if let Some(deps) = edges.get(&idx).cloned() {
            for d in deps {
                let cur = in_degree.get_mut(&d).unwrap();
                *cur -= 1;
                if *cur == 0 {
                    frontier.push(d);
                    frontier.sort_by_key(|&i| layers[i].name());
                }
            }
        }
    }
    if out.len() != n {
        return Err(anyhow!("circular Capability dependency in Layer graph"));
    }
    Ok(out)
}
