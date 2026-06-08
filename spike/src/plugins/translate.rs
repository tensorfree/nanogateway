//! Translate — the converter: the customer speaks one wire format, the upstream another.
//!
//! The "universal OpenAI API" (OpenRouter-style): a customer always sends OpenAI Chat
//! Completions, and the gateway translates to the *target* provider's native format and
//! back. A `[[plugins.translate.rules]]` rule names, per provider, the INBOUND format the
//! customer speaks; when it differs from the provider's NATIVE format, this plugin does the
//! whole conversion ITSELF — it is a TRUE plugin, the core holds no wire knowledge:
//!   * **Request side** (a `Transform` middleware at `TRANSLATE`): parse the customer's
//!     request into the canonical `UnifiedCall`, serialize it into the target's native
//!     format, and emit a generic `RewriteRequest { set_body }` — the same outbound-rewrite
//!     mechanism `credentials` uses for headers. `serve` then forwards the rewritten request
//!     byte-for-byte; it never serializes anything.
//!   * **Response side** (a `ResponseTransformer` on the generic response-transform plane):
//!     parse the provider's native answer → canonical → serialize back into the customer's
//!     format. `serve` runs it generically (buffers, runs the transform, delivers); it holds
//!     no `from`/`to` knowledge.
//!
//! The two halves coordinate through a plugin-LOCAL `TranslateDirective` (its own `Extension`
//! value, named `translate.*`, NOT a core type): the request middleware sets it, the response
//! transformer reads it. When no rule matches, the call is a byte-faithful passthrough.

use std::any::Any;
use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;

use crate::core::runtime::action::{
    Action, ActionKind, ContextUpdate, ReactiveAction,
};
use crate::core::runtime::context::{ActionContext, CollectedResponse, ContextValue, RedispatchOnReject};
use crate::core::runtime::effector::ResponseTransformer;
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;
use crate::core::transport::forward::Headers;
use crate::domain::names::{PluginName, Reason, StatusCode};
use crate::domain::targets::{FidelityGap, Severity, TranslationVerdict, WireFormatId};
use crate::wire::WireFormatRegistry;

/// `[plugins.translate]` — per-provider, the inbound format the customer speaks.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct TranslateConfig {
    #[serde(default)]
    pub rules: Vec<TranslateRule>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TranslateRule {
    /// The provider whose calls arrive in a non-native format.
    pub provider: String,
    /// The wire format the customer speaks to it (e.g. `openai-chat-completions`).
    pub inbound: String,
}

/// Plugin-LOCAL coordination state (NOT a core type): the request middleware decided to
/// translate `from` → `to`; the response transformer reads it back to translate the answer
/// `to` → `from`. Rides the open `Extensions` seam keyed by this type, named in the plugin's
/// own `translate.*` namespace — the core never sees it.
#[derive(Debug, Clone)]
struct TranslateDirective {
    from: WireFormatId,
    to: WireFormatId,
}

impl ContextValue for TranslateDirective {
    fn kind(&self) -> &'static str {
        "translate.directive/v1"
    }
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({ "from": self.from.0, "to": self.to.0 })
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// The fidelity ruling for a cross-format translation, carried on the open `Extensions` seam
/// (like `usage`/`cost`/`otel`) — NOT the core `ContextUpdate::TranslationVerdict`, because
/// translate is a plugin and its outcome rides the open seam. `to_json` is the audit shape
/// (`{"verdict":"proceed"}` / `…"proceed-with-degradation","gaps":[…]` / `…"reject-and-fall-back","reason":…`),
/// so a test asserts it through the SAME generic `extension` matcher `usage` uses.
#[derive(Debug)]
struct VerdictValue(TranslationVerdict);

