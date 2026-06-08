//! Fanout — the `fanout` plugin (Chapter 11): run several candidates CONCURRENTLY and reconcile.
//!
//! "Best-of-N" is the PRODUCT name; the mechanism is **fan out + reconcile**. This plugin is pure
//! POLICY: for a matching primary it produces a generic `FanOutPlan` (the extra candidates + a
//! `Reconciliation`) as a `RoutePlan::FanOut`, and contributes a `Selector` to pick the winner.
//! It NEVER dials — the engine owns the concurrent fan-out, the per-candidate accounting (every
//! candidate is billed), and running the selector. best-of-N = `Reconciliation::CollectAll` + this
//! selector. Routing (where the N calls go) and selection (which answer wins) are DISTINCT
//! contracts the plugin happens to contribute together.
//!
//! A `RoutingStrategy` (run after `resolve`; before the effect) over a scoped `RoutingView`. No
//! matching rule → `None` → a plain single dispatch. Enabled by `[plugins.fanout]`.

use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;

use crate::core::runtime::context::{
    ActionContext, CollectedResponse, DispatchAttempt, FanOutPlan, Reconciliation,
};
use crate::core::runtime::effector::Selector;
use crate::core::runtime::routing::{RoutePlan, RoutingStrategy, RoutingView};
use crate::domain::names::PluginName;
use crate::domain::targets::ModelId;
use crate::providers::ProviderResolver;

/// `[plugins.fanout]` — per primary provider, the extra candidates to run alongside it.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct FanoutConfig {
    #[serde(default)]
    pub rules: Vec<Rule>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Rule {
    /// The PRIMARY provider this fan-out applies to (matched against the resolved upstream).
    pub when: String,
    /// Targets to run CONCURRENTLY with the primary (N = 1 + these). Same `to` vocabulary as
    /// `fallback` (see CONTROL-MODEL.md) — the difference is execution (concurrent) + `reconcile`.
    pub to: Vec<Target>,
    /// How to reconcile the N answers. `collect-all` (default, best-of-N) runs all to completion
    /// and a selector picks; `first-success` (first-of-N / hedge) serves the first 2xx and cancels
    /// the rest. The product name lives HERE in config; the core knows only the mechanism.
    #[serde(default)]
    pub reconcile: ReconcileMode,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReconcileMode {
    #[default]
    CollectAll,
    FirstSuccess,
}

impl ReconcileMode {
    fn to_core(self) -> Reconciliation {
        match self {
            ReconcileMode::CollectAll => Reconciliation::CollectAll,
            // first-of-N cancels the losers (a hedge that keeps them would set this false).
            ReconcileMode::FirstSuccess => Reconciliation::FirstSuccess { cancel_losers: true },
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Target {
    pub provider: String,
    #[serde(default)]
    pub model: Option<String>,
}

struct FanoutStrategy {
    rules: Vec<Rule>,
    resolver: Arc<ProviderResolver>,
}

#[async_trait]
impl RoutingStrategy for FanoutStrategy {
    fn name(&self) -> &'static str {
        "fanout"
    }

    async fn route(&self, view: &RoutingView<'_>) -> Option<RoutePlan> {
        let primary = view.primary.map(|u| u.provider.0.as_str())?;
        let rule = self.rules.iter().find(|r| r.when == primary)?;
        let candidates: Vec<DispatchAttempt> = rule
            .to
            .iter()
            .filter_map(|t| {
                let upstream = self.resolver.resolve_provider(&t.provider)?;
                Some(DispatchAttempt { upstream, model: t.model.clone().map(ModelId) })
            })
            .collect();
        if candidates.is_empty() {
            return None;
        }
        Some(RoutePlan::FanOut(FanOutPlan { candidates, reconciliation: rule.reconcile.to_core() }))
    }
}

/// The deterministic reconciler for `CollectAll`: pick the candidate with the LONGEST answer
/// body. A hermetic stand-in for an LLM judge (which would run as a managed dispatch later) —
/// the point is the SEAM: the engine collected N governed answers and a plugin chose one. Reads
/// only byte length, so it's format-agnostic across the candidates' different wire shapes.
struct LongestBodySelector;

#[async_trait]
impl Selector for LongestBodySelector {
    fn applies(&self, _ctx: &ActionContext) -> bool {
        // The engine only consults a selector while reconciling a `CollectAll` fan-out, and this
        // plugin contributes the only one — so it applies whenever asked. (Routing no longer parks
        // the `FanOutPlan` on the context; a SECOND reconciler would discriminate on the candidate
        // answers / ctx here.)
        true
    }
    async fn select(&self, _ctx: &ActionContext, candidates: &[CollectedResponse]) -> usize {
        candidates
            .iter()
            .enumerate()
            .max_by_key(|(_, r)| r.body().len())
            .map(|(i, _)| i)
            .unwrap_or(0)
    }
}

/// Self-registration (F18). Contributes BOTH the routing strategy (produces the plan) and the
/// selector (reconciles `CollectAll`) — two DISTINCT contracts sharing nothing; the engine runs
/// each on its own plane.
pub fn register(r: &mut crate::plugins::PluginRegistry) {
    r.register(
        "fanout",
        |deps| {
            let cfg = deps.plugin_config::<FanoutConfig>("fanout")?.unwrap_or_default();
            let resolver = deps.services.require::<ProviderResolver>()?;
            Ok(crate::plugins::PluginParts {
                routing: vec![Arc::new(FanoutStrategy { rules: cfg.rules, resolver })],
                selectors: vec![Arc::new(LongestBodySelector)],
                ..Default::default()
            })
        },
        |cfg| {
            let rules = cfg.plugins.get(&PluginName::new("fanout"));
            format!(
                "{}|{}",
                serde_json::to_string(&rules).unwrap_or_default(),
                serde_json::to_string(&cfg.providers).unwrap_or_default(),
            )
        },
    );
}

inventory::submit! { crate::plugins::PluginRegistrar(register) }
