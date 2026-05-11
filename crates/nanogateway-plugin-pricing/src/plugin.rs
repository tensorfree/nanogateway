//! The [`PricingPlugin`] — subscribes to [`Phase::OnResponseEnd`],
//! parses usage from the buffered response body, computes USD cost,
//! stashes it in `ctx.tags["cost.usd"]`, and emits a Prometheus
//! histogram for dashboards.

use async_trait::async_trait;
use nanogateway_plugin::{Phase, Plugin, RequestCtx, ResponseSummary};
use thiserror::Error;

use crate::config::{PriceEntry, PricingConfig};
use crate::parser::{ParsedUsage, parse_usage};

const PHASES: &[Phase] = &[Phase::OnResponseEnd];

/// Tag the plugin writes — readable by downstream plugins (future
/// budget enforcer reads `ctx.tags["cost.usd"]` to subtract from the
/// caller's budget).
pub const TAG_COST_USD: &str = "cost.usd";
/// Tag the plugin writes when usage parsing succeeded. `"true"` /
/// absent. Lets observability plugins know "this request was costed."
pub const TAG_COSTED: &str = "cost.costed";

/// Prometheus histogram name. Histogram instead of counter so we can
/// observe per-request distributions (p50/p95/p99 cost).
const METRIC_COST_HISTOGRAM: &str = "nanogateway_request_cost_usd";

#[derive(Debug, Error)]
pub enum PricingPluginError {
    // Reserved for future construction-time errors (e.g. invalid
    // pricing table). Empty today.
}

pub struct PricingPlugin {
    id: String,
    config: PricingConfig,
}

impl PricingPlugin {
    pub fn new(id: impl Into<String>, config: PricingConfig) -> Self {
        Self {
            id: id.into(),
            config,
        }
    }

    fn provider_from_path(path: &str) -> Option<&str> {
        path.strip_prefix('/')?
            .split('/')
            .next()
            .filter(|s| !s.is_empty())
    }

    /// Same algorithm as the v1 design doc's `compute_cost`:
    /// effective non-cached input = total input − cached input
    /// cost = (input_effective × rate_input)
    ///      + (cached × rate_cached)
    ///      + (output × rate_output)
    ///      + (cache_creation × rate_cache_write)
    /// All divided by 1e6 (rates are per-million-tokens).
    fn compute_cost(usage: &ParsedUsage, price: &PriceEntry) -> f64 {
        let billed_input = usage.input_tokens.saturating_sub(usage.cached_input_tokens);
        let f = |tokens: u64, rate: f64| (tokens as f64) * rate / 1_000_000.0;
        f(billed_input, price.input_per_million_usd)
            + f(
                usage.cached_input_tokens,
                price.cached_input_per_million_usd,
            )
            + f(usage.output_tokens, price.output_per_million_usd)
            + f(
                usage.cache_creation_input_tokens,
                price.cache_write_per_million_usd,
            )
    }
}

#[async_trait]
impl Plugin for PricingPlugin {
    fn id(&self) -> &str {
        &self.id
    }

    fn phases(&self) -> &[Phase] {
        PHASES
    }

    fn wants_buffered_response(&self) -> bool {
        // Need the full body to extract the `usage` block. Streaming
        // (SSE) responses can be supported later via on_response_chunk
        // + an SSE parser that pulls usage from the final event.
        true
    }

    async fn on_response_end(&self, ctx: &mut RequestCtx, summary: &ResponseSummary<'_>) {
        // 2xx-only — error responses don't carry usage in any provider's
        // format and we don't want to spam parse-failure logs on 4xx/5xx.
        if !summary.status.is_success() {
            return;
        }
        let Some(body) = summary.body else {
            tracing::debug!(
                plugin = %self.id,
                "pricing skipped: response body not buffered (streaming?)"
            );
            return;
        };

        // Skip explicit SSE content-types — the body buffer would be a
        // sequence of `data: {...}` lines, not a JSON document, and
        // we'd waste a parse attempt on every chunk-stream response
        // until we wire SSE-aware parsing.
        if summary
            .headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.starts_with("text/event-stream"))
        {
            return;
        }

        let usage = match parse_usage(body) {
            Ok(u) => u,
            Err(err) => {
                tracing::warn!(
                    plugin = %self.id,
                    error = %err,
                    "pricing: failed to extract usage from response body"
                );
                return;
            }
        };
        if usage.is_empty() {
            return;
        }

