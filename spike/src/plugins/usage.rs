//! Extract-usage — the FIRST plugin on the generic post-effect plane.
//!
//! It rides the same interface a pre-effect plugin uses: it declares its `Stage`
//! (`ResponseStream`) and a Capability it `provides` (`USAGE_EXTRACTED`), and the
//! engine drives it generically once `serve` has the answer. `serve` names nothing
//! about usage — this plugin is just one more middleware in the composed chain, the
//! post-effect twin of `resolve`/`auth`/`credentials`.
//!
//! What it does (an OBSERVABILITY middleware — never blocks): read the collected
//! response off `ctx.response`, delegate to the provider's **wire format** to pull
//! `Usage` out of the vendor-specific shape (the read-capability twin of
//! `resolve`'s `extract_model`), put `Usage` on the open `Extensions` map (as a
//! `UsageValue`), and emit a [`UsageRecord`] to the
//! `UsageSink`. Both the context update AND the emit are real Actions — the
//! post-Forward decision trace.
//!
//! **Per-provider extraction lives in the wire adapter, not here.** Each vendor
//! reports usage differently (Anthropic: `message_start` input + final
//! `message_delta` output; OpenAI: a trailing `usage` chunk under
//! `stream_options.include_usage`; …) — `WireFormatAdapter::extract_usage` owns that
//! difference, so this plugin is vendor-agnostic. Anthropic is implemented;
//! OpenAI/Gemini slot in by implementing `extract_usage` on their adapters.

use std::sync::Arc;

use async_trait::async_trait;

use crate::core::runtime::action::{
    Action, ActionKind, ContextUpdate, ImperativeAction, ImperativeEffect,
};
use crate::core::runtime::capability::Capability;
use crate::core::runtime::context::ActionContext;
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;
use crate::usage::{LogUsageSink, UsageRecord, UsageSink};
use crate::wire::WireFormatRegistry;

/// The imperative effect that writes one row to the sink (the open `Custom` plane,
/// F33). It holds its own deps (the sink Arc) and performs itself; the executor
/// names nothing.
#[derive(Debug)]
struct EmitUsage {
    sink: Arc<dyn UsageSink>,
    record: UsageRecord,
}

#[async_trait]
impl ImperativeEffect for EmitUsage {
    fn kind(&self) -> &'static str {
        "usage.record"
    }
    async fn perform(&self) {
        self.sink.record(self.record.clone());
    }
}

struct UsageMiddleware {
    formats: Arc<WireFormatRegistry>,
    sink: Arc<dyn UsageSink>,
}

#[async_trait]
impl Middleware for UsageMiddleware {
    fn name(&self) -> &'static str {
        "usage"
    }
    fn stage(&self) -> Stage {
        Stage::RESPONSE_STREAM // post-effect: runs on the collected answer
    }
    fn provides(&self) -> Vec<Capability> {
        vec![crate::usage::USAGE_EXTRACTED] // pricing requires this — token owned by the usage feature, not core
    }
    fn surface(&self) -> Surface {
        Surface::Observability // reads the answer, never blocks it
    }
    fn category(&self) -> Category {
        Category::Enrichment
    }

    async fn run(&self, ctx: &ActionContext) -> anyhow::Result<Vec<Action>> {
        // No answer (decision path) → nothing to read.
        let Some(resp) = ctx.response.as_ref() else { return Ok(vec![]) };
        // SUCCESS only: a non-2xx body carries no canonical usage (an error page,
        // a 429). Same discipline the recorder uses before it stores.
        if !(200..300).contains(&resp.status.0) {
            return Ok(vec![]);
        }
        // Delegate to the provider's wire format — it owns the vendor-specific shape
        // (and the per-provider streaming differences). Byte-blind passthrough / a
        // format with no usage → None, and we simply record nothing.
        let Some(wire) = ctx.upstream.as_ref().and_then(|u| u.wire_format.as_ref()) else {
            return Ok(vec![]);
        };
        let Ok(adapter) = self.formats.get(wire) else { return Ok(vec![]) };
        let Some(usage) = adapter.extract_usage(&resp.body()) else { return Ok(vec![]) };

        // The attributed row — cashes in the identity/model the chain already resolved.
        let record = UsageRecord {
            call_id: ctx.call_id.clone(),
            identity: ctx.identity.as_ref().map(|i| i.id.clone()),
            tenant: ctx.identity.as_ref().map(|i| i.tenant.0.clone()),
            model: ctx.model.clone(),
            usage,
        };

        // TWO actions — the post-Forward decision trace: put `Usage` on the OPEN
        // Extensions map (read by pricing/audit downstream, by type) AND emit the record
        // to the sink. Usage rides `Extension` like any feature value — it is NOT a core
        // `ContextUpdate` variant, so adding it cost the core nothing.
        Ok(vec![
            Action::gateway(ActionKind::Context(ContextUpdate::Extension(Arc::new(
                    crate::usage::UsageValue(usage),
                ))), "usage"),
            Action::gateway(ActionKind::Imperative(ImperativeAction::Custom(Arc::new(EmitUsage {
                    sink: Arc::clone(&self.sink),
                    record,
                }))), "usage"),
        ])
    }
}

/// Self-registration (F18). The plugin OWNS its sink — the gateway core never names
/// usage (it's an observability add-on, not the gateway's business domain). The sink
/// defaults to a log sink (production floor); a test injects an in-memory sink via the
/// generic `Services` seed, which the plugin picks up here by type. Presence-enabled by
/// `[plugins.usage]`; the `WireFormatRegistry` (vendor extraction) is the one
/// thing it reads from shared services. Constant fingerprint (no plugin-specific config).
pub fn register(r: &mut crate::plugins::PluginRegistry) {
    r.register(
        "usage",
        |deps| {
            let formats = deps.services.require::<WireFormatRegistry>()?;
            // The plugin owns its sink — the log floor (a real metrics/warehouse sink is the
            // same `UsageSink` seam). The core never names it.
            let sink: Arc<dyn UsageSink> = Arc::new(LogUsageSink);
            Ok(crate::plugins::PluginParts::middleware(Arc::new(UsageMiddleware {
                formats,
                sink,
            })))
        },
        |_cfg| String::new(),
    );
}

inventory::submit! { crate::plugins::PluginRegistrar(register) }