impl ContextValue for VerdictValue {
    fn kind(&self) -> &'static str {
        "translate.verdict/v1"
    }
    fn to_json(&self) -> serde_json::Value {
        serde_json::to_value(&self.0).unwrap_or(serde_json::Value::Null)
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Turn the target adapter's fidelity gaps into the verdict: no gaps → exact `Proceed`; any
/// HARD gap → `RejectAndFallBack` (the target can't express the request — reject before the
/// upstream dial); otherwise SOFT gaps only → `ProceedWithDegradation`.
fn verdict_from_gaps(gaps: Vec<FidelityGap>, target: &WireFormatId) -> TranslationVerdict {
    if let Some(hard) = gaps.iter().find(|g| matches!(g.severity, Severity::Hard)) {
        return TranslationVerdict::RejectAndFallBack {
            reason: format!("{} cannot express {}", target.0, hard.feature),
        };
    }
    if gaps.is_empty() {
        TranslationVerdict::Proceed
    } else {
        TranslationVerdict::ProceedWithDegradation { gaps }
    }
}

struct TranslateMiddleware {
    rules: Vec<TranslateRule>,
    formats: Arc<WireFormatRegistry>,
}

#[async_trait]
impl Middleware for TranslateMiddleware {
    fn name(&self) -> &'static str {
        "translate"
    }
    fn stage(&self) -> Stage {
        Stage::TRANSLATE // after resolve (needs the target), before the effect forwards it
    }
    fn surface(&self) -> Surface {
        Surface::Action // a body that won't parse fails the call (it can't be forwarded)
    }
    fn category(&self) -> Category {
        Category::Transform
    }

    async fn run(&self, ctx: &ActionContext) -> anyhow::Result<Vec<Action>> {
        let (Some(req), Some(up)) = (ctx.request.as_ref(), ctx.upstream.as_ref()) else {
            return Ok(vec![]);
        };
        // A byte-blind target (Passthrough/MCP) has no native format → nothing to translate.
        let Some(native) = up.wire_format.as_ref() else { return Ok(vec![]) };
        // What format does the customer speak to THIS provider?
        let Some(rule) = self.rules.iter().find(|r| r.provider == up.provider.0) else {
            return Ok(vec![]); // no rule → passthrough
        };
        let from = WireFormatId(rule.inbound.clone());
        if &from == native {
            return Ok(vec![]); // already native → nothing to do
        }
        // Parse the customer's request in THEIR format → the canonical call.
        let from_adapter = self
            .formats
            .get(&from)
            .map_err(|e| anyhow::anyhow!("translate: unknown inbound format {:?}: {e}", from.0))?;
        let unified = from_adapter
            .parse_request(&req.body.0)
            .map_err(|e| anyhow::anyhow!("translate: could not parse {} request: {e}", from.0))?;
        let to_adapter = self
            .formats
            .get(native)
            .map_err(|e| anyhow::anyhow!("translate: unknown native format {:?}: {e}", native.0))?;

        // Capability check: can the TARGET express this canonical call? The verdict comes from
        // the gaps the target adapter reports (capability knowledge lives in the adapter).
        let verdict = verdict_from_gaps(to_adapter.assess(&unified, &from), native);

        // Always carry the canonical call + the verdict (audit/trace), on the open seam.
        let mk = |kind| Action::gateway(kind, "translate");
        let mut actions = vec![
            mk(ActionKind::Reactive(ReactiveAction::RewriteCall(unified.clone()))),
            mk(ActionKind::Context(ContextUpdate::Extension(Arc::new(VerdictValue(verdict.clone()))))),
        ];

        if let TranslationVerdict::RejectAndFallBack { reason } = verdict {
            // The target can't express the request → REJECT before the upstream dial (block is
            // pre-dispatch). Don't serialize or forward; the caller gets a 422. Mark the reject
            // as a FIDELITY failure (`RedispatchOnReject`): if a fallback target is configured,
            // `serve` re-dispatches to it (it may be able to express the call) rather than
            // returning the 422 — but a policy reject (authz) sets no such marker.
            actions.push(mk(ActionKind::Context(ContextUpdate::Extension(Arc::new(RedispatchOnReject)))));
            actions.push(mk(ActionKind::Reactive(ReactiveAction::Reject {
                status: StatusCode(422),
                reason: Reason::new(format!("translate: {reason}")),
            })));
            return Ok(actions);
        }

        // Proceed (exact or degraded): serialize into the target's format — the plugin does the
        // conversion, not `serve` — and rewrite the outbound body (generic mechanism, same as
        // credentials rewriting headers). Plus the directive so OUR transformer translates back.
        let target_body = to_adapter
            .serialize_request(&unified)
            .map_err(|e| anyhow::anyhow!("translate: could not serialize to {}: {e}", native.0))?;
        actions.push(mk(ActionKind::Reactive(ReactiveAction::RewriteRequest {
            set_headers: vec![],
            remove_headers: vec![],
            set_body: Some(target_body),
            source: Some(format!("translate {}→{}", from.0, native.0)),
        })));
        actions.push(mk(ActionKind::Context(ContextUpdate::Extension(Arc::new(
            TranslateDirective { from, to: native.clone() },
        )))));
        Ok(actions)
    }
}