        // Provider key: first URL path segment. The proxy mounts
        // providers at `/<provider>/...`; this is the convention.
        let provider = match Self::provider_from_path(&ctx.request.path) {
            Some(p) => p,
            None => {
                tracing::warn!(plugin = %self.id, "pricing: no provider in path");
                return;
            }
        };
        // Model: prefer the response's echo; fall back to the request
        // body if buffered. v1 just uses the response; request-body
        // fallback is a follow-up that needs wants_buffered_request.
        let Some(model) = usage.model.as_deref() else {
            tracing::warn!(
                plugin = %self.id,
                provider,
                "pricing: response carries no model name"
            );
            return;
        };
        let price = match self.config.lookup(provider, model) {
            Some(p) => p,
            None => {
                tracing::warn!(
                    plugin = %self.id,
                    provider,
                    model,
                    "pricing: no price entry for this (provider, model)"
                );
                return;
            }
        };

        let cost = Self::compute_cost(&usage, price);
        // Stash in tags for downstream plugins. `{:.10}` keeps enough
        // precision for sub-cent-per-million-token costs without
        // scientific notation that downstream parsers might choke on.
        ctx.tags
            .insert(TAG_COST_USD.to_owned(), format!("{cost:.10}"));
        ctx.tags.insert(TAG_COSTED.to_owned(), "true".to_owned());

        let workspace = ctx
            .identity
            .workspace
            .as_deref()
            .unwrap_or("default")
            .to_owned();
        let provider_owned = provider.to_owned();
        let model_owned = model.to_owned();
        // Histogram so dashboards can observe per-request cost
        // distribution (p50/p95) AND total spend (sum() in PromQL).
        metrics::histogram!(
            METRIC_COST_HISTOGRAM,
            "provider" => provider_owned,
            "model" => model_owned,
            "workspace" => workspace,
        )
        .record(cost);

