//! AuthzEngine — the **one** authorization mechanism, shared across both planes.
//!
//! Authorization is `(identity, target, request) → Decision`, evaluated by CEL rules.
//! The **same** engine judges:
//!   * **data-plane** targets — `Llm { provider, model }` (proxy traffic), and
//!   * **control-plane** targets — `Management { resource, action }` (admin routes).
//!
//! So there is no second authorization implementation: the proxy `authorize`
//! middleware and the management-route guards both hold this one engine (a shared
//! service, built by the composition root from top-level `[authz]` config) and call
//! [`decide`](AuthzEngine::decide) with their respective target. Adding a plane or a
//! resource is a new target shape + new rules — the engine is untouched.
//!
//! **Defaults differ by plane, deliberately:** an `Llm` target with no matching rule
//! is **public** (the gateway is a proxy; open by default). A `Management` target with
//! no matching rule is **denied** (mutating the gateway is private by default — you
//! must be explicitly granted). Both are the safe default for their plane.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{anyhow, bail, Result};
use cel_interpreter::{Context as CelContext, Program, Value as CelValue};
use serde::{Deserialize, Serialize};

use crate::domain::auth::Identity;
use crate::domain::names::StatusCode;

/// What a call addresses — the thing being authorized. Data plane vs control plane.
#[derive(Debug, Clone)]
pub enum AuthzTarget {
    /// Proxy traffic: a provider + the requested model (`None` if undeterminable).
    Llm { provider: String, model: Option<String> },
    /// An MCP tool call: the server + tool, plus the invocation `args` — so a rule can gate not
    /// just *which tool* but *what arguments* (args-level CEL: `target.args.repo == …`).
    McpTool { server: String, tool: String, args: crate::domain::unified::ToolArguments },
    /// A management action on a control-plane resource (mint an api-key, create a
    /// workspace, …).
    Management { resource: String, action: String },
}

/// How the request arrived — the `request` CEL namespace. Structural facts only
/// (method + path), never client-claimed headers (the trust line).
pub struct RequestFacts {
    pub method: String,
    pub path: String,
}

/// The outcome of an authorization check.
#[derive(Debug, Clone)]
pub enum Decision {
    Allow,
    Deny { status: StatusCode, reason: String },
}

/// `[[authz.rules]]` — one rule. A rule scopes to **either** a data-plane target
/// (`provider` [+ `model`]) **or** a control-plane target (`resource` [+ `action`]),
/// plus a CEL predicate over `identity` / `target` / `request`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuleConfig {
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub server: Option<String>,
    #[serde(default)]
    pub tool: Option<String>,
    #[serde(default)]
    pub resource: Option<String>,
    #[serde(default)]
    pub action: Option<String>,
    pub cel: String,
}

/// Model match for an `Llm` rule: provider-wide (`Any`), exact, or trailing-`*` glob.
#[derive(Debug, Clone)]
enum ModelMatch {
    Any,
    Exact(String),
    Prefix(String),
}

impl ModelMatch {
    fn parse(model: Option<String>) -> Self {
        match model {
            None => ModelMatch::Any,
            Some(s) => match s.strip_suffix('*') {
                Some(stem) => ModelMatch::Prefix(stem.to_string()),
                None => ModelMatch::Exact(s),
            },
        }
    }
    fn is_specific(&self) -> bool {
        !matches!(self, ModelMatch::Any)
    }
    fn matches(&self, model: &str) -> bool {
        match self {
            ModelMatch::Any => true,
            ModelMatch::Exact(e) => e == model,
            ModelMatch::Prefix(stem) => model.starts_with(stem),
        }
    }
}

/// Action match for a `Management` rule: `Any` (resource-wide, no `action`) or exact.
#[derive(Debug, Clone)]
enum ActionMatch {
    Any,
    Exact(String),
}

impl ActionMatch {
    fn matches(&self, action: &str) -> bool {
        match self {
            ActionMatch::Any => true,
            ActionMatch::Exact(a) => a == action,
        }
    }
}

/// Tool match for an MCP rule: `Any` (server-wide, no `tool`) or exact tool name.
#[derive(Debug, Clone)]
enum ToolMatch {
    Any,
    Exact(String),
}

impl ToolMatch {
    fn matches(&self, tool: &str) -> bool {
        match self {
            ToolMatch::Any => true,
            ToolMatch::Exact(t) => t == tool,
        }
    }
}

enum Scope {
    Llm { provider: String, model: ModelMatch },
    McpTool { server: String, tool: ToolMatch },
    Management { resource: String, action: ActionMatch },
}

struct Rule {
    scope: Scope,
    program: Arc<Program>,
}

