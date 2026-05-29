//! Pricing Layer — the **cross-middleware-state stress case**.
//!
//! Pricing is the second link in the enrichment chain. It reads **three facts
//! from three different domains, produced by different upstream Middlewares**:
//!
//!   1. `Usage` (token counts)      — Cost & Usage domain, produced by `extract-usage`
//!   2. `DispatchTarget` (Deployment) → per-token rates — Targets domain, picked by `routing`
//!   3. `Identity.tenant` (org tier) → multiplier         — Auth domain, resolved by `auth-resolve`
//!
//! cost = (tokens_in/1000 × rate_in + tokens_out/1000 × rate_out) × org_multiplier
//!
//! This is what "injection of state across the middleware chain" means
//! concretely: a Middleware whose output depends on facts no single upstream
//! Middleware owns — they're composed through `ActionContext`. Rates +
//! multipliers come from this plugin's *own config slice* (per-plugin config).
//!
//! Ordering: pricing *requires* `USAGE_EXTRACTED` (provided by `extract-usage`)
//! so the DAG runs extract-usage first. Dependency, not name-luck.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::json;

use crate::domain::auth::TenantId;
use crate::domain::names::AnnotationKey;
use crate::domain::targets::DeploymentId;
use crate::core::runtime::action::{Action, ActionKind, ContextUpdate, DelegationSource};
use crate::core::runtime::context::{ActionContext, SourceKind};
use crate::core::runtime::layer::{Capability, Layer, RouteContext};
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;

/// Per-deployment rates + per-tenant multipliers — read from `plugins.pricing`.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct PricingConfig {
    /// Deployment id → (input rate per 1k, output rate per 1k).
    #[serde(default)]
    pub deployments: HashMap<DeploymentId, Rates>,
    /// Tenant id → cost multiplier (e.g. enterprise discount 0.85).
    #[serde(default)]
    pub tenant_multipliers: HashMap<TenantId, f64>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
pub struct Rates {
    pub input_per_1k: f64,
    pub output_per_1k: f64,
}

pub struct PricingLayer {
    config: PricingConfig,
}

impl PricingLayer {
    pub fn new(config: PricingConfig) -> Self {
        Self { config }
    }
}

impl Layer for PricingLayer {
    fn name(&self) -> &'static str { "pricing" }
    fn provides(&self) -> Vec<Capability> { vec![] }
    fn requires(&self) -> Vec<Capability> {
        vec![
            Capability::USAGE_EXTRACTED,          // ← forces extract-usage first
            Capability::DISPATCH_TARGET_RESOLVED, // Targets: which Deployment
            Capability::AUTH_CONTEXT_RESOLVED,    // Auth: which Tenant
        ]
    }
    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        vec![Arc::new(PricingMiddleware { config: self.config.clone() })]
    }
    fn applies_to_route(&self, route: &RouteContext<'_>) -> bool {
        route.traffic_kind == crate::domain::targets::TrafficKind::LlmCall
    }
}

struct PricingMiddleware {
    config: PricingConfig,
}

#[async_trait]
impl Middleware for PricingMiddleware {
    fn name(&self) -> &'static str { "pricing" }
    fn stage(&self) -> Stage { Stage::ResponseStream }
    fn surface(&self) -> Surface { Surface::Observability }
    fn category(&self) -> Category { Category::Enrichment }
    fn reads(&self) -> &'static [SourceKind] {
        // Three domains' worth of state, all consumed here.
        &[SourceKind::Usage, SourceKind::DispatchTarget, SourceKind::Identity]
    }

    async fn run(&self, ctx: &ActionContext) -> anyhow::Result<Vec<Action>> {
        let usage = ctx.usage.as_ref().expect("usage declared (extract-usage ran first)");
        let deployment = ctx.dispatch_target.as_ref().expect("dispatch-target declared");
        let identity = ctx.identity.as_ref().expect("identity declared");

        // Targets-domain fact: per-token rates for the picked Deployment.
        let rates = self.config.deployments.get(deployment).copied().unwrap_or(Rates {
            input_per_1k: 0.0,
            output_per_1k: 0.0,
        });

        // Auth-domain fact: this Tenant's pricing multiplier.
        let multiplier = self
            .config
            .tenant_multipliers
            .get(&identity.tenant)
            .copied()
            .unwrap_or(1.0);

        // Cost & Usage fact: actual tokens (from extract-usage).
        let base = (usage.tokens_in as f64 / 1000.0) * rates.input_per_1k
            + (usage.tokens_out as f64 / 1000.0) * rates.output_per_1k;
        let cost = base * multiplier;

        Ok(vec![Action {
            kind: ActionKind::Context(ContextUpdate::Annotation {
                key: AnnotationKey::new("pricing"),
                value: json!({
                    "deployment": deployment.0,
                    "tenant": identity.tenant.0,
                    "tokens_in": usage.tokens_in,
                    "tokens_out": usage.tokens_out,
                    "rate_in_per_1k": rates.input_per_1k,
                    "rate_out_per_1k": rates.output_per_1k,
                    "tenant_multiplier": multiplier,
                    "cost_usd": cost,
                }),
            }),
            delegation_source: DelegationSource::gateway_default("pricing.compute"),
            middleware: "pricing",
        }])
    }
}

