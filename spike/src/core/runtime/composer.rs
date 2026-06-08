//! Composer — DAG resolution + per-call Pipeline composition.
//!
//! Per behavior.md → Pipeline composition is per-call resolved:
//!   * Stage 0 (ingress): the **route** determines the *base composition* —
//!     precomputed at gateway start for each registered route.
//!   * Stages 1–2 (auth-resolve, scope-resolve): the composition is *refined*
//!     once Tenant + Workspace + Identity attributes are known.
//!   * After Stage 2, composition is frozen for the call.
//!
//! Per properties.md → Determinism: Middleware dependency resolution is a
//! topological sort over the Capability DAG. Missing or circular dependencies
//! fail-fast at boot. Tie-breaks use a deterministic hash of the Middleware name.
//!
//! Per properties.md → Hot reload (MVCC): `Composition` is wrapped in `Arc`;
//! new config produces a new `Arc<Composition>`; in-flight calls keep their
//! reference; old composition is released when refcount hits zero. The actual
//! plugin-drain GC is a TODO (see `version.rs`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use anyhow::{anyhow, bail, Result};

use super::context::ActionContext;
use super::effector::Effector;
use super::capability::{Capability, RouteContext};
use super::middleware::{Middleware, Surface};
use super::stage::Stage;
use crate::config::manager::ConfigSnapshot;
use crate::domain::names::{PluginName, RoutePath};
use crate::domain::provider::RouteMount;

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

/// The Composer holds the resolved middleware set and produces per-route
/// `Arc<Composition>`s. New config → rebuild via `Composer::build()` — the new
/// Composer holds a *new* Arc per route; in-flight calls referencing the old
/// Arc are unaffected.
#[derive(Clone)]
pub struct Composer {
    /// Per-mount base composition (one per provider subtree). A request resolves
    /// to the composition of the mount that `serves` it. Cloned (Arc) on Stage 0.
    routes: Arc<Vec<(RouteMount, Arc<Composition>)>>,
    /// The execution-plane effectors the active plugins contributed (F33),
    /// collected once at build; `serve` dispatches terminal Shortcuts here.
    effectors: Arc<Vec<Arc<dyn Effector>>>,
    /// Operator-configured per-call refinement rules (FINDING F23). Applied in
    /// `refine()` once the Identity's roles are known.
    refine_rules: Arc<Vec<crate::config::manager::RefineRule>>,
}

