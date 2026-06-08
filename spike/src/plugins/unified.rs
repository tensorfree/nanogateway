//! Unified — the `unified` plugin: produce the canonical `UnifiedCall`/`UnifiedResponse` ONCE.
//!
//! A POST-EFFECT enricher that parses the request + the collected answer through the provider's
//! wire adapter into the canonical shape, then publishes them via the CORE
//! `ContextUpdate::UnifiedCall` / `UnifiedResponse` actions (no core change — those variants
//! already exist). Any DOWNSTREAM consumer — `otel` today, audit later — then reads canonical
//! state off the context instead of re-parsing the wire bytes itself. One parse, many readers.
//!
//! It PROVIDES the `core.unified-call-ready` capability; a consumer REQUIRES it, so the composer
//! orders the consumer after `unified`. A consumer can also DECLARE `unified` as a plugin
//! dependency (`otel` does) so configuring it **auto-enables `unified`** — otherwise a consumer
//! that requires the capability with no provider fails the build (the capability edge, like
//! `pricing` on `usage`). Presence-enabled by `[plugins.unified]`, or pulled in by a dependent.

use std::sync::Arc;

use async_trait::async_trait;

use crate::core::runtime::action::{Action, ActionKind, ContextUpdate};
use crate::core::runtime::capability::Capability;
use crate::core::runtime::context::ActionContext;
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;
use crate::wire::WireFormatRegistry;

struct UnifiedMiddleware {
    formats: Arc<WireFormatRegistry>,
}

#[async_trait]
impl Middleware for UnifiedMiddleware {
    fn name(&self) -> &'static str {
        "unified"
    }
    fn stage(&self) -> Stage {
        Stage::RESPONSE_STREAM // post-effect: the answer has been collected
    }
    fn provides(&self) -> Vec<Capability> {
        // "Canonical call+response ready" — published together below; a consumer that requires
        // this is ordered after us and is guaranteed `unified` is in the composition.
        vec![Capability::UNIFIED_CALL_READY]
    }
    fn surface(&self) -> Surface {
        Surface::Observability // only enriches with canonical state; never blocks
    }
    fn category(&self) -> Category {
        Category::Enrichment
    }

    async fn run(&self, ctx: &ActionContext) -> anyhow::Result<Vec<Action>> {
        let (Some(req), Some(resp)) = (ctx.request.as_ref(), ctx.response.as_ref()) else {
            return Ok(vec![]);
        };
        // Canonicalize only a SUCCESSFUL answer — an error page isn't a modelable response (the
        // same discipline `usage`/`otel` use). No canonical response → downstream readers no-op.
        if !(200..300).contains(&resp.status.0) {
            return Ok(vec![]);
        }
        // A byte-blind target (passthrough / MCP) has no wire format → nothing to canonicalize.
        let Some(wire) = ctx.upstream.as_ref().and_then(|u| u.wire_format.as_ref()) else {
            return Ok(vec![]);
        };
        let Ok(adapter) = self.formats.get(wire) else { return Ok(vec![]) };
        // Parse BOTH halves through the SAME adapter — ONCE, here — and publish as canonical state.
        // An unparseable call/answer simply yields no canonical state (an enricher never fails the
        // call); a downstream reader then no-ops.
        let (Ok(call), Ok(answer)) =
            (adapter.parse_request(&req.body.0), adapter.parse_response(&resp.body()))
        else {
            return Ok(vec![]);
        };
        Ok(vec![
            Action::gateway(ActionKind::Context(ContextUpdate::UnifiedCall(call)), "unified"),
            Action::gateway(ActionKind::Context(ContextUpdate::UnifiedResponse(answer)), "unified"),
        ])
    }
}

/// Self-registration (F18). Reads the shared wire registry (the canonical parse). Constant
/// fingerprint (no plugin-specific config).
pub fn register(r: &mut crate::plugins::PluginRegistry) {
    r.register(
        "unified",
        |deps| {
            let formats = deps.services.require::<WireFormatRegistry>()?;
            Ok(crate::plugins::PluginParts::middleware(Arc::new(UnifiedMiddleware { formats })))
        },
        |_cfg| String::new(),
    );
}

inventory::submit! { crate::plugins::PluginRegistrar(register) }
