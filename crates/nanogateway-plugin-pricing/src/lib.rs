//! Pricing plugin.
//!
//! Parses LLM usage tokens from the upstream response, looks up per-model
//! pricing from config, computes the request cost in USD, stashes the
//! result in `ctx.tags["cost.usd"]` (so downstream plugins like a future
//! budget enforcer can read it), and emits a Prometheus histogram with
//! `{provider, model, workspace}` labels for cost dashboards.
//!
//! Today's shape: subscribes to [`Phase::OnResponseEnd`] and asks for
//! buffered responses (`wants_buffered_response = true`). Recognizes
//! OpenAI- and Anthropic-shaped JSON `usage` blocks; gracefully skips
//! responses it can't parse (logging a warning, not failing the
//! request). Streaming-SSE responses are a follow-up — they'd need a
//! per-chunk SSE parser that extracts usage from the final chunk.

mod config;
mod factory;
mod parser;
mod plugin;

pub use config::{PriceEntry, PricingConfig, ProviderPricing};
pub use factory::{PRICING_ID, PricingFactory};
pub use parser::{ParsedUsage, UsageParseError};
pub use plugin::{PricingPlugin, PricingPluginError};
