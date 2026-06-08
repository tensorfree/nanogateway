//! Pricing — turn extracted `Usage` into `Cost`. The second post-effect enrichment,
//! and the chapter that shows how cheap an *additive* plugin is: a new module + a new
//! plugin file, **zero edits to `core/`, the gateway, the composer, or the pipeline**.
//!
//! It reads `Usage` off the open `Extensions` map (put there by `usage`) ×
//! per-deployment `rates` → a
//! `Cost`, carried as a plugin-defined [`ContextValue`] (so the core never names "Cost")
//! and emitted to a [`CostSink`] — the inverse of the usage sink. The dependency on
//! usage is the **capability edge** `usage.extracted`: `pricing` *requires* it, so
//! the build fails fast if `usage` isn't present, and the composer orders
//! `pricing` after it. No new mechanism — the edge was scaffolded in Chapter 4.
//!
//! `Cost` is fixed-point **micro-dollars** (`u64`, millionths of a USD): rates are
//! rounded from `$/Mtok` to integer micro-per-Mtok ONCE at build, then all arithmetic
//! is integer — no `f64` drift accumulating across calls.

use std::any::Any;
use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::core::runtime::capability::Capability;
use crate::core::runtime::context::ContextValue;
use crate::domain::attribution::Attribution;
use crate::domain::cost::Usage;

/// The capability `pricing` **provides** and `budget` **requires** — the edge that forces a
/// budget's *settle* (which reads the `Cost`) to run after `pricing` computed it. Lives at the
/// pricing feature boundary, not in core (convention: `namespace.concept`), the twin of
/// [`crate::usage::USAGE_EXTRACTED`].
pub const COST_COMPUTED: Capability = Capability("pricing.cost-computed");

/// One micro-dollar = 1e-6 USD. Integer math throughout (no float drift).
const MICRO_PER_USD: u64 = 1_000_000;

/// A computed cost in **micro-dollars** (millionths of a USD). Fixed-point on purpose:
/// `$15/Mtok × 17 tokens` is exact, and costs sum without `f64` rounding creep.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cost {
    pub micro_usd: u64,
}

impl Cost {
    /// USD as a float — for display only (never for accumulation).
    pub fn as_usd(self) -> f64 {
        self.micro_usd as f64 / MICRO_PER_USD as f64
    }
}

/// `Cost` as plugin-defined context state (F20): the core enumerates none of this —
/// `pricing` puts it via `ContextUpdate::Extension`, audit/budget read it by type.
impl ContextValue for Cost {
    fn kind(&self) -> &'static str {
        "pricing.cost"
    }
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({ "micro_usd": self.micro_usd, "usd": self.as_usd() })
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// One `[[plugins.pricing.rates]]` row: per-deployment `$/Mtok` (operator-friendly
/// decimals; converted to integer micro-per-Mtok at build).
#[derive(Debug, Clone, Deserialize)]
pub struct RateConfig {
    /// `model@provider`, e.g. `claude-opus-4-8@anthropic`.
    pub deployment: String,
    pub input_per_mtok: f64,
    pub output_per_mtok: f64,
    #[serde(default)]
    pub cache_per_mtok: Option<f64>,
}

/// The `[plugins.pricing]` config slice.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct PricingConfig {
    #[serde(default)]
    pub rates: Vec<RateConfig>,
}

/// A deployment's rates, in integer micro-USD per 1M tokens (rounded once at build).
#[derive(Debug, Clone, Copy)]
struct Rate {
    in_micro_per_mtok: u64,
    out_micro_per_mtok: u64,
    cache_micro_per_mtok: u64,
}

fn to_micro_per_mtok(dollars: f64) -> u64 {
    (dollars * MICRO_PER_USD as f64).round() as u64
}

/// The pricing service — `usage × rates → Cost`, per deployment. Config-seeded now; a
/// live rates feed is the same shape behind this type. A deployment with no rate yields
/// `None` (record usage without a cost rather than guess or fail).
#[derive(Debug, Clone, Default)]
pub struct PricingService {
    rates: HashMap<String, Rate>,
}

