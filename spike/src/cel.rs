//! Shared CEL — compilation **and** the canonical evaluation vocabulary.
//!
//! Two things every CEL-using plugin needs, defined here ONCE so they can't drift apart:
//!
//! 1. **Compilation.** `cel-interpreter`'s parser (antlr4rust) **panics** on some malformed input
//!    instead of returning `Err`. Every place that compiles a rule from config — authz, credentials,
//!    idp, timeout, guard — goes through [`compile`], so a bad rule is ALWAYS a graceful **build**
//!    error, never a request-time (or boot-time) panic.
//!
//! 2. **Vocabulary.** The namespaces a rule sees — `request`, `target`, `identity` — are a property
//!    of the *call*, not of any one plugin. They are built ONCE here (the [`target_*`]/[`identity`]/
//!    [`request`] value-builders) and assembled from a live [`ActionContext`] by [`CelEnv`]. So
//!    `target.provider`, `target.tool`, `identity.roles` mean the same thing in every plugin, and a
//!    new namespace (or field) lands in exactly one place instead of being re-implemented per plugin.
//!    (Before this, the `{kind:"llm", provider, model}` target was hand-rolled verbatim in authz,
//!    timeout, AND guard.)

use std::collections::HashMap;
use std::sync::Arc;

use cel_interpreter::{Context as CelContext, Program, Value as CelValue};

use crate::auth::AuthzTarget;
use crate::core::runtime::context::ActionContext;
use crate::domain::auth::Identity;

/// Compile a CEL source string, converting a parser panic into a build error.
pub fn compile(src: &str) -> anyhow::Result<Program> {
    std::panic::catch_unwind(|| Program::compile(src))
        .map_err(|_| anyhow::anyhow!("invalid CEL {src:?} (failed to parse)"))?
        .map_err(|e| anyhow::anyhow!("invalid CEL {src:?}: {e}"))
}

// ── The vocabulary (value-builders) ─────────────────────────────────────────────
//
// One definition of each namespace's SHAPE. Typed callers (authz, which keeps a typed
// `AuthzTarget` for rule-filtering) and the context-derived `CelEnv` both go through these.