/// The compiled rule set + the one `decide`. Built once from config, shared by both
/// planes. CEL is compiled at build — a bad expression fails the boot, never a call.
pub struct AuthzEngine {
    rules: Vec<Rule>,
}

impl AuthzEngine {
    /// Compile the rules. Each must scope to a `provider` (data plane) or a `resource`
    /// (control plane); a CEL error or an unscoped rule fails the build.
    pub fn from_config(rules: &[RuleConfig]) -> Result<Self> {
        let mut compiled = Vec::new();
        for rc in rules {
            let program = crate::cel::compile(&rc.cel)
                .map_err(|e| anyhow!("authz: {e}"))?;
            let scope = match (&rc.provider, &rc.server, &rc.resource) {
                (Some(provider), None, None) => Scope::Llm {
                    provider: provider.clone(),
                    model: ModelMatch::parse(rc.model.clone()),
                },
                (None, Some(server), None) => Scope::McpTool {
                    server: server.clone(),
                    tool: match &rc.tool {
                        None => ToolMatch::Any,
                        Some(t) => ToolMatch::Exact(t.clone()),
                    },
                },
                (None, None, Some(resource)) => Scope::Management {
                    resource: resource.clone(),
                    action: match &rc.action {
                        None => ActionMatch::Any,
                        Some(a) => ActionMatch::Exact(a.clone()),
                    },
                },
                (None, None, None) => bail!("authz rule must set `provider` (LLM), `server` (MCP tool), or `resource` (control plane)"),
                _ => bail!("authz rule sets more than one of `provider` / `server` / `resource`"),
            };
            compiled.push(Rule { scope, program: Arc::new(program) });
        }
        Ok(Self { rules: compiled })
    }

    /// **The one authorization decision**, for any target. `identity` is the resolved
    /// caller (`None` = anonymous).
    pub fn decide(
        &self,
        identity: Option<&Identity>,
        target: &AuthzTarget,
        request: &RequestFacts,
    ) -> Result<Decision> {
        match target {
            AuthzTarget::Llm { provider, model } => {
                self.decide_llm(identity, provider, model.as_deref(), target, request)
            }
            AuthzTarget::McpTool { server, tool, .. } => {
                self.decide_mcp(identity, server, tool, target, request)
            }
            AuthzTarget::Management { resource, action } => {
                self.decide_management(identity, resource, action, target, request)
            }
        }
    }

    /// Authorize an MCP tool call — the SAME shape as `decide_llm`: filter rules scoped to this
    /// server (server-wide or exact tool), and default **ALLOW** when none apply (tool traffic is
    /// data-plane, public by default like an LLM call). A rule's CEL sees `target.{server,tool,args}`
    /// — so it can gate the tool AND its arguments. No new engine; a new target shape + rules.
    fn decide_mcp(
        &self,
        identity: Option<&Identity>,
        server: &str,
        tool: &str,
        target: &AuthzTarget,
        request: &RequestFacts,
    ) -> Result<Decision> {
        let applicable: Vec<&Rule> = self
            .rules
            .iter()
            .filter(|r| matches!(&r.scope, Scope::McpTool { server: s, tool: tm } if s == server && tm.matches(tool)))
            .collect();
        // Data plane: default-ALLOW when no rule scopes this server/tool (public).
        self.evaluate(&applicable, identity, target, request, true)
    }

    fn decide_llm(
        &self,
        identity: Option<&Identity>,
        provider: &str,
        model: Option<&str>,
        target: &AuthzTarget,
        request: &RequestFacts,
    ) -> Result<Decision> {
        let provider_rules: Vec<&Rule> = self
            .rules
            .iter()
            .filter(|r| matches!(&r.scope, Scope::Llm { provider: p, .. } if p == provider))
            .collect();
        if provider_rules.is_empty() {
            return Ok(Decision::Allow); // provider fully public
        }

        let mut applicable: Vec<&Rule> = Vec::new();
        let mut has_model_specific = false;
        for r in &provider_rules {
            if let Scope::Llm { model: mm, .. } = &r.scope {
                if mm.is_specific() {
                    has_model_specific = true;
                    if let Some(m) = model {
                        if mm.matches(m) {
                            applicable.push(r);
                        }
                    }
                } else {
                    applicable.push(r); // provider-wide
                }
            }
        }

        // Fail closed: model-scoped policy + undeterminable model → reject.
        if model.is_none() && has_model_specific {
            return Ok(Decision::Deny {
                status: StatusCode(403),
                reason: format!("cannot authorize {provider}: requested model is undeterminable, and this provider has model-scoped policy"),
            });
        }

        // Data plane: default-ALLOW when nothing applies (public model).
        self.evaluate(&applicable, identity, target, request, true)
    }

