//! Resolve — the ingress plugin: *what is this call for?*
//!
//! It's the chain's FIRST step. From the route it resolves the `Upstream`
//! (provider + host + SDK path) and emits `Resolve { upstream, model }` — the
//! head of the decision trace. `relay` (Effect) consumes the result from
//! `ctx.upstream`, so resolution lives in exactly ONE place: `resolve` decides
//! *where*, `relay` just dials. The dependency is explicit — `relay` requires the
//! `UPSTREAM_RESOLVED` Capability `resolve` provides, so the DAG fails fast if a
//! effect plugin is ever enabled without an ingress resolver.
//!
//! `model` is a cheap EXTRACTION, not a translation — and `resolve` does NOT do it
//! itself: the model lives in a PROVIDER-SPECIFIC shape, so resolve delegates to the
//! provider's **WireFormat** (a different interface than transport/routing). It
//! takes the resolved upstream's `WireFormatId`, looks the adapter up in the
//! injected `WireFormatRegistry`, and calls `WireFormatAdapter::extract_model` — a
//! light read, never a full `parse_request` into `UnifiedCall`. The byte-blind
//! Passthrough format (and any backend with no modeled format, e.g. MCP) returns
//! `None`, and `relay` still forwards the body byte-for-byte. Best-effort: no body,
//! non-JSON, or no model all yield `None` and never break the relay. (Token usage
//! and other facts are the same light-path shape, read off the response later.)

use std::sync::Arc;

use async_trait::async_trait;

use crate::core::runtime::action::{Action, ActionKind, ReactiveAction};
use crate::core::runtime::context::ActionContext;
use crate::core::runtime::capability::Capability;
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;
use crate::providers::ProviderResolver;
use crate::wire::WireFormatRegistry;

struct ResolveMiddleware {
    resolver: Arc<ProviderResolver>,
    formats: Arc<WireFormatRegistry>,
}

#[async_trait]
impl Middleware for ResolveMiddleware {
    fn name(&self) -> &'static str {
        "resolve"
    }
    fn stage(&self) -> Stage {
        Stage::INGRESS
    }
    fn provides(&self) -> Vec<Capability> {
        vec![Capability::UPSTREAM_RESOLVED]
    }
    fn surface(&self) -> Surface {
        Surface::Action
    }
    fn category(&self) -> Category {
        Category::Enrichment
    }

    async fn run(&self, ctx: &ActionContext) -> anyhow::Result<Vec<Action>> {
        // Resolution is IDEMPOTENT, and a FORCED target wins. On a fallback re-dispatch the
        // dispatcher pre-seeds `ctx.upstream` (+ model) with the attempt's target; honor it
        // instead of the route. This is what lets the WHOLE pipeline re-run against the
        // fallback provider — authz/credentials/translate downstream key off this resolved
        // upstream, so they all re-evaluate for the new target. No seed → resolve from the
        // route as usual. (A bad route is already a 404 before the chain runs.)
        let upstream = match ctx.upstream.clone() {
            Some(forced) => forced,
            None => match self.resolver.resolve(&ctx.route) {
                Some(u) => u,
                None => return Ok(vec![]),
            },
        };
        // A pre-seeded (forced) model wins too; else EXTRACT the requested model by DELEGATING
        // to the provider's wire format — a read, NOT a translation (no UnifiedCall; the relay
        // forwards the body untouched). A provider with no modeled format (Passthrough/MCP) → None.
        let model = ctx.model.clone().or_else(|| {
            ctx.request.as_ref().and_then(|r| {
                let adapter = self.formats.get(upstream.wire_format.as_ref()?).ok()?;
                adapter.extract_model(&r.body.0)
            })
        });
        let mut actions =
            vec![Action::gateway(ActionKind::Reactive(ReactiveAction::Resolve { upstream: upstream.clone(), model: model.clone() }), "resolve")];
        // R1 — keep the WIRE BODY coherent with the resolved target. On a fallback/fan-out retarget
        // the dispatcher forces a NEW model, but the body still carries the ORIGINAL one — so the
        // upstream would receive a body whose model disagrees with what authz/pricing/trace decided.
        // When the resolved model differs from the body's, rewrite the body's model field via the
        // target's adapter (a field write, the dual of `extract_model`). Same wire format only: a
        // cross-format retarget is re-serialized by `translate` downstream (which overrides this).
        if let (Some(model), Some(request), Some(fmt)) =
            (model.as_ref(), ctx.request.as_ref(), upstream.wire_format.as_ref())
        {
            if let Ok(adapter) = self.formats.get(fmt) {
                let body_model = adapter.extract_model(&request.body.0);
                if body_model.as_ref() != Some(model) {
                    if let Some(rewritten) = adapter.set_model(&request.body.0, model) {
                        actions.push(Action::gateway(
                            ActionKind::Reactive(ReactiveAction::RewriteRequest {
                                set_headers: vec![],
                                remove_headers: vec![],
                                set_body: Some(rewritten),
                                source: Some(format!("resolve:retarget model → {}", model.0)),
                            }),
                            "resolve",
                        ));
                    }
                }
            }
        }
        Ok(actions)
    }
}

/// Self-registration (F18): reads the `ProviderResolver` (route→upstream) and the
/// `WireFormatRegistry` (upstream→model extraction) the gateway injected — both
/// config-derived data the plugin looks up, not core logic.
pub fn register(r: &mut crate::plugins::PluginRegistry) {
    r.register(
        "resolve",
        |deps| {
            let resolver = deps.services.require::<ProviderResolver>()?;
            let formats = deps.services.require::<WireFormatRegistry>()?;
            Ok(crate::plugins::PluginParts::middleware(Arc::new(ResolveMiddleware { resolver, formats })))
        },
        // `resolve` captures the `ProviderResolver` built from the providers map,
        // so its instance is stale the moment providers change — fingerprint over
        // them (the wire registry is static, so it needs no part here).
        |cfg| serde_json::to_string(&cfg.providers).unwrap_or_default(),
    );
}

inventory::submit! { crate::plugins::PluginRegistrar(register) }