/// `identity` — the resolved caller: `{id, tenant, account_type, roles, memberships, attributes}`.
pub fn identity(id: &Identity) -> CelValue {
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

/// `target` from the typed [`AuthzTarget`] — `{kind}` plus the kind's fields, so one rule set can
/// branch across planes (`llm` / `mcp-tool` / `management`).
pub fn target(t: &AuthzTarget) -> CelValue {
    match t {
        AuthzTarget::Llm { provider, model } => {
            target_llm(provider, model.as_deref().unwrap_or(""))
        }
        AuthzTarget::McpTool { server, tool, args } => target_mcp_tool(server, tool, args.as_value()),
        AuthzTarget::Management { resource, action } => target_management(resource, action),
    }
}

/// `target` for an LLM call: `{kind:"llm", provider, model}` (empty `model` = undeterminable).
pub fn target_llm(provider: &str, model: &str) -> CelValue {
    let mut m: HashMap<String, CelValue> = HashMap::new();
    m.insert("kind".to_string(), CelValue::from("llm"));
    m.insert("provider".to_string(), CelValue::from(provider.to_string()));
    m.insert("model".to_string(), CelValue::from(model.to_string()));
    m.into()
}

/// `target` for an MCP tool call: `{kind:"mcp-tool", server, tool, args}` — `args` is the tool's
/// JSON invocation, so a rule can gate on `target.args.repo` etc.
pub fn target_mcp_tool(server: &str, tool: &str, args: &serde_json::Value) -> CelValue {
    let mut m: HashMap<String, CelValue> = HashMap::new();
    m.insert("kind".to_string(), CelValue::from("mcp-tool"));
    m.insert("server".to_string(), CelValue::from(server.to_string()));
    m.insert("tool".to_string(), CelValue::from(tool.to_string()));
    m.insert("args".to_string(), json(args));
    m.into()
}

/// `target` for a control-plane action: `{kind:"management", resource, action}`.
pub fn target_management(resource: &str, action: &str) -> CelValue {
    let mut m: HashMap<String, CelValue> = HashMap::new();
    m.insert("kind".to_string(), CelValue::from("management"));
    m.insert("resource".to_string(), CelValue::from(resource.to_string()));
    m.insert("action".to_string(), CelValue::from(action.to_string()));
    m.into()
}

/// `request` — structural facts only (never client-claimed headers): `{method, path}`, plus
/// `body_bytes` when a body is available (the door guards key on it).
pub fn request(method: &str, path: &str, body_bytes: Option<i64>) -> CelValue {
    let mut m: HashMap<String, CelValue> = HashMap::new();
    m.insert("method".to_string(), CelValue::from(method.to_string()));
    m.insert("path".to_string(), CelValue::from(path.to_string()));
    if let Some(n) = body_bytes {
        m.insert("body_bytes".to_string(), CelValue::from(n));
    }
    m.into()
}

/// Arbitrary JSON → CEL (an MCP tool's `arguments`, recursive). Numbers map to int when integral.
pub fn json(v: &serde_json::Value) -> CelValue {
    use serde_json::Value;
    match v {
        Value::Null => CelValue::Null,
        Value::Bool(b) => CelValue::Bool(*b),
        Value::Number(n) => match n.as_i64() {
            Some(i) => CelValue::Int(i),
            None => CelValue::Float(n.as_f64().unwrap_or(0.0)),
        },
        Value::String(s) => CelValue::from(s.clone()),
        Value::Array(a) => CelValue::List(Arc::new(a.iter().map(json).collect())),
        Value::Object(o) => {
            let m: HashMap<String, CelValue> = o.iter().map(|(k, v)| (k.clone(), json(v))).collect();
            m.into()
        }
    }
}

fn empty_map() -> CelValue {
    HashMap::<String, CelValue>::new().into()
}

// ── The environment (context → vocabulary) ───────────────────────────────────────

/// The canonical CEL vocabulary for one call — `request`, `target`, `identity` — derived ONCE from
/// the live [`ActionContext`]. Any plugin that CEL-scopes a decision builds this and binds it, so
/// every rule across the gateway speaks the same vocabulary at whatever altitude it runs (a pre-auth
/// guard sees `target.*` once `resolve` ran but an empty `identity`; a post-auth rule sees both).
pub struct CelEnv {
    identity: CelValue,
    target: CelValue,
    request: CelValue,
}

impl CelEnv {
    /// Build the vocabulary from the current context. Each namespace is the empty map when its
    /// facts aren't resolved yet at this altitude (so an unreferenced namespace is simply unused;
    /// referencing a missing field is the rule author's error, surfaced by CEL).
    pub fn from_context(ctx: &ActionContext) -> Self {
        let identity = ctx.identity.as_ref().map(identity).unwrap_or_else(empty_map);
        // The SAME classification authz uses (`Llm`/`McpTool`), so `target.*` is identical whether
        // a guard, timeout, or authz reads it.
        let target = crate::auth::authz_target(ctx).map(|t| target(&t)).unwrap_or_else(empty_map);
        let request = match ctx.request.as_ref() {
            Some(r) => request(r.method.as_str(), &r.path.0, Some(r.body.0.len() as i64)),
            None => request("", &ctx.route.0, None),
        };
        Self { identity, target, request }
    }

    /// A fresh CEL context with the full vocabulary bound — the common path.
    pub fn context(&self) -> CelContext<'static> {
        let mut c = CelContext::default();
        c.add_variable_from_value("identity", self.identity.clone());
        c.add_variable_from_value("target", self.target.clone());
        c.add_variable_from_value("request", self.request.clone());
        c
    }
}