impl Composer {
    /// Compose the gateway from a config snapshot and the **already-built** plugin
    /// instances (middlewares + effectors) the gateway resolved (reusing the ones
    /// whose config was unchanged — see `Gateway::build`). The Composer does only
    /// the plugin-AGNOSTIC work: resolve the Capability DAG and project the route
    /// surface. Fail-fast on missing or circular dependencies (per properties.md →
    /// Determinism).
    pub fn compose(
        snapshot: &ConfigSnapshot,
        middlewares: Vec<Arc<dyn Middleware>>,
        effectors: Vec<Arc<dyn Effector>>,
    ) -> Result<Self> {
        // DAG resolution at MIDDLEWARE granularity (the unit that runs): provided
        // Capabilities → the middlewares that provide them.
        let mut providers: HashMap<Capability, Vec<usize>> = HashMap::new();
        for (idx, mw) in middlewares.iter().enumerate() {
            for cap in mw.provides() {
                providers.entry(cap).or_default().push(idx);
            }
        }

        // Check requires resolves to providers; fail-fast on missing.
        for mw in &middlewares {
            for req in mw.requires() {
                if !providers.contains_key(&req) {
                    return Err(anyhow!(
                        "plugin '{}' requires capability '{}' but nothing provides it",
                        mw.name(),
                        req.0
                    ));
                }
            }
        }

        // STRUCTURAL RULE — post-effect can't BLOCK. Past Effect the call has gone
        // out; a `Reject` is meaningless (you can't un-send the answer). The post plane
        // may only OBSERVE (record/enrich) and, in flight, CANCEL — never deny. So a
        // middleware whose EFFECTIVE priority is after Effect MUST be
        // `Surface::Observability`; anything else fails the build (fail-fast). This makes
        // "block is pre-effect only" a structural guarantee, not a convention — and it's
        // per-MIDDLEWARE, so a plugin can still span both planes (an Action pre-half + an
        // Observability post-half, like the recorder).
        ensure_post_effect_nonblocking(&middlewares, &snapshot.priority)?;

        // R7 — validate operator `[[refine]]` rules at BUILD, so a bad rule fails fast instead of
        // silently bypassing or no-opping at request time. A `drop` name that matches no middleware
        // is a typo (it would silently never fire); a name that IS a security keystone
        // (`droppable() == false`, i.e. authorize/credentials) is REFUSED outright — authorization
        // and credential injection are structurally un-refinable (the F24 contract).
        {
            let by_name: HashMap<&str, bool> =
                middlewares.iter().map(|mw| (mw.name(), mw.droppable())).collect();
            for rule in snapshot.refine.iter() {
                for name in &rule.drop {
                    match by_name.get(name.as_str()) {
                        None => bail!(
                            "[[refine]] (when_role = {:?}) drops unknown middleware '{}' — no such plugin in the chain (typo?)",
                            rule.when_role, name.as_str()
                        ),
                        Some(false) => bail!(
                            "[[refine]] (when_role = {:?}) cannot drop security-critical middleware '{}' — authorization/credentials are never refinable",
                            rule.when_role, name.as_str()
                        ),
                        Some(true) => {}
                    }
                }
            }
        }

        // Each Middleware's effective priority: its declared Stage priority,
        // unless config overrides it by name (`priority = { "rate-limit" = 450 }`).
        let prio: Vec<Stage> = middlewares
            .iter()
            .map(|mw| effective_stage(mw.as_ref(), &snapshot.priority))
            .collect();

        // Priority-ordered topological sort over MIDDLEWARES. The Capability DAG
        // is the HARD constraint (a consumer never precedes its provider);
        // priority only decides among independent, ready middlewares (FINDING F22).
        let order = topo_sort(&middlewares, &providers, &prio)?;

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

        // Per resolved route, build the base composition. Middleware-grained route
        // scoping (`applies_to_route`) keeps a provider-scoped middleware (e.g. an
        // `auth` rule attached to one provider) out of other routes' chains —
        // decided HERE at build time (refinement runs after AuthResolve, too late
        // to keep it off another provider's chain). The core passes no plugin
        // vocabulary (F15); per-call behavior (cache hit/replay) is a runtime
        // decision the plugin makes, not composition.
        //
        // Pushing in `order` (the Capability-DAG topo order) preserves DAG order
        // WITHIN each Stage too — a consumer middleware runs after its provider,
        // even at the same Stage. Same-Stage peers with no edge between them must
        // commute (their relative order, broken by name for a stable build, is not
        // contractual — see behavior.md → Plugin+Capability Contract).
        let mut routes: Vec<(RouteMount, Arc<Composition>)> = Vec::new();
        for mount in table.mounts() {
            let route_ctx = RouteContext { path: &mount.path, traffic_kind: mount.traffic_kind };
            let mut by_stage: BTreeMap<Stage, Vec<Arc<dyn Middleware>>> = BTreeMap::new();
            for &i in &order {
                let mw = &middlewares[i];
                if !mw.applies_to_route(&route_ctx) {
                    continue;
                }
                by_stage.entry(effective_stage(mw.as_ref(), &snapshot.priority)).or_default().push(mw.clone());
            }

            let composition = Arc::new(Composition { route: mount.path.clone(), by_stage });
            routes.push((mount.clone(), composition));
        }

        Ok(Self {
            routes: Arc::new(routes),
            effectors: Arc::new(effectors),
            refine_rules: Arc::new(snapshot.refine.clone()),
        })
    }

    /// The execution-plane effectors contributed by the active plugins (F33) —
    /// collected once at build, dispatched to by `Gateway::serve`. The core knows
    /// only the `Effector` trait; which plugin provided one is invisible here.
    pub fn effectors(&self) -> Vec<Arc<dyn Effector>> {
        (*self.effectors).clone()
    }