        tracing::debug!(
            plugin = %self.id,
            provider,
            model,
            input = usage.input_tokens,
            output = usage.output_tokens,
            cached = usage.cached_input_tokens,
            cost_usd = cost,
            "pricing: request costed"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use http::{HeaderMap, Method};
    use nanogateway_plugin::{
        CelEvaluator, Identity, InMemoryStateBackend, RequestSnapshot, TagMap,
    };

    use super::*;
    use crate::config::{PricingConfig, ProviderPricing};

    fn ctx(path: &str, workspace: Option<&str>) -> RequestCtx {
        RequestCtx {
            identity: Identity {
                workspace: workspace.map(str::to_owned),
                ..Default::default()
            },
            request: RequestSnapshot {
                method: Method::POST,
                path: path.to_owned(),
                headers: HeaderMap::new(),
                body: None,
            },
            tags: TagMap::new(),
            state_backend: Arc::new(InMemoryStateBackend::new()),
            cel: Arc::new(CelEvaluator::new()),
            pending_extensions: http::Extensions::new(),
        }
    }

    fn cfg_with(provider: &str, model: &str, entry: PriceEntry) -> PricingConfig {
        let mut cfg = PricingConfig::default();
        let mut models = std::collections::HashMap::new();
        models.insert(model.to_owned(), entry);
        cfg.providers
            .insert(provider.to_owned(), ProviderPricing { models });
        cfg
    }

    fn summary<'a>(
        status: u16,
        headers: &'a HeaderMap,
        body: Option<&'a bytes::Bytes>,
    ) -> ResponseSummary<'a> {
        ResponseSummary {
            status: http::StatusCode::from_u16(status).unwrap(),
            headers,
            bytes_seen: body.map(bytes::Bytes::len).unwrap_or(0),
            body,
        }
    }

    #[tokio::test]
    async fn openai_response_costed_correctly() {
        let plugin = PricingPlugin::new(
            "pricing",
            cfg_with(
                "openai",
                "gpt-4-turbo-2024",
                PriceEntry {
                    input_per_million_usd: 10.0,
                    output_per_million_usd: 30.0,
                    cached_input_per_million_usd: 5.0,
                    cache_write_per_million_usd: 0.0,
                },
            ),
        );
        let body = bytes::Bytes::from_static(
            br#"{"id":"x","model":"gpt-4-turbo-2024","usage":{
                "prompt_tokens":1000, "completion_tokens":500,
                "prompt_tokens_details":{"cached_tokens":200}}}"#,
        );
        let headers = HeaderMap::new();
        let mut c = ctx("/openai/v1/chat/completions", Some("acme"));
        plugin
            .on_response_end(&mut c, &summary(200, &headers, Some(&body)))
            .await;

        // input billed: 1000 - 200 = 800. cost = 800/1M * 10 + 200/1M * 5 + 500/1M * 30
        //             = 0.008 + 0.001 + 0.015 = 0.024 USD
        let cost_str = c.tags.get(TAG_COST_USD).expect("cost.usd written");
        let cost: f64 = cost_str.parse().unwrap();
        assert!(
            (cost - 0.024).abs() < 1e-9,
            "expected ~0.024 USD, got {cost}"
        );
        assert_eq!(c.tags.get(TAG_COSTED).map(String::as_str), Some("true"));
    }

    #[tokio::test]
    async fn anthropic_response_costed_correctly() {
        let plugin = PricingPlugin::new(
            "pricing",
            cfg_with(
                "anthropic",
                "claude-opus-4",
                PriceEntry {
                    input_per_million_usd: 15.0,
                    output_per_million_usd: 75.0,
                    cached_input_per_million_usd: 1.5,
                    cache_write_per_million_usd: 18.75,
                },
            ),
        );
        let body = bytes::Bytes::from_static(
            br#"{"id":"x","model":"claude-opus-4","usage":{
                "input_tokens":1000, "output_tokens":500,
                "cache_read_input_tokens":200,
                "cache_creation_input_tokens":100}}"#,
        );
        let headers = HeaderMap::new();
        let mut c = ctx("/anthropic/v1/messages", None);
        plugin
            .on_response_end(&mut c, &summary(200, &headers, Some(&body)))
            .await;

        // 1000-200=800 input billed @ 15.0/M = 0.012
        // 200 cached @ 1.5/M = 0.0003
        // 500 output @ 75.0/M = 0.0375
        // 100 cache-creation @ 18.75/M = 0.001875
        // total = 0.051675
        let cost: f64 = c.tags.get(TAG_COST_USD).unwrap().parse().unwrap();
        assert!(
            (cost - 0.051675).abs() < 1e-9,
            "expected ~0.051675 USD, got {cost}"
        );
    }

    #[tokio::test]
    async fn unmatched_model_skipped() {
        let plugin = PricingPlugin::new(
            "pricing",
            cfg_with("openai", "gpt-4-turbo", PriceEntry::default()),
        );
        let body = bytes::Bytes::from_static(
            br#"{"model":"some-other-model","usage":{"prompt_tokens":10,"completion_tokens":5}}"#,
        );
        let headers = HeaderMap::new();
        let mut c = ctx("/openai/v1/chat/completions", None);
        plugin
            .on_response_end(&mut c, &summary(200, &headers, Some(&body)))
            .await;
        assert!(!c.tags.contains_key(TAG_COST_USD));
        assert!(!c.tags.contains_key(TAG_COSTED));
    }

    #[tokio::test]
    async fn error_responses_skipped() {
        let plugin = PricingPlugin::new(
            "pricing",
            cfg_with("openai", "gpt-4-turbo", PriceEntry::default()),
        );
        let body = bytes::Bytes::from_static(br#"{"error":"rate_limited"}"#);
        let headers = HeaderMap::new();
        let mut c = ctx("/openai/v1/chat/completions", None);
        plugin
            .on_response_end(&mut c, &summary(429, &headers, Some(&body)))
            .await;
        assert!(!c.tags.contains_key(TAG_COST_USD));
    }

    #[tokio::test]
    async fn sse_content_type_skipped() {
        let plugin = PricingPlugin::new(
            "pricing",
            cfg_with("openai", "gpt-4-turbo", PriceEntry::default()),
        );
        // Body contents irrelevant — content-type alone short-circuits.
        let body = bytes::Bytes::from_static(b"data: {\"usage\":{}}\n\n");
        let mut headers = HeaderMap::new();
        headers.insert(
            "content-type",
            http::HeaderValue::from_static("text/event-stream"),
        );
        let mut c = ctx("/openai/v1/chat/completions", None);
        plugin
            .on_response_end(&mut c, &summary(200, &headers, Some(&body)))
            .await;
        assert!(!c.tags.contains_key(TAG_COST_USD));
    }

    #[tokio::test]
    async fn alias_resolves() {
        let mut cfg = cfg_with(
            "anthropic",
            "claude-opus-4",
            PriceEntry {
                input_per_million_usd: 15.0,
                output_per_million_usd: 75.0,
                cached_input_per_million_usd: 0.0,
                cache_write_per_million_usd: 0.0,
            },
        );
        cfg.aliases
            .insert("anthropic_eu".to_owned(), "anthropic".to_owned());
        let plugin = PricingPlugin::new("pricing", cfg);
        let body = bytes::Bytes::from_static(
            br#"{"model":"claude-opus-4","usage":{"input_tokens":1000,"output_tokens":0}}"#,
        );
        let headers = HeaderMap::new();
        let mut c = ctx("/anthropic_eu/v1/messages", None);
        plugin
            .on_response_end(&mut c, &summary(200, &headers, Some(&body)))
            .await;
        let cost: f64 = c.tags.get(TAG_COST_USD).unwrap().parse().unwrap();
        // 1000 input @ 15/M = 0.015
        assert!((cost - 0.015).abs() < 1e-9, "got {cost}");
    }
}
