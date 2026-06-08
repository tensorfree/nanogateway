//! Guard — the `guard` plugin (Chapter 17): pre-dispatch request guards, **CEL-scoped**, with a
//! **reject** or **truncate** action.
//!
//! The smallest useful pre-dispatch protection: read the raw inbound request and act *before any
//! work* when it violates a configured limit. A guard rule is `(when CEL over the request) →
//! enforce max_body_bytes via action`:
//!   - **reject** (default): **413 Payload Too Large** at `INGRESS` — never authorized, never dialed.
//!   - **truncate**: cut the body to the cap and PROCEED (a `RewriteRequest` setting the new body).
//!
//! Because `guard` runs at `INGRESS` (before identity/resolve), its CEL vocabulary is the **request**
//! itself — `request.path`, `request.method`, `request.body_bytes` — not the `identity`/`target`
//! facts authz/timeout use. A rule with no `cel` always applies. The flat `max_body_bytes = N`
//! shorthand stays (one always-on reject rule). One plugin file; core frozen. (`RewriteRequest` is
//! the same generic outbound-rewrite action `credentials`/`translate` use.)

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use cel_interpreter::{Context as CelContext, Program, Value as CelValue};
use serde::Deserialize;

use crate::core::runtime::action::{Action, ActionKind, ReactiveAction};
use crate::core::runtime::context::ActionContext;
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;
use crate::domain::names::{Reason, StatusCode};
use crate::domain::request::Request;

/// What to do when a guard rule's cap is exceeded.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum GuardAction {
    /// Reject the request with `413` (the default — fail closed).
    #[default]
    Reject,
    /// Truncate the body to the cap and proceed (a `RewriteRequest`).
    Truncate,
}

/// One configured rule: an optional CEL predicate over the request + the cap + the action.
#[derive(Debug, Clone, Deserialize)]
struct GuardRuleCfg {
    #[serde(default)]
    cel: Option<String>,
    max_body_bytes: usize,
    #[serde(default)]
    action: GuardAction,
}

/// The plugin's config slice (`[plugins.guard]`). Either the flat `max_body_bytes` shorthand (one
/// always-on reject rule) and/or explicit `[[plugins.guard.rules]]`. Content-required: at least one
/// must be present (an unbounded "guard" is a footgun).
#[derive(Debug, Clone, Default, Deserialize)]
struct GuardConfig {
    #[serde(default)]
    max_body_bytes: Option<usize>,
    #[serde(default)]
    rules: Vec<GuardRuleCfg>,
}

/// A built rule: the compiled CEL (None = always applies) + the cap + the action.
struct GuardRule {
    program: Option<Program>,
    max_body_bytes: usize,
    action: GuardAction,
}

struct GuardMiddleware {
    rules: Vec<GuardRule>,
}

#[async_trait]
impl Middleware for GuardMiddleware {
    fn name(&self) -> &'static str {
        "guard"
    }
    fn stage(&self) -> Stage {
        Stage::INGRESS // act at the door — before auth, routing, dispatch
    }
    fn surface(&self) -> Surface {
        Surface::Action // it can BLOCK (Reject) or REWRITE the request — pre-dispatch
    }
    fn category(&self) -> Category {
        Category::Policy
    }

    async fn run(&self, ctx: &ActionContext) -> Result<Vec<Action>> {
        let Some(request) = ctx.request.as_ref() else { return Ok(vec![]) };
        let size = request.body.0.len();
        let request_facts = request_cel(request, size);
        for rule in &self.rules {
            // A CEL-scoped rule applies only when its predicate is true; no CEL = always.
            if let Some(p) = &rule.program {
                let mut cel = CelContext::default();
                cel.add_variable_from_value("request", request_facts.clone());
                if !matches!(p.execute(&cel), Ok(CelValue::Bool(true))) {
                    continue;
                }
            }
            if size <= rule.max_body_bytes {
                continue; // within this rule's cap — try the next rule
            }
            return Ok(match rule.action {
                GuardAction::Reject => vec![Action::gateway(
                    ActionKind::Reactive(ReactiveAction::Reject {
                        status: StatusCode(413),
                        reason: Reason::new(format!(
                            "request body {size} bytes exceeds the {} byte limit",
                            rule.max_body_bytes
                        )),
                    }),
                    "guard",
                )],
                GuardAction::Truncate => {
                    let truncated = request.body.0[..rule.max_body_bytes].to_vec();
                    vec![Action::gateway(
                        ActionKind::Reactive(ReactiveAction::RewriteRequest {
                            set_headers: vec![],
                            remove_headers: vec![],
                            set_body: Some(truncated),
                            source: Some(format!("guard:truncate to {} bytes", rule.max_body_bytes)),
                        }),
                        "guard",
                    )]
                }
            });
        }
        Ok(vec![]) // no rule tripped — proceed
    }
}

/// The CEL vocabulary a guard rule sees — the REQUEST (guard runs pre-identity/pre-resolve, so it
/// has no `identity`/`target`): `request.path`, `request.method`, `request.body_bytes`.
fn request_cel(request: &Request, size: usize) -> CelValue {
    let mut m: HashMap<String, CelValue> = HashMap::new();
    m.insert("path".to_string(), CelValue::from(request.path.0.clone()));
    m.insert("method".to_string(), CelValue::from(request.method.as_str()));
    m.insert("body_bytes".to_string(), CelValue::from(size as i64));
    m.into()
}

/// Self-registration (F18). Compiles each rule's CEL ONCE at build (a bad predicate fails the boot,
/// never a request). Presence-enabled by `[plugins.guard]`.
pub fn register(r: &mut crate::plugins::PluginRegistry) {
    r.register(
        "guard",
        |deps| {
            let cfg: GuardConfig = deps
                .plugin_config("guard")?
                .ok_or_else(|| anyhow::anyhow!("[plugins.guard] requires `max_body_bytes` or `[[rules]]`"))?;
            let mut rules: Vec<GuardRule> = Vec::new();
            // The flat shorthand → one always-on reject rule.
            if let Some(max) = cfg.max_body_bytes {
                rules.push(GuardRule { program: None, max_body_bytes: max, action: GuardAction::Reject });
            }
            for rc in cfg.rules {
                let program = match rc.cel {
                    Some(src) => Some(crate::cel::compile(&src)?),
                    None => None,
                };
                rules.push(GuardRule { program, max_body_bytes: rc.max_body_bytes, action: rc.action });
            }
            if rules.is_empty() {
                anyhow::bail!("[plugins.guard] requires `max_body_bytes` or at least one `[[plugins.guard.rules]]`");
            }
            Ok(crate::plugins::PluginParts::middleware(Arc::new(GuardMiddleware { rules })))
        },
        |cfg| {
            serde_json::to_string(&cfg.plugins.get(&crate::domain::names::PluginName::new("guard")))
                .unwrap_or_default()
        },
    );
}

inventory::submit! { crate::plugins::PluginRegistrar(register) }
