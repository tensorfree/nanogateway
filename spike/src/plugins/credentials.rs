//! Credentials — the `credentials` plugin (Chapter 4): inject the **upstream** key.
//!
//! NO auth here — Chapter 2 already decided *who* the caller is and *whether* they may
//! use this target. This plugin is purely the outbound-key concern: *which upstream key does this call
//! use, and how is it attached.* It resolves the credential for `(identity, provider,
//! model)` from the shared [`Credentials`] service (scope-able `[[credentials]]` rules,
//! env-sourced secrets), renders it through the **provider's key schema** (baked into
//! the resolved credential's header/format), and emits a `RewriteRequest` that:
//!   * **sets** the provider's auth header to the gateway's key, and
//!   * **strips** the caller's inbound credential (`x-api-key` / `authorization`) so it
//!     never leaks upstream.
//!
//! A `Transform` middleware at `PreEffect` (after authz, before relay reads the
//! request). No matching rule → no action: the call forwards as-is (Chapter-1
//! passthrough). Enabled by the presence of `[[credentials]]` rules.

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;

use crate::credentials::Credentials;
use crate::core::runtime::action::{Action, ActionKind, ReactiveAction};
use crate::core::runtime::capability::Capability;
use crate::core::runtime::context::ActionContext;
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;

/// The inbound credential headers the gateway strips before forwarding, so the
/// caller's GATEWAY key never reaches the upstream: `tensorzero-api-key` (the gateway's
/// own product key), plus `x-api-key` / `authorization` (the other ways a gateway key
/// may arrive). The gateway then sets the provider's own header from its credential.
const STRIP: &[&str] = &["tensorzero-api-key", "x-api-key", "authorization"];

struct CredentialsMiddleware {
    credentials: Arc<Credentials>,
}

#[async_trait]
impl Middleware for CredentialsMiddleware {
    fn name(&self) -> &'static str {
        "credentials"
    }
    fn stage(&self) -> Stage {
        Stage::FULFILL
    }
    fn requires(&self) -> Vec<Capability> {
        // Needs the resolved upstream (provider) from ingress `resolve`.
        vec![Capability::UPSTREAM_RESOLVED]
    }
    fn surface(&self) -> Surface {
        Surface::Action
    }
    fn category(&self) -> Category {
        Category::Transform
    }
    fn droppable(&self) -> bool {
        false // R7: never refine away credential injection — no call leaves without the gateway's key.
    }

    async fn run(&self, ctx: &ActionContext) -> Result<Vec<Action>> {
        let Some(provider) = ctx.upstream.as_ref().map(|u| u.provider.0.as_str()) else {
            return Ok(vec![]);
        };
        let model = ctx.model.as_ref().map(|m| m.0.as_str());
        // Resolve the gateway's upstream credential for this scope. No rule → keyless
        // forward (Chapter-1 passthrough), don't touch the request.
        let Some(cred) = self.credentials.resolve(ctx.identity.as_ref(), provider, model) else {
            return Ok(vec![]);
        };
        Ok(vec![Action::gateway(ActionKind::Reactive(ReactiveAction::RewriteRequest {
                set_headers: vec![(cred.header, cred.value)],
                remove_headers: STRIP.iter().map(|s| s.to_string()).collect(),
                set_body: None, // credentials only touch headers
                // Audit provenance: WHICH credential + WHY (the matched scope). The
                // header value itself now serializes as an audit-safe hint (`…eway`),
                // so the trace shows *which* key without this needing to carry it.
                source: Some(cred.reference),
            }), "credentials")])
    }
}

/// Self-registration (F18). Fetches the shared `Credentials` service (built by the
/// composition root from `[[credentials]]` + the env source); the plugin holds no
/// rules of its own.
pub fn register(r: &mut crate::plugins::PluginRegistry) {
    r.register(
        "credentials",
        |deps| {
            let credentials = deps.services.require::<Credentials>()?;
            Ok(crate::plugins::PluginParts::middleware(Arc::new(CredentialsMiddleware { credentials })))
        },
        // Rules live in top-level `[[credentials]]`; the store is rebuilt when they
        // change, so fingerprint over them.
        |cfg| {
            serde_json::to_string(&cfg.credentials)
                .unwrap_or_else(|e| format!("<unserializable credentials: {e}>"))
        },
    );
}

inventory::submit! { crate::plugins::PluginRegistrar(register) }
