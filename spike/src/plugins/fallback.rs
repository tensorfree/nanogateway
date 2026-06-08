//! Fallback — the `fallback` plugin (Chapter 10): when the primary target fails, re-dispatch
//! to an alternate THROUGH THE WHOLE PIPELINE (not a naked side-call).
//!
//! This plugin is PURE POLICY: it reads `[[plugins.fallback.rules]]` and, for the resolved
//! primary provider, produces a generic `DispatchPlan` (the ordered alternate `Upstream`s to try)
//! wrapped as a `RoutePlan::Sequential`. It NEVER dials, retries, or re-enters the engine —
//! `serve` owns the bounded re-dispatch loop and walks the plan. That separation is the whole
//! point: a strategy produces a *value*; only the engine drives control flow, so cycle-bounding
//! and the "every attempt re-runs the governed pipeline" invariant live in ONE place (core), not
//! scattered in a plugin.
//!
//! A `RoutingStrategy` — NOT a middleware. It runs after `resolve` set the primary and before any
//! dial, over a SCOPED `RoutingView` (the resolved primary + identity + a live-state seam), so its
//! inputs never park on the shared `ActionContext`. No matching chain → `None` → a plain
//! single-attempt call (Chapter 1). Enabled by `[plugins.fallback]`.

use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;

use crate::core::runtime::context::{DispatchAttempt, DispatchPlan};
use crate::core::runtime::routing::{RoutePlan, RoutingStrategy, RoutingView};
use crate::domain::names::PluginName;
use crate::domain::targets::ModelId;
use crate::providers::ProviderResolver;

/// `[plugins.fallback]` — per primary provider, the ordered alternates to try. Shares its
/// `rules`/`when`/`to` vocabulary with `fanout` (see CONTROL-MODEL.md): both are "match a primary →
/// a list of targets"; fallback's execution is sequential-on-failure, fanout's is concurrent.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct FallbackConfig {
    #[serde(default)]
    pub rules: Vec<Rule>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Rule {
    /// The PRIMARY provider this rule applies to (matched against the resolved upstream).
    pub when: String,
    /// Ordered alternate targets — each a provider (the gateway resolves where to dial) and an
    /// optional model to dispatch as. Tried sequentially, advancing on failure.
    pub to: Vec<Target>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Target {
    pub provider: String,
    #[serde(default)]
    pub model: Option<String>,
}

struct FallbackStrategy {
    rules: Vec<Rule>,
    resolver: Arc<ProviderResolver>,
}

#[async_trait]
impl RoutingStrategy for FallbackStrategy {
    fn name(&self) -> &'static str {
        "fallback"
    }

    async fn route(&self, view: &RoutingView<'_>) -> Option<RoutePlan> {
        let primary = view.primary.map(|u| u.provider.0.as_str())?;
        // The chain for THIS primary (matched on the resolved provider — so on a fallback
        // re-dispatch, the alternate's own chain applies, which is correct; cycles are bounded
        // by `serve` consuming the plan captured on attempt 0, not by this lookup).
        let rule = self.rules.iter().find(|r| r.when == primary)?;
        // Resolve each alternate provider → a concrete `Upstream` (where to dial). An
        // unknown/unmounted provider is skipped rather than failing the call.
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
        Some(RoutePlan::Sequential(DispatchPlan { candidates }))
    }
}

/// Self-registration (F18). Reads its chains config + the shared `ProviderResolver` (to turn
/// a fallback provider name into a concrete `Upstream`). Constant unless the chains or the
/// providers change.
pub fn register(r: &mut crate::plugins::PluginRegistry) {
    r.register(
        "fallback",
        |deps| {
            let cfg = deps.plugin_config::<FallbackConfig>("fallback")?.unwrap_or_default();
            let resolver = deps.services.require::<ProviderResolver>()?;
            Ok(crate::plugins::PluginParts::routing(Arc::new(FallbackStrategy {
                rules: cfg.rules,
                resolver,
            })))
        },
        // Plan depends on the chains AND the providers map (resolver), so fingerprint both.
        |cfg| {
            let chains = cfg.plugins.get(&PluginName::new("fallback"));
            format!(
                "{}|{}",
                serde_json::to_string(&chains).unwrap_or_default(),
                serde_json::to_string(&cfg.providers).unwrap_or_default(),
            )
        },
    );
}

inventory::submit! { crate::plugins::PluginRegistrar(register) }
