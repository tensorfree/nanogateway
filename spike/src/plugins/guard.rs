//! Guard — the `guard` plugin (Chapter 17): pre-dispatch request guards, **CEL-scoped**, with a
//! **reject** or **truncate** action.
//!
//! The smallest useful pre-dispatch protection: read the raw inbound request and act *before any
//! work* when it violates a configured limit. A guard rule is `(when CEL over the request) →
//! enforce max_body_bytes via action`:
//!   - **reject** (default): **413 Payload Too Large** at `INGRESS` — never authorized, never dialed.
//!   - **truncate**: cut the body to the cap and PROCEED (a `RewriteRequest` setting the new body).
//!
//! `guard` runs at `INGRESS` — *before auth and before dispatch*, the cheapest rejection. But
//! routing is **also** at `INGRESS` (`resolve` provides `UPSTREAM_RESOLVED` there), and routing is a
//! pure in-memory lookup — nothing expensive happens before it. So guard `requires`
//! `UPSTREAM_RESOLVED`: the Capability DAG orders it **after `resolve`** while it stays at the door,
//! ahead of auth/credentials/dispatch. That buys it **both** vocabularies:
//!   - `request.{path, method, body_bytes}` — always (a DoS body-cap needs nothing else).
//!   - `target.{provider, model}` — the *resolved* upstream, so `target.provider == "openai"` is an
//!     HONEST provider scope, not a brittle `request.path.startsWith("/v1/proxy/openai")` prefix
//!     match (a path prefix is the route address, not the provider identity).
//!
//! A rule with no `cel` always applies. The flat `max_body_bytes = N` shorthand stays (one always-on
//! reject rule). One plugin file; core frozen. (`RewriteRequest` is the same generic outbound-rewrite
//! action `credentials`/`translate` use.) The true pre-everything DoS backstop — a 32 MiB hard cap on
//! the buffered body — lives even earlier, at the server ingress (`to_domain`), not in this plugin.

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use cel_interpreter::{Program, Value as CelValue};
use serde::Deserialize;

use crate::core::runtime::action::{Action, ActionKind, ReactiveAction};
use crate::core::runtime::capability::Capability;
use crate::core::runtime::context::ActionContext;
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;
use crate::domain::names::{Reason, StatusCode};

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
    fn requires(&self) -> Vec<Capability> {
        // Order guard AFTER `resolve` (which provides this at INGRESS) so a rule can scope by the
        // RESOLVED `target.provider`/`target.model`, not just a brittle request-path prefix — while
        // guard still runs ahead of auth/credentials/dispatch. Fail-fast at boot if nothing resolves.
        vec![Capability::UPSTREAM_RESOLVED]
    }

    async fn run(&self, ctx: &ActionContext) -> Result<Vec<Action>> {
        let Some(request) = ctx.request.as_ref() else { return Ok(vec![]) };
        let size = request.body.0.len();
        // The shared CEL vocabulary — `request.*` (incl. `body_bytes`) always, and `target.*`
        // because `requires(UPSTREAM_RESOLVED)` orders guard after `resolve`. So a rule scopes by
        // request shape OR by the resolved `target.provider`, with the identical `target` a post-auth
        // plugin sees. (`identity` is the empty map here — guard runs before auth.)
        let env = crate::cel::CelEnv::from_context(ctx);
        for rule in &self.rules {
            // A CEL-scoped rule applies only when its predicate is true; no CEL = always.
            if let Some(p) = &rule.program {
                let cel = env.context();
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