    fn decide_management(
        &self,
        identity: Option<&Identity>,
        resource: &str,
        action: &str,
        target: &AuthzTarget,
        request: &RequestFacts,
    ) -> Result<Decision> {
        let applicable: Vec<&Rule> = self
            .rules
            .iter()
            .filter(|r| {
                matches!(&r.scope, Scope::Management { resource: res, action: am }
                    if res == resource && am.matches(action))
            })
            .collect();
        // Control plane: default-DENY when nothing applies (private by default).
        self.evaluate(&applicable, identity, target, request, false)
    }

    /// Shared evaluation: empty → the plane's default; else require an identity (401)
    /// and AND every applicable rule's CEL (a `false` → 403).
    fn evaluate(
        &self,
        applicable: &[&Rule],
        identity: Option<&Identity>,
        target: &AuthzTarget,
        request: &RequestFacts,
        default_allow: bool,
    ) -> Result<Decision> {
        if applicable.is_empty() {
            return Ok(if default_allow {
                Decision::Allow
            } else {
                Decision::Deny { status: StatusCode(403), reason: "no policy grants this action".into() }
            });
        }
        let Some(identity) = identity else {
            return Ok(Decision::Deny { status: StatusCode(401), reason: "authentication required".into() });
        };
        let id_cel = identity_to_cel(identity);
        let target_cel = target_to_cel(target);
        let request_cel = request_to_cel(request);
        for rule in applicable {
            let mut cel = CelContext::default();
            cel.add_variable_from_value("identity", id_cel.clone());
            cel.add_variable_from_value("target", target_cel.clone());
            cel.add_variable_from_value("request", request_cel.clone());
            let verdict = rule
                .program
                .execute(&cel)
                .map_err(|e| anyhow!("authz: CEL execution failed: {e}"))?;
            let allowed = match verdict {
                CelValue::Bool(b) => b,
                other => bail!("authz rule must return a bool, got {other:?}"),
            };
            if !allowed {
                return Ok(Decision::Deny {
                    status: StatusCode(403),
                    reason: format!("identity '{}' is not permitted", identity.id.0),
                });
            }
        }
        Ok(Decision::Allow)
    }
}

// ── CEL value builders (the namespaces a rule sees) ─────────────────────────────

/// `identity` — the **full resolved ExecutionContext** (today an `Identity`):
/// `{id, tenant, account_type, roles, memberships, attributes}`.
fn identity_to_cel(id: &Identity) -> CelValue {
    let mut m: HashMap<String, CelValue> = HashMap::new();
    m.insert("id".to_string(), CelValue::from(id.id.0.clone()));
    m.insert("tenant".to_string(), CelValue::from(id.tenant.0.clone()));
    m.insert("account_type".to_string(), CelValue::from(id.account_type.as_str().to_string()));
    let roles: Vec<CelValue> = id.roles.iter().map(|r| CelValue::from(r.clone())).collect();
    m.insert("roles".to_string(), CelValue::List(Arc::new(roles)));
    let memberships: Vec<CelValue> = id.memberships.iter().map(|w| CelValue::from(w.0.clone())).collect();
    m.insert("memberships".to_string(), CelValue::List(Arc::new(memberships)));
    let attributes: HashMap<String, CelValue> =
        id.attributes.iter().map(|(k, v)| (k.clone(), CelValue::from(v.clone()))).collect();
    m.insert("attributes".to_string(), attributes.into());
    m.into()
}

/// `target` — what's addressed. `{kind}` plus the kind's fields, so one rule set can
/// branch across planes: `Llm → {kind:"llm", provider, model}`, `Management →
/// {kind:"management", resource, action}`.
fn target_to_cel(target: &AuthzTarget) -> CelValue {
    let mut m: HashMap<String, CelValue> = HashMap::new();
    match target {
        AuthzTarget::Llm { provider, model } => {
            m.insert("kind".to_string(), CelValue::from("llm"));
            m.insert("provider".to_string(), CelValue::from(provider.clone()));
            m.insert("model".to_string(), CelValue::from(model.clone().unwrap_or_default()));
        }
        AuthzTarget::McpTool { server, tool, args } => {
            m.insert("kind".to_string(), CelValue::from("mcp-tool"));
            m.insert("server".to_string(), CelValue::from(server.clone()));
            m.insert("tool".to_string(), CelValue::from(tool.clone()));
            m.insert("args".to_string(), json_to_cel(args.as_value()));
        }
        AuthzTarget::Management { resource, action } => {
            m.insert("kind".to_string(), CelValue::from("management"));
            m.insert("resource".to_string(), CelValue::from(resource.clone()));
            m.insert("action".to_string(), CelValue::from(action.clone()));
        }
    }
    m.into()
}

