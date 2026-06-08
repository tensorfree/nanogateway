//! Guard — the `guard` plugin (Chapter 17): a pre-dispatch request guard.
//!
//! The smallest useful pre-dispatch protection, in the spirit of the early chapters: read the raw
//! inbound request and **reject before any work** when it violates a configured limit. The first
//! (and only, for now) rule is a body-size cap → **413 Payload Too Large**. It's an ordinary
//! `Surface::Action` middleware at `INGRESS` — the same shape `mcp` uses to 400 a malformed tool
//! call — so a blocked request is never authorized, never dialed. One plugin file; core frozen.
//!
//! Why its own plugin rather than a core check: a size cap is *policy* (which limit, on which
//! routes) the operator owns, not mechanism the gateway hardcodes — exactly like `timeout`'s
//! deadline. More guards (max header count, required content-type) are more knobs here, no core
//! change.

use anyhow::Result;
use async_trait::async_trait;

use crate::core::runtime::action::{Action, ActionKind, ReactiveAction};
use crate::core::runtime::context::ActionContext;
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;
use crate::domain::names::{Reason, StatusCode};

struct GuardMiddleware {
    max_body_bytes: usize,
}

#[async_trait]
impl Middleware for GuardMiddleware {
    fn name(&self) -> &'static str {
        "guard"
    }
    fn stage(&self) -> Stage {
        Stage::INGRESS // reject at the door — before auth, routing, dispatch
    }
    fn surface(&self) -> Surface {
        Surface::Action // it BLOCKS (Reject) — pre-dispatch only
    }
    fn category(&self) -> Category {
        Category::Policy
    }

    async fn run(&self, ctx: &ActionContext) -> Result<Vec<Action>> {
        let Some(request) = ctx.request.as_ref() else { return Ok(vec![]) };
        let size = request.body.0.len();
        if size <= self.max_body_bytes {
            return Ok(vec![]); // within the cap — proceed
        }
        Ok(vec![Action::gateway(ActionKind::Reactive(ReactiveAction::Reject {
                status: StatusCode(413),
                reason: Reason::new(format!(
                    "request body {size} bytes exceeds the {} byte limit",
                    self.max_body_bytes
                )),
            }), "guard")])
    }
}

/// The plugin's config slice (`[plugins.guard]`). Content-required: a `guard` block must set the
/// cap (no silent default — an unbounded "guard" is a footgun).
#[derive(Debug, Clone, serde::Deserialize)]
struct GuardConfig {
    max_body_bytes: usize,
}

/// Self-registration (F18). Presence-enabled by `[plugins.guard]`; the fingerprint includes the
/// limit so a hot-reload that changes it rebuilds the middleware.
pub fn register(r: &mut crate::plugins::PluginRegistry) {
    r.register(
        "guard",
        |deps| {
            let cfg: GuardConfig = deps
                .plugin_config("guard")?
                .ok_or_else(|| anyhow::anyhow!("[plugins.guard] requires `max_body_bytes`"))?;
            Ok(crate::plugins::PluginParts::middleware(std::sync::Arc::new(GuardMiddleware {
                max_body_bytes: cfg.max_body_bytes,
            })))
        },
        // Fingerprint the plugin's own config slice (JSON, matching every other plugin) so a
        // hot-reload that changes `max_body_bytes` rebuilds the middleware.
        |cfg| {
            serde_json::to_string(&cfg.plugins.get(&crate::domain::names::PluginName::new("guard")))
                .unwrap_or_default()
        },
    );
}

inventory::submit! { crate::plugins::PluginRegistrar(register) }