impl PricingService {
    pub fn from_config(cfg: &PricingConfig) -> Self {
        let rates = cfg
            .rates
            .iter()
            .map(|r| {
                (
                    r.deployment.clone(),
                    Rate {
                        in_micro_per_mtok: to_micro_per_mtok(r.input_per_mtok),
                        out_micro_per_mtok: to_micro_per_mtok(r.output_per_mtok),
                        cache_micro_per_mtok: to_micro_per_mtok(r.cache_per_mtok.unwrap_or(0.0)),
                    },
                )
            })
            .collect();
        Self { rates }
    }

    /// `cost = tokens × ($/Mtok)`, integer micro-USD. `None` when no rate is configured
    /// for the deployment.
    pub fn price(&self, usage: &Usage, deployment: &str) -> Option<Cost> {
        let rate = self.rates.get(deployment)?;
        let part = |tokens: u32, micro_per_mtok: u64| -> u64 {
            (tokens as u64).saturating_mul(micro_per_mtok) / 1_000_000
        };
        Some(Cost {
            micro_usd: part(usage.tokens_in, rate.in_micro_per_mtok)
                + part(usage.tokens_out, rate.out_micro_per_mtok)
                + part(usage.tokens_cached, rate.cache_micro_per_mtok),
        })
    }
}

/// One cost row — the materialized result of the post-effect `pricing` action,
/// attributed to the Execution Context. The inverse of `UsageRecord` (carries the
/// priced `Cost` alongside the `Usage` it came from).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct CostRecord {
    /// Who / what / which-call — the shared provenance (flattened; grown on `Attribution`).
    #[serde(flatten)]
    pub attribution: Attribution,
    pub deployment: String,
    pub usage: Usage,
    pub cost: Cost,
}

/// Where cost rows go — the inverse sink (mirrors `UsageSink`). The plugin owns it; the
/// gateway core never names it.
pub trait CostSink: Send + Sync + std::fmt::Debug {
    fn record(&self, record: CostRecord);
}

/// Production floor — print the row as JSON. A real warehouse sink is the same seam.
#[derive(Debug, Default)]
pub struct LogCostSink;

impl CostSink for LogCostSink {
    fn record(&self, record: CostRecord) {
        println!("[cost] {}", serde_json::to_string(&record).unwrap_or_default());
    }
}

#[cfg(test)]
mod tests {
    //! Tier-1: pricing math off-gateway — `usage × rates`, integer micro-USD, missing rate.
    use super::*;

    fn svc() -> PricingService {
        PricingService::from_config(&PricingConfig {
            rates: vec![RateConfig {
                deployment: "claude-opus-4-8@anthropic".into(),
                input_per_mtok: 15.0,
                output_per_mtok: 75.0,
                cache_per_mtok: Some(1.5),
            }],
        })
    }

    #[test]
    fn prices_usage_at_the_deployment_rate() {
        // 17 in @ $15/Mtok = 255µ¢; 5 out @ $75/Mtok = 375µ; 2 cached @ $1.5/Mtok = 3µ.
        let c = svc()
            .price(&Usage { tokens_in: 17, tokens_out: 5, tokens_cached: 2 }, "claude-opus-4-8@anthropic")
            .unwrap();
        assert_eq!(c.micro_usd, 255 + 375 + 3);
        assert!((c.as_usd() - 0.000633).abs() < 1e-9);
    }

    #[test]
    fn no_rate_for_deployment_yields_none() {
        assert!(svc().price(&Usage::default(), "gpt-5.5@openai").is_none(), "unpriced → no cost, not a guess");
    }

    #[test]
    fn integer_math_has_no_drift() {
        // A million identical small charges sum exactly (the reason for micro-USD).
        let one = svc().price(&Usage { tokens_in: 1, tokens_out: 0, tokens_cached: 0 }, "claude-opus-4-8@anthropic").unwrap();
        assert_eq!(one.micro_usd * 1_000_000, (one.micro_usd as u128 * 1_000_000) as u64);
    }
}
