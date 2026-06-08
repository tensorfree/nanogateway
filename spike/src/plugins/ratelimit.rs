//! Rate-limit — the `ratelimit` plugin (Chapter 15): the falsification test of the whole
//! tool-governance claim, made behavioral.
//!
//! It is an ORDINARY pre-dispatch policy middleware — the same shape `authorize` has — that reads
//! ONE field every call resolves regardless of traffic shape (`ctx.upstream`, the bound upstream)
//! and rejects **429** when that scope is over its limit. There is NO branch on LLM-vs-tool: the
//! identical middleware, reading the identical field, governs an LLM provider and an MCP server.
//! That is the proof `tool-governance.md` asked for — and the core gains nothing (this is one more
//! plugin file; `core_is_frozen.rs` stays green).
//!
//! Block-is-pre-dispatch (authority shrinks across dispatch): rate-limit is `Surface::Action` and
//! runs at `PRE_EFFECT_POLICY`, so it can `Reject` before the upstream is dialed — a blocked call
//! never reaches the provider.

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;

use crate::core::runtime::action::{Action, ActionKind, ReactiveAction};
use crate::core::runtime::capability::Capability;
use crate::core::runtime::context::ActionContext;
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;
use crate::domain::names::{Reason, StatusCode};
use crate::meter::{check_within, InMemoryMeter, Meter};
use crate::ratelimit::RateLimitConfig;

struct RateLimitMiddleware {
    meter: Arc<dyn Meter>,
    limit: u32,
}

#[async_trait]
impl Middleware for RateLimitMiddleware {
    fn name(&self) -> &'static str {
        "ratelimit"
    }
    fn stage(&self) -> Stage {
        Stage::PRE_EFFECT_POLICY // pre-dispatch: a blocked call is never dialed
    }
    fn requires(&self) -> Vec<Capability> {
        vec![Capability::UPSTREAM_RESOLVED] // needs the resolved upstream (its scope dimension)
    }
    fn surface(&self) -> Surface {
        Surface::Action // it BLOCKS (Reject) — pre-dispatch only
    }
    fn category(&self) -> Category {
        Category::Policy
    }

    async fn run(&self, ctx: &ActionContext) -> Result<Vec<Action>> {
        // The UNIFORM scope — present for every traffic shape (an LLM provider, an MCP server).
        // The middleware reads this one field and never branches on what the call IS.
        let Some(scope) = ctx.upstream.as_ref().map(|u| u.provider.0.as_str()) else {
            return Ok(vec![]); // nothing resolved (a 404 already happened) → nothing to limit
        };
        // A rate limit is `+1 per call, compare to the cap` on the generic Meter — window-less
        // (permanent count per scope) for the spike; a real limiter passes a time window.
        if check_within(&*self.meter, scope, self.limit as i64, None) {
            return Ok(vec![]); // within the limit — proceed
        }
        Ok(vec![Action::gateway(ActionKind::Reactive(ReactiveAction::Reject {
                status: StatusCode(429),
                reason: Reason::new(format!("rate limit exceeded for scope '{scope}'")),
            }), "ratelimit")])
    }
}

/// Self-registration (F18). The Meter (its counters) is built ONCE here, per gateway generation,
/// and shared by the middleware — so counts persist across calls. Content-required config: a
/// `[plugins.ratelimit]` block must set `limit` (no silent default). Presence-enabled.
pub fn register(r: &mut crate::plugins::PluginRegistry) {
    r.register(
        "ratelimit",
        |deps| {
            let cfg: RateLimitConfig = deps
                .plugin_config("ratelimit")?
                .ok_or_else(|| anyhow::anyhow!("[plugins.ratelimit] requires a `limit`"))?;
            let meter: Arc<dyn Meter> = Arc::new(InMemoryMeter::new());
            Ok(crate::plugins::PluginParts::middleware(Arc::new(RateLimitMiddleware {
                meter,
                limit: cfg.limit,
            })))
        },
        // Fingerprint the plugin's own config slice (JSON, matching every other plugin) so a
        // hot-reload that changes the limit rebuilds the limiter.
        |cfg| {
            serde_json::to_string(
                &cfg.plugins.get(&crate::domain::names::PluginName::new("ratelimit")),
            )
            .unwrap_or_default()
        },
    );
}

inventory::submit! { crate::plugins::PluginRegistrar(register) }
