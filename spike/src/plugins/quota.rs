//! Quota — the `quota` plugin: per-tenant request quotas + fairness (the rate-limit family).
//!
//! Where Chapter 15 `ratelimit` limits per **provider** (the upstream scope — protects the
//! *provider*), `quota` limits per **tenant** (the caller scope — *fairness*, so one customer can't
//! exhaust another). It's the SAME primitive sampled at a different **subject** (CONTROL-MODEL.md
//! §3a): the generic [`Meter`], keyed by the resolved tenant instead of the provider. No new
//! state machinery — `+1 per call, compare to the cap`, on a per-tenant key.
//!
//! A pre-dispatch policy middleware (`Surface::Action`): it `requires` the auth context (it keys on
//! the resolved identity's tenant) and rejects **429** when that tenant is over its quota — before
//! any dial. A per-tenant `override` beats the default `limit`.

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use serde::Deserialize;

use crate::core::runtime::action::{Action, ActionKind, ReactiveAction};
use crate::core::runtime::capability::Capability;
use crate::core::runtime::context::ActionContext;
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;
use crate::domain::names::{Reason, StatusCode};
use crate::meter::{check_within, InMemoryMeter, Meter};

/// `[plugins.quota]` — a default per-tenant `limit`, with optional per-tenant `overrides`.
#[derive(Debug, Clone, Deserialize)]
pub struct QuotaConfig {
    /// The default quota every tenant gets (independently).
    pub limit: u32,
    /// Per-tenant overrides — a named tenant gets its own `limit` instead of the default.
    #[serde(default)]
    pub overrides: Vec<TenantLimit>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TenantLimit {
    pub tenant: String,
    pub limit: u32,
}

struct QuotaMiddleware {
    meter: Arc<dyn Meter>,
    default_limit: u32,
    overrides: Vec<TenantLimit>,
}

impl QuotaMiddleware {
    fn limit_for(&self, tenant: &str) -> u32 {
        self.overrides.iter().find(|o| o.tenant == tenant).map(|o| o.limit).unwrap_or(self.default_limit)
    }
}

#[async_trait]
impl Middleware for QuotaMiddleware {
    fn name(&self) -> &'static str {
        "quota"
    }
    fn stage(&self) -> Stage {
        Stage::PRE_EFFECT_POLICY // pre-dispatch: a blocked call is never dialed
    }
    fn requires(&self) -> Vec<Capability> {
        vec![Capability::AUTH_CONTEXT_RESOLVED] // keys on the resolved identity's tenant
    }
    fn surface(&self) -> Surface {
        Surface::Action // it BLOCKS (Reject) — pre-dispatch only
    }
    fn category(&self) -> Category {
        Category::Policy
    }

    async fn run(&self, ctx: &ActionContext) -> Result<Vec<Action>> {
        // Quota applies to an authenticated caller; an anonymous call carries no tenant to charge
        // (admission / ratelimit govern those). The SUBJECT is the tenant — that's the only thing
        // that differs from `ratelimit`'s per-provider scope; the Meter and the shape are identical.
        let Some(tenant) = ctx.identity.as_ref().map(|i| i.tenant.0.as_str()) else {
            return Ok(vec![]);
        };
        let limit = self.limit_for(tenant);
        if check_within(&*self.meter, tenant, limit as i64, None) {
            return Ok(vec![]); // within this tenant's quota — proceed
        }
        Ok(vec![Action::gateway(ActionKind::Reactive(ReactiveAction::Reject {
                status: StatusCode(429),
                reason: Reason::new(format!("quota exceeded for tenant '{tenant}'")),
            }), "quota")])
    }
}

/// Self-registration (F18). One `Meter` per gateway generation (counts persist across calls).
/// Content-required config: `[plugins.quota]` must set `limit`. Presence-enabled.
pub fn register(r: &mut crate::plugins::PluginRegistry) {
    r.register(
        "quota",
        |deps| {
            let cfg: QuotaConfig = deps
                .plugin_config("quota")?
                .ok_or_else(|| anyhow::anyhow!("[plugins.quota] requires a `limit`"))?;
            let meter: Arc<dyn Meter> = Arc::new(InMemoryMeter::new());
            Ok(crate::plugins::PluginParts::middleware(Arc::new(QuotaMiddleware {
                meter,
                default_limit: cfg.limit,
                overrides: cfg.overrides,
            })))
        },
        |cfg| {
            serde_json::to_string(&cfg.plugins.get(&crate::domain::names::PluginName::new("quota")))
                .unwrap_or_default()
        },
    );
}

inventory::submit! { crate::plugins::PluginRegistrar(register) }
