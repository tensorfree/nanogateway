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
use super::stage::{Priority, Stage};
use crate::config::manager::ConfigSnapshot;
use crate::domain::names::{LayerName, RoutePath};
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
    /// Operator-configured per-call refinement rules (FINDING F23). Applied in
    /// `refine()` once the Identity's roles are known.
    refine_rules: Arc<Vec<crate::config::manager::RefineRule>>,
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

        // Each Layer's effective priority: its plugin-declared Stage priority,
        // unless config overrides it (`priority = { "rate-limit" = 450 }`). A
        // Layer's priority is the min over its middlewares (its earliest point).
        let layer_prio: Vec<Priority> = layer_objs
            .iter()
            .map(|l| layer_priority(l.as_ref(), &snapshot.priority))
            .collect();

        // Priority-ordered topological sort. The Capability DAG is the HARD
        // constraint (a consumer never precedes its provider); effective
        // priority only decides among independent, ready Layers (FINDING F22).
        let order = topo_sort_layers(&layer_objs, &providers, &layer_prio)?;

        // FINDING F4: the route surface is a PROJECTION of configured Providers.
        // Instantiate each Provider, then resolve the routes it mounts through
        // the RouteTable — which FAILS FAST on mount conflicts (FINDING F12),
        // naming both colliding sources. No silent last-write-wins. No
        // Provider → no route.
        use crate::domain::provider::Provider;
        use crate::core::runtime::route_table::{MountSource, RouteTable};
        // Vendor identity is code (F13): config references a known provider by
        // key; the registry builds it with its baked-in transport/wire/catalog.
        let registry = crate::providers::registry();
        let backends: Vec<Box<dyn Provider>> = snapshot
            .providers
            .keys()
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
                traffic_kind: mount.traffic_kind,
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
                    // Middleware-grained route scoping (the twin of the Layer's
                    // `applies_to_route`): a Layer may contribute a Middleware to
                    // only *some* routes — e.g. an `auth` Layer attaching one rule
                    // to a specific provider. Decided HERE, at build time, because
                    // refinement runs after AuthResolve — too late to keep a
                    // provider-scoped auth Middleware off another provider's chain.
                    if !mw.applies_to_route(&route_ctx) {
                        continue;
                    }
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
            refine_rules: Arc::new(snapshot.refine.clone()),
        })
    }

    pub fn route_count(&self) -> usize {
        self.routes.len()
    }

    /// The execution-plane effectors contributed by the enabled Layers (F33) —
    /// collected once at build, dispatched to by `Gateway::serve`. The core knows
    /// only the `Effector` trait; which plugin provided one is invisible here.
    pub fn effectors(&self) -> Vec<Arc<dyn super::effector::Effector>> {
        self.layers.iter().filter_map(|l| l.effector()).collect()
    }


    /// Resolve base composition for a route — Stage 0.
    /// Per behavior.md: precomputed; *lookup* at call time, not rebuild.
    pub fn base_composition(&self, route: &RoutePath) -> Option<Arc<Composition>> {
        self.routes.get(route).cloned()
    }

    /// Refine the composition once auth + scope are resolved (FINDING F23).
    /// Drops every Middleware whose per-call predicate (`applies_to_call`)
    /// excludes it given the now-known context — e.g. a super-admin bypasses
    /// rate-limit, so the chain gets shorter for *this* call. Pure composition:
    /// a dropped Middleware never runs (no `if-skip` in bodies).
    ///
    /// Cheap in the common case: if nothing is dropped, the original `Arc` is
    /// returned (no allocation), so refinement is free for the 99% path.
    pub fn refine(&self, base: Arc<Composition>, ctx: &ActionContext) -> Arc<Composition> {
        // CONFIG policy: middlewares dropped because an operator `[[refine]]`
        // rule matches one of the authorizing Identity's roles. The role source
        // is the auth plugin; the policy is config; the dropped plugin is
        // ignorant (FINDING F23). Resolve the drop-set once.
        let roles = ctx.identity.as_ref().map(|i| &i.roles);
        let mut dropped_by_config: std::collections::HashSet<&str> = std::collections::HashSet::new();
        if let Some(roles) = roles {
            for rule in self.refine_rules.iter() {
                if roles.contains(&rule.when_role) {
                    for name in &rule.drop {
                        dropped_by_config.insert(name.as_str());
                    }
                }
            }
        }

        let mut changed = false;
        let mut by_stage: BTreeMap<Stage, Vec<Arc<dyn Middleware>>> = BTreeMap::new();
        for (stage, mws) in &base.by_stage {
            let kept: Vec<Arc<dyn Middleware>> = mws
                .iter()
                .filter(|mw| {
                    // Drop if a config rule drops it (operator policy) OR its own
                    // intrinsic per-call predicate excludes it (plugin's choice).
                    let keep = !dropped_by_config.contains(mw.name()) && mw.applies_to_call(ctx);
                    changed |= !keep;
                    keep
                })
                .cloned()
                .collect();
            if !kept.is_empty() {
                by_stage.insert(*stage, kept);
            }
        }
        if !changed {
            return base;
        }
        Arc::new(Composition { route: base.route.clone(), by_stage })
    }
}

/// A Layer's effective priority: the min over its middlewares of (config
/// override for that middleware's name, else the middleware's `stage()`
/// priority). The min is its earliest point in the pipeline. Lower runs first.
fn layer_priority(layer: &dyn Layer, overrides: &HashMap<LayerName, Priority>) -> Priority {
    layer
        .middlewares()
        .iter()
        .map(|mw| {
            overrides
                .get(&LayerName::new(mw.name()))
                .copied()
                .unwrap_or_else(|| mw.stage().priority())
        })
        .min()
        .unwrap_or(Stage::Ingress.priority())
}

fn topo_sort_layers(
    layers: &[Arc<dyn Layer>],
    providers: &HashMap<Capability, Vec<usize>>,
    prio: &[Priority],
) -> Result<Vec<usize>> {
    // Kahn's algorithm. The DAG is the hard constraint; among Layers that are
    // simultaneously ready (in-degree 0), the one with the lowest effective
    // priority runs first (ties broken by name for determinism). So a config
    // priority override reorders *independent* Layers but can NEVER place a
    // consumer before its provider (FINDING F22).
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
    // Keep the frontier sorted DESCENDING by (priority, name) so `pop()` (from
    // the end) always yields the smallest (priority, name) — the next to run.
    let sort_desc = |f: &mut Vec<usize>| {
        f.sort_by(|&a, &b| (prio[b], layers[b].name()).cmp(&(prio[a], layers[a].name())));
    };
    let mut frontier: Vec<usize> = (0..n).filter(|i| in_degree[i] == 0).collect();
    sort_desc(&mut frontier);
    let mut out = Vec::new();
    while let Some(idx) = frontier.pop() {
        out.push(idx);
        if let Some(deps) = edges.get(&idx).cloned() {
            for d in deps {
                let cur = in_degree.get_mut(&d).unwrap();
                *cur -= 1;
                if *cur == 0 {
                    frontier.push(d);
                    sort_desc(&mut frontier);
                }
            }
        }
    }
    if out.len() != n {
        return Err(anyhow!("circular Capability dependency in Layer graph"));
    }
    Ok(out)
}
