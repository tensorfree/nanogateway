//! `[plugins.pricing]` config — a per-provider, per-model price table.
//!
//! Schema:
//!
//! ```toml
//! [plugins.pricing.providers.openai.models."gpt-4-turbo"]
//! input_per_million_usd = 10.0
//! output_per_million_usd = 30.0
//! cached_input_per_million_usd = 5.0
//!
//! [plugins.pricing.providers.anthropic.models."claude-opus-4"]
//! input_per_million_usd = 15.0
//! output_per_million_usd = 75.0
//! cache_read_per_million_usd = 1.5
//! cache_write_per_million_usd = 18.75
//! ```

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PricingConfig {
    /// Provider → model → price entry. Keys match the URL's first path
    /// segment (provider) and the `model` field in the request/response
    /// body (model).
    #[serde(default)]
    pub providers: HashMap<String, ProviderPricing>,

    /// Provider-name aliasing — when a request hits `/anthropic_eu` but
    /// the price table is keyed under `anthropic`, declare
    /// `aliases.anthropic_eu = "anthropic"`. Cheaper than duplicating
    /// the model table for every regional deployment.
    #[serde(default)]
    pub aliases: HashMap<String, String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderPricing {
    /// Model name (e.g. `"gpt-4-turbo"`, `"claude-opus-4"`) → price.
    /// Lookup is exact-match by default.
    #[serde(default)]
    pub models: HashMap<String, PriceEntry>,
}

/// Prices are quoted per *million* tokens, the convention every provider
/// uses on their public pricing page. Computation: `tokens / 1_000_000 *
/// price_per_million`. `None` fields default to 0 (free), letting
/// operators omit cache pricing for models that don't have it.
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PriceEntry {
    #[serde(default)]
    pub input_per_million_usd: f64,
    #[serde(default)]
    pub output_per_million_usd: f64,
    /// Anthropic-style cache-read price (reading from prompt cache).
    /// OpenAI's `cached_tokens` discount maps onto this too.
    #[serde(default)]
    pub cached_input_per_million_usd: f64,
    /// Anthropic-style cache-write price (creating a cache entry).
    /// Usually higher than the input price.
    #[serde(default)]
    pub cache_write_per_million_usd: f64,
}

impl PricingConfig {
    /// Resolve a provider name through the alias table; returns the
    /// canonical key into `providers`.
    pub fn canonical_provider<'a>(&'a self, name: &'a str) -> &'a str {
        self.aliases.get(name).map(String::as_str).unwrap_or(name)
    }

    pub fn lookup(&self, provider: &str, model: &str) -> Option<&PriceEntry> {
        let canon = self.canonical_provider(provider);
        self.providers.get(canon)?.models.get(model)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_toml() {
        let src = r#"
            [providers.openai.models."gpt-4-turbo"]
            input_per_million_usd = 10.0
            output_per_million_usd = 30.0
            cached_input_per_million_usd = 5.0

            [providers.anthropic.models."claude-opus-4"]
            input_per_million_usd = 15.0
            output_per_million_usd = 75.0
            cache_write_per_million_usd = 18.75
            cached_input_per_million_usd = 1.5

            [aliases]
            anthropic_eu = "anthropic"
        "#;
        let cfg: PricingConfig = toml::from_str(src).unwrap();
        let e = cfg.lookup("openai", "gpt-4-turbo").unwrap();
        assert!((e.input_per_million_usd - 10.0).abs() < 1e-9);
        let e = cfg.lookup("anthropic_eu", "claude-opus-4").unwrap();
        assert!((e.cache_write_per_million_usd - 18.75).abs() < 1e-9);
        assert!(cfg.lookup("openai", "gpt-99").is_none());
    }
}
