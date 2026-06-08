//! Sanitize — the `sanitize` plugin (Chapter 12): redact the answer BEFORE the client sees it.
//!
//! Unlike `usage`/`recorder` (post-effect — they OBSERVE the delivered answer), sanitize must
//! CHANGE what's delivered, so it rides the response-TRANSFORM plane (the same seam translation
//! uses). The first cut is a deterministic PII redactor (emails → `[REDACTED_EMAIL]`); an LLM
//! sanitizer would later run as a managed dispatch through the gateway. It records a
//! `sanitize.trace/v1` (policy + redaction count) on the observe seam, and — crucially — the
//! RAW upstream answer is preserved for post-effect, so usage/cost attribute the provider's real
//! bytes, never the redacted ones. Presence-enabled by `[plugins.sanitize]`.

use std::any::Any;
use std::sync::Arc;

use anyhow::anyhow;
use async_trait::async_trait;
use regex::Regex;
use serde::Deserialize;

use crate::core::runtime::context::{ActionContext, CollectedResponse, ContextValue};
use crate::core::runtime::effector::ResponseTransformer;
use crate::domain::names::PluginName;

/// `[plugins.sanitize]` — the redaction policy (only `pii-redaction` so far).
#[derive(Debug, Clone, Deserialize)]
pub struct SanitizeConfig {
    #[serde(default = "default_policy")]
    pub policy: String,
}

fn default_policy() -> String {
    "pii-redaction".to_string()
}

impl Default for SanitizeConfig {
    fn default() -> Self {
        Self { policy: default_policy() }
    }
}

/// The redaction record, on the open Extensions seam (`sanitize.trace/v1`): which policy ran and
/// how many redactions it made — so the transform is auditable, like any plugin value.
#[derive(Debug)]
struct SanitizeTrace {
    policy: String,
    redactions: usize,
}

impl ContextValue for SanitizeTrace {
    fn kind(&self) -> &'static str {
        "sanitize.trace/v1"
    }
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({ "policy": self.policy, "redactions": self.redactions })
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

struct SanitizeTransformer {
    policy: String,
    email: Regex,
}

#[async_trait]
impl ResponseTransformer for SanitizeTransformer {
    fn applies(&self, _ctx: &ActionContext) -> bool {
        true // presence-enabled: every answer is sanitized (buffered) when the plugin is on
    }

    fn post_effect_sees_delivered(&self) -> bool {
        // Redaction is format-PRESERVING, so the post-effect plane should see the REDACTED bytes —
        // otherwise usage/otel/audit would observe (and export) the raw PII the client never got.
        true
    }

    async fn transform(
        &self,
        _ctx: &ActionContext,
        response: CollectedResponse,
    ) -> (CollectedResponse, Option<Arc<dyn ContextValue>>) {
        let body = response.body();
        let text = String::from_utf8_lossy(&body);
        let redactions = self.email.find_iter(&text).count();
        let trace: Arc<dyn ContextValue> =
            Arc::new(SanitizeTrace { policy: self.policy.clone(), redactions });
        if redactions == 0 {
            return (response, Some(trace)); // nothing to redact — deliver as-is, record 0
        }
        let redacted = self.email.replace_all(&text, "[REDACTED_EMAIL]").into_owned();
        // The body changed length, so upstream body-framing headers are now STALE — drop them (a
        // delivered response with a wrong `content-length`/`content-encoding` is invalid). The
        // delivery plane streams the new bytes; the transport sets framing afresh.
        let headers: crate::domain::request::Headers = response
            .headers
            .iter()
            .filter(|(k, _)| {
                let k = k.to_ascii_lowercase();
                k != "content-length" && k != "content-encoding" && k != "transfer-encoding"
            })
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let out = CollectedResponse { status: response.status, headers, chunks: vec![redacted.into_bytes()] };
        (out, Some(trace))
    }
}

/// Self-registration (F18). Compiles the redaction regex ONCE at build (a bad pattern fails the
/// boot, never a request) and contributes the transformer. Constant fingerprint per config slice.
pub fn register(r: &mut crate::plugins::PluginRegistry) {
    r.register(
        "sanitize",
        |deps| {
            let cfg = deps.plugin_config::<SanitizeConfig>("sanitize")?.unwrap_or_default();
            let email = Regex::new(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}")
                .map_err(|e| anyhow!("sanitize: bad email regex: {e}"))?;
            Ok(crate::plugins::PluginParts {
                response_transformers: vec![Arc::new(SanitizeTransformer { policy: cfg.policy, email })],
                ..Default::default()
            })
        },
        |cfg| serde_json::to_string(&cfg.plugins.get(&PluginName::new("sanitize"))).unwrap_or_default(),
    );
}

inventory::submit! { crate::plugins::PluginRegistrar(register) }