/// Convert arbitrary JSON (an MCP tool's `arguments`) into a CEL value, so a rule can read
/// `target.args.repo` etc. Recursive over the JSON shape; numbers map to int when integral.
fn json_to_cel(v: &serde_json::Value) -> CelValue {
    use serde_json::Value;
    match v {
        Value::Null => CelValue::Null,
        Value::Bool(b) => CelValue::Bool(*b),
        Value::Number(n) => match n.as_i64() {
            Some(i) => CelValue::Int(i),
            None => CelValue::Float(n.as_f64().unwrap_or(0.0)),
        },
        Value::String(s) => CelValue::from(s.clone()),
        Value::Array(a) => CelValue::List(Arc::new(a.iter().map(json_to_cel).collect())),
        Value::Object(o) => {
            let m: HashMap<String, CelValue> =
                o.iter().map(|(k, v)| (k.clone(), json_to_cel(v))).collect();
            m.into()
        }
    }
}

/// `request` — `{method, path}`.
fn request_to_cel(req: &RequestFacts) -> CelValue {
    let mut m: HashMap<String, CelValue> = HashMap::new();
    m.insert("method".to_string(), CelValue::from(req.method.clone()));
    m.insert("path".to_string(), CelValue::from(req.path.clone()));
    m.into()
}

#[cfg(test)]
mod tests {
    //! Tier-1: the ONE engine, off-gateway — proves both planes decide through it,
    //! with their opposite defaults (Llm public, Management deny).

    use super::*;
    use crate::domain::auth::{AccountType, Authorship, IdentityId, Scope, TenantId};
    use std::collections::{BTreeMap, BTreeSet};

    fn ident(id: &str, roles: &[&str]) -> Identity {
        Identity {
            id: IdentityId(id.into()),
            account_type: AccountType::User,
            tenant: TenantId("acme".into()),
            authorship: Authorship::human_root(),
            memberships: vec![],
            max_scope: Scope::universal(),
            roles: roles.iter().map(|s| s.to_string()).collect::<BTreeSet<_>>(),
            attributes: BTreeMap::new(),
        }
    }
    fn req() -> RequestFacts {
        RequestFacts { method: "POST".into(), path: "/".into() }
    }
    fn engine(rules: &[(&str, &str, &str, &str, &str)]) -> AuthzEngine {
        // (provider, model, resource, action, cel) — empty string = None.
        let opt = |s: &str| if s.is_empty() { None } else { Some(s.to_string()) };
        let cfg: Vec<RuleConfig> = rules
            .iter()
            .map(|(p, m, res, act, cel)| RuleConfig {
                provider: opt(p),
                model: opt(m),
                server: None,
                tool: None,
                resource: opt(res),
                action: opt(act),
                cel: cel.to_string(),
            })
            .collect();
        AuthzEngine::from_config(&cfg).unwrap()
    }
    fn allowed(d: Decision) -> bool {
        matches!(d, Decision::Allow)
    }

    #[test]
    fn llm_with_no_rule_is_public() {
        let e = engine(&[]);
        let t = AuthzTarget::Llm { provider: "anthropic".into(), model: Some("m".into()) };
        assert!(allowed(e.decide(None, &t, &req()).unwrap()), "data plane is public by default");
    }

    #[test]
    fn management_with_no_rule_is_denied() {
        let e = engine(&[]);
        let t = AuthzTarget::Management { resource: "api-key".into(), action: "create".into() };
        // Even an admin: no granting rule → deny (control plane is private by default).
        let d = e.decide(Some(&ident("admin", &["admin"])), &t, &req()).unwrap();
        assert!(!allowed(d), "control plane is deny-by-default");
    }

    #[test]
    fn management_rule_grants_and_denies_by_cel() {
        let e = engine(&[("", "", "api-key", "", "\"admin\" in identity.roles")]);
        let t = AuthzTarget::Management { resource: "api-key".into(), action: "create".into() };
        assert!(allowed(e.decide(Some(&ident("a", &["admin"])), &t, &req()).unwrap()), "admin allowed");
        assert!(!allowed(e.decide(Some(&ident("b", &[])), &t, &req()).unwrap()), "non-admin denied");
        // Anonymous at a ruled management target → deny (401-class).
        assert!(matches!(
            e.decide(None, &t, &req()).unwrap(),
            Decision::Deny { status, .. } if status.get() == 401
        ));
    }

    #[test]
    fn llm_model_scoped_fails_closed_when_model_unknown() {
        let e = engine(&[("anthropic", "claude-opus-4-8", "", "", "true")]);
        let t = AuthzTarget::Llm { provider: "anthropic".into(), model: None };
        assert!(!allowed(e.decide(Some(&ident("a", &[])), &t, &req()).unwrap()), "fail closed");
    }
}