/// The response half, on the generic response-transform plane. Applies only when the request
/// middleware set a `TranslateDirective`; parses the provider's native answer → canonical →
/// serializes back into the customer's format. The core just runs it; the wire logic is here.
struct TranslateTransformer {
    formats: Arc<WireFormatRegistry>,
}

#[async_trait]
impl ResponseTransformer for TranslateTransformer {
    fn applies(&self, ctx: &ActionContext) -> bool {
        ctx.extensions.get::<TranslateDirective>().is_some()
    }

    async fn transform(
        &self,
        ctx: &ActionContext,
        response: CollectedResponse,
    ) -> (CollectedResponse, Option<Arc<dyn ContextValue>>) {
        let Some(dir) = ctx.extensions.get::<TranslateDirective>() else {
            return (response, None); // not ours (shouldn't happen — `applies` gated it)
        };
        let target_bytes = response.body();
        // target answer (`to`) → canonical → client's format (`from`).
        let translated = self
            .formats
            .get(&dir.to)
            .ok()
            .and_then(|to| to.parse_response(&target_bytes).ok())
            .and_then(|unified| {
                self.formats.get(&dir.from).ok().and_then(|from| from.serialize_response(&unified).ok())
            });
        let out = match translated {
            Some(bytes) => {
                let mut headers = Headers::default();
                headers.set("content-type", "application/json"); // the client's wire format (JSON)
                CollectedResponse { status: response.status, headers, chunks: vec![bytes] }
            }
            // Can't translate the answer (unparseable) → deliver the target verbatim rather
            // than fabricate. Honest degradation.
            None => response,
        };
        (out, None) // translation records nothing extra
    }
}

/// Self-registration (F18). Builds BOTH halves — the request middleware and the response
/// transformer — sharing one wire registry (the adapter set). The core wires each half onto
/// its generic plane (`middlewares` / `response_transformers`); it names no format.
pub fn register(r: &mut crate::plugins::PluginRegistry) {
    r.register(
        "translate",
        |deps| {
            let cfg = deps.plugin_config::<TranslateConfig>("translate")?.unwrap_or_default();
            let formats = deps.services.require::<WireFormatRegistry>()?;
            Ok(crate::plugins::PluginParts {
                middlewares: vec![Arc::new(TranslateMiddleware {
                    rules: cfg.rules,
                    formats: formats.clone(),
                })],
                response_transformers: vec![Arc::new(TranslateTransformer { formats })],
                ..Default::default()
            })
        },
        |cfg| serde_json::to_string(&cfg.plugins.get(&PluginName::new("translate"))).unwrap_or_default(),
    );
}

inventory::submit! { crate::plugins::PluginRegistrar(register) }