#[cfg(test)]
mod tests {
    //! Proves the **3-source cross-domain enrichment**: pricing's output is a
    //! function of Usage (Cost&Usage) × Deployment rates (Targets) × Tenant
    //! multiplier (Auth) — none of which it produces itself.

    use super::*;
    use crate::domain::cost::Usage;
    use crate::core::runtime::test_fixtures::{llm_target, synthetic_context};

    fn config() -> PricingConfig {
        let mut deployments = HashMap::new();
        deployments.insert(
            DeploymentId("claude-opus-4-7@anthropic".into()),
            Rates { input_per_1k: 3.0, output_per_1k: 15.0 },
        );
        let mut tenant_multipliers = HashMap::new();
        tenant_multipliers.insert(TenantId("acme-enterprise".into()), 0.85);
        PricingConfig { deployments, tenant_multipliers }
    }

    fn extract(actions: &[Action]) -> serde_json::Value {
        for a in actions {
            if let ActionKind::Context(ContextUpdate::Annotation { key, value }) = &a.kind {
                if key.as_str() == "pricing" { return value.clone(); }
            }
        }
        panic!("no pricing annotation");
    }

    fn ctx_with(usage: Usage, tenant: &str) -> ActionContext {
        let mut ctx = synthetic_context(llm_target("claude-opus-4-7@anthropic"));
        ctx.dispatch_target = Some(DeploymentId("claude-opus-4-7@anthropic".into()));
        ctx.usage = Some(usage);
        ctx.identity.as_mut().unwrap().tenant = TenantId(tenant.into());
        ctx
    }

    #[tokio::test]
    async fn cost_is_tokens_times_rate() {
        // 1000 in @ $3/1k + 500 out @ $15/1k = 3.0 + 7.5 = 10.50, ×1.0
        let mw = PricingMiddleware { config: config() };
        let ctx = ctx_with(Usage { tokens_in: 1000, tokens_out: 500, tokens_cached: 0 }, "bigcorp");
        let p = extract(&mw.run(&ctx).await.unwrap());
        assert!((p["cost_usd"].as_f64().unwrap() - 10.50).abs() < 1e-9);
    }

    #[tokio::test]
    async fn enterprise_multiplier_applies() {
        // Same usage, acme-enterprise tenant → ×0.85 = 8.925
        let mw = PricingMiddleware { config: config() };
        let ctx = ctx_with(Usage { tokens_in: 1000, tokens_out: 500, tokens_cached: 0 }, "acme-enterprise");
        let p = extract(&mw.run(&ctx).await.unwrap());
        assert!((p["cost_usd"].as_f64().unwrap() - 8.925).abs() < 1e-9);
    }

    #[tokio::test]
    async fn cost_depends_on_all_three_sources() {
        // Zero tokens → zero cost regardless of rates/multiplier — proves
        // Usage is genuinely an input, not ignored.
        let mw = PricingMiddleware { config: config() };
        let ctx = ctx_with(Usage::default(), "acme-enterprise");
        let p = extract(&mw.run(&ctx).await.unwrap());
        assert_eq!(p["cost_usd"].as_f64().unwrap(), 0.0);
        // And the annotation surfaces all three inputs:
        assert_eq!(p["deployment"].as_str().unwrap(), "claude-opus-4-7@anthropic");
        assert_eq!(p["tenant"].as_str().unwrap(), "acme-enterprise");
        assert_eq!(p["tenant_multiplier"].as_f64().unwrap(), 0.85);
    }
}

/// Self-registration (FINDING F18): the plugin reads its OWN config slice here;
/// the core no longer knows pricing needs config.
pub fn register(r: &mut crate::layers::LayerRegistry) {
    r.register("pricing", |deps| {
        let config: PricingConfig = deps.plugin_config("pricing")?.unwrap_or_default();
        Ok(std::sync::Arc::new(PricingLayer::new(config)) as std::sync::Arc<dyn crate::core::runtime::layer::Layer>)
    });
}

// Link-time self-registration (FINDING F18): no central list names this layer.
inventory::submit! { crate::layers::LayerRegistrar(register) }
