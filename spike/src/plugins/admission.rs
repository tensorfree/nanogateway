//! Admission — the `admission` plugin: protect the GATEWAY itself, at the pre-auth door.
//!
//! The **admission** control point (CONTROL-MODEL.md §1) runs *before* identity — it protects the
//! gateway, not a tenant. This first cut is an **IP/DDoS blocklist**: reject a blocked source with
//! **403** at `INGRESS`, before auth, routing, or any dial (the `guard` shape — a pre-auth reject).
//! The Request carries no connection IP, so the source is read from a header (`x-forwarded-for` by
//! default) — exactly how a real gateway behind a proxy sees the client.
//!
//! NOTE — the *other* admission concern, a **global concurrency cap** (in-flight slots), is NOT
//! here: a `Middleware` is fire-once (`fn(ctx)->Vec<Action>`) and cannot hold a request-spanning
//! slot. A true concurrency gauge needs a serve-level acquire/hold/release (a deliberate core seam)
//! + a concurrent-request test harness — tracked separately, not folded in by sleight of hand.

use std::collections::HashSet;
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use serde::Deserialize;

use crate::core::runtime::action::{Action, ActionKind, ReactiveAction};
use crate::core::runtime::context::ActionContext;
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;
use crate::domain::names::{Reason, StatusCode};
use crate::domain::request::Headers;

/// `[plugins.admission]` — a source-IP blocklist + which header carries the client IP.
#[derive(Debug, Clone, Deserialize)]
pub struct AdmissionConfig {
    /// Blocked source IPs (exact match). A real deployment generalizes to CIDR ranges + a
    /// dynamic denylist service; the spike proves the pre-auth admission *point*, not the matcher.
    #[serde(default)]
    pub blocked_ips: Vec<String>,
    /// Which request header carries the client IP. Default `x-forwarded-for` (first value).
    #[serde(default = "default_ip_header")]
    pub ip_header: String,
}

fn default_ip_header() -> String {
    "x-forwarded-for".to_string()
}

/// The client IP from `header` — `x-forwarded-for` is `client, proxy1, proxy2`, so the FIRST value
/// is the originating client. `None` if the header is absent/empty (we can't block what we can't
/// identify — a stricter deployment would reject unattributable traffic).
fn client_ip<'a>(headers: &'a Headers, header: &str) -> Option<&'a str> {
    let raw = headers.get(header)?.0.as_str();
    let first = raw.split(',').next()?.trim();
    (!first.is_empty()).then_some(first)
}

struct AdmissionMiddleware {
    blocked: HashSet<String>,
    ip_header: String,
}

#[async_trait]
impl Middleware for AdmissionMiddleware {
    fn name(&self) -> &'static str {
        "admission"
    }
    fn stage(&self) -> Stage {
        Stage::INGRESS // the pre-auth door: before identity, routing, or any dial
    }
    fn surface(&self) -> Surface {
        Surface::Action // it BLOCKS (Reject)
    }
    fn category(&self) -> Category {
        Category::Policy
    }

    async fn run(&self, ctx: &ActionContext) -> Result<Vec<Action>> {
        let Some(req) = ctx.request.as_ref() else { return Ok(vec![]) };
        let Some(ip) = client_ip(&req.headers, &self.ip_header) else { return Ok(vec![]) };
        if self.blocked.contains(ip) {
            return Ok(vec![Action::gateway(ActionKind::Reactive(ReactiveAction::Reject {
                    status: StatusCode(403),
                    reason: Reason::new("blocked source address"),
                }), "admission")]);
        }
        Ok(vec![])
    }
}

/// Self-registration (F18). Presence-enabled by `[plugins.admission]`.
pub fn register(r: &mut crate::plugins::PluginRegistry) {
    r.register(
        "admission",
        |deps| {
            let cfg: AdmissionConfig =
                deps.plugin_config("admission")?.unwrap_or_else(|| AdmissionConfig {
                    blocked_ips: vec![],
                    ip_header: default_ip_header(),
                });
            Ok(crate::plugins::PluginParts::middleware(Arc::new(AdmissionMiddleware {
                blocked: cfg.blocked_ips.into_iter().collect(),
                ip_header: cfg.ip_header,
            })))
        },
        |cfg| {
            serde_json::to_string(
                &cfg.plugins.get(&crate::domain::names::PluginName::new("admission")),
            )
            .unwrap_or_default()
        },
    );
}

inventory::submit! { crate::plugins::PluginRegistrar(register) }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_ip_takes_the_first_xff_value() {
        let mut h = Headers::default();
        h.set("x-forwarded-for", "203.0.113.7, 10.0.0.1, 10.0.0.2");
        assert_eq!(client_ip(&h, "x-forwarded-for"), Some("203.0.113.7"));
    }

    #[test]
    fn client_ip_is_none_when_header_absent() {
        let h = Headers::default();
        assert_eq!(client_ip(&h, "x-forwarded-for"), None);
    }
}