    /// Resolve base composition for a route — Stage 0. Per behavior.md:
    /// precomputed; *lookup* at call time, not rebuild. Matches the mount that
    /// `serves` the path (a provider owns its whole subtree), so any path under a
    /// known provider resolves — only an unowned prefix is `None` (→ 404).
    pub fn base_composition(&self, route: &RoutePath) -> Option<Arc<Composition>> {
        self.routes.iter().find(|(m, _)| m.serves(route)).map(|(_, c)| c.clone())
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
                    // intrinsic per-call predicate excludes it (plugin's choice). A
                    // non-`droppable()` keystone (authorize/credentials) is NEVER removed by a
                    // config rule even if named — defense in depth behind the build-time refusal (R7).
                    let config_drop = dropped_by_config.contains(mw.name()) && mw.droppable();
                    let keep = !config_drop && mw.applies_to_call(ctx);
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

/// A Middleware's effective Stage (== its ordering position): a config override for
/// its name, else its declared `stage()`. Lower runs first. Stage *is* priority.
fn effective_stage(mw: &dyn Middleware, overrides: &HashMap<PluginName, Stage>) -> Stage {
    overrides
        .get(&PluginName::new(mw.name()))
        .copied()
        .unwrap_or_else(|| mw.stage())
}

/// Fail-fast if any middleware scheduled strictly AFTER Effect declares a blocking
/// surface. Post-effect is the observe/teardown plane (record, enrich, cancel-in-flight)
/// — never a gate. Uses the EFFECTIVE priority (so a config priority override that moves a
/// middleware across the Effect line is judged where it will actually run). `Effect`
/// itself (`relay`) is exempt — it IS the effect, not after it.
fn ensure_post_effect_nonblocking(
    middlewares: &[Arc<dyn Middleware>],
    overrides: &HashMap<PluginName, Stage>,
) -> Result<()> {
    for mw in middlewares {
        let prio = effective_stage(mw.as_ref(), overrides);
        if prio > Stage::EFFECT && mw.surface() != Surface::Observability {
            return Err(anyhow!(
                "plugin '{}' runs post-effect (priority {}) with a blocking surface ({:?}) — \
                 post-effect can only OBSERVE the answer (record / enrich / cancel-in-flight), \
                 never BLOCK it; a Reject is meaningful only before effect. Declare \
                 Surface::Observability.",
                mw.name(),
                prio,
                mw.surface(),
            ));
        }
    }
    Ok(())
}

fn topo_sort(
    middlewares: &[Arc<dyn Middleware>],
    providers: &HashMap<Capability, Vec<usize>>,
    prio: &[Stage],
) -> Result<Vec<usize>> {
    // Kahn's algorithm. The DAG is the hard constraint; among middlewares that
    // are simultaneously ready (in-degree 0), the one with the lowest effective
    // priority runs first. Ties are broken by name for a STABLE build only —
    // same-priority peers with no Capability edge must commute, so the order
    // among them is not contractual. A priority override reorders *independent*
    // middlewares but can NEVER place a consumer before its provider (F22).
    let n = middlewares.len();
    let mut in_degree: HashMap<usize, usize> = (0..n).map(|i| (i, 0)).collect();
    let mut edges: HashMap<usize, HashSet<usize>> = HashMap::new();
    for (idx, mw) in middlewares.iter().enumerate() {
        for req in mw.requires() {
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
        f.sort_by(|&a, &b| (prio[b], middlewares[b].name()).cmp(&(prio[a], middlewares[a].name())));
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
        return Err(anyhow!("circular Capability dependency in the middleware graph"));
    }
    Ok(out)
}

#[cfg(test)]
mod post_effect_rule_tests {
    // Mock middlewares use SYNTHETIC names only — the core is frozen and must name no
    // real plugin (`tests/core_is_frozen.rs` greps for that).
    use super::*;
    use crate::core::runtime::action::Action;
    use crate::core::runtime::middleware::Category;
    use async_trait::async_trait;

    struct Mock {
        name: &'static str,
        stage: Stage,
        surface: Surface,
    }

    #[async_trait]
    impl Middleware for Mock {
        fn name(&self) -> &'static str {
            self.name
        }
        fn stage(&self) -> Stage {
            self.stage
        }
        fn surface(&self) -> Surface {
            self.surface
        }
        fn category(&self) -> Category {
            Category::Other
        }
        async fn run(&self, _ctx: &ActionContext) -> Result<Vec<Action>> {
            Ok(vec![])
        }
    }

    fn mw(name: &'static str, stage: Stage, surface: Surface) -> Arc<dyn Middleware> {
        Arc::new(Mock { name, stage, surface })
    }

    /// A blocking surface AFTER Effect is a build error — you can't schedule a gate
    /// where there's nothing left to gate.
    #[test]
    fn post_effect_blocking_surface_is_rejected() {
        let mws = vec![mw("post-gate", Stage::RESPONSE_STREAM, Surface::Action)];
        let err = ensure_post_effect_nonblocking(&mws, &HashMap::new()).unwrap_err().to_string();
        assert!(err.contains("post-gate"), "names the offender: {err}");
        assert!(err.contains("post-effect"), "explains the rule: {err}");
    }

    /// The legitimate shapes all pass: an Observability observer post-effect, an Action
    /// gate PRE-effect, and the Effect stage itself — exempt at the boundary.
    #[test]
    fn pre_effect_action_and_post_effect_observability_are_allowed() {
        let mws = vec![
            mw("pre-gate", Stage::PRE_EFFECT_POLICY, Surface::Action),
            mw("dispatcher", Stage::EFFECT, Surface::Action),
            mw("post-observer", Stage::RESPONSE_STREAM, Surface::Observability),
            mw("post-auditor", Stage::AUDIT_EMIT, Surface::Observability),
        ];
        assert!(ensure_post_effect_nonblocking(&mws, &HashMap::new()).is_ok());
    }

    /// The check honors a config priority OVERRIDE: a middleware DECLARED pre-effect but
    /// pushed past Effect is judged where it actually runs — so a blocker can't sneak
    /// across the line via config either.
    #[test]
    fn priority_override_across_effect_is_caught() {
        let mws = vec![mw("shover", Stage::PRE_EFFECT_POLICY, Surface::Action)];
        let mut overrides = HashMap::new();
        overrides.insert(PluginName::new("shover"), Stage(850)); // shoved past Effect (800)
        assert!(ensure_post_effect_nonblocking(&mws, &overrides).is_err());
    }

    /// The open-axis claim, made a test: a middleware may declare ANY integer position —
    /// `Stage(650)` sits between `ROUTING` (600) and `TRANSLATE` (700) with no named const
    /// for it and no enum to extend. The pipeline buckets purely by the integer, so an
    /// arbitrary in-between value slots into the exact ordered position. This is what lets
    /// a new feature pick a lifecycle slot WITHOUT editing the core (no variant to add).
    #[test]
    fn an_arbitrary_integer_stage_orders_between_named_ones() {
        let unnamed = Stage(650); // deliberately not one of the named consts
        let mws = vec![
            mw("router", Stage::ROUTING, Surface::Observability),
            mw("in-between", unnamed, Surface::Observability),
            mw("translator", Stage::TRANSLATE, Surface::Observability),
        ];
        // A BTreeMap keyed by Stage is exactly how the composer buckets (`by_stage`);
        // iteration is ascending by the underlying integer, no enum in the path.
        let mut by_stage: BTreeMap<Stage, Vec<&'static str>> = BTreeMap::new();
        for m in &mws {
            by_stage.entry(m.stage()).or_default().push(m.name());
        }
        let order: Vec<&str> = by_stage.values().flatten().copied().collect();
        assert_eq!(order, vec!["router", "in-between", "translator"]);
        assert!(Stage::ROUTING < unnamed && unnamed < Stage::TRANSLATE);
    }
}
