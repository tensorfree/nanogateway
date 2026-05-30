//! Auth — `request → Identity`, written in **CEL**, attachable globally or to a
//! single provider. Chapter 2's plugin.
//!
//! The whole concept in one line: **auth is a pure function from the inbound
//! request to a claimed Identity, and the operator writes that function in
//! config (CEL).** Each [`AuthRule`] is one CEL expression of type
//! `request → (identity-map | null)`. A request carries `method`, `path`, and
//! `headers`; the expression returns `{"id": …, "tenant": …, "roles": [...]}` to
//! authenticate, or `null` to decline. Extracting an Identity from a header is a
//! *toy* — its real purpose is to introduce CEL evaluation of the chain.
//!
//! Two knobs drive the **dynamic chain**:
//!   * **count** — one Rule → one `auth:<name>` Middleware; two Rules → two.
//!   * **mode** — `any` (OR): the first matching Rule wins, later Rules drop out
//!     of *this call's* recorded path. `all` (AND): every Rule must match (roles
//!     unioned); a failing Rule rejects 401.
//!
//! A trailing `auth-gate` rejects 401 when nothing authenticated.
//!
//! **Attach scope** is set by *where the config sits*: `[plugins.auth]` is global
//! (every route); `[providers.<name>.auth]` is scoped to that provider's routes.
//! Scoping is decided at **build time** via [`Middleware::applies_to_route`] —
//! refinement runs after AuthResolve, too late to keep a provider-scoped Rule off
//! another provider's chain. The same attach mechanism will serve Models and
//! Deployments later.

use std::collections::BTreeSet;
use std::sync::Arc;

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use cel_interpreter::objects::{Key, Map as CelMap};
use cel_interpreter::{Context as CelContext, Program, Value as CelValue};
use serde::{Deserialize, Serialize};

use crate::core::runtime::action::{Action, ActionKind, ContextUpdate, DelegationSource, ReactiveAction};
use crate::core::runtime::context::ActionContext;
use crate::core::runtime::layer::{Capability, Layer, RouteContext};
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;
use crate::domain::auth::{AccountType, Authorship, Identity, IdentityId, Scope, TenantId};
use crate::domain::names::{LayerName, Reason, StatusCode};
use crate::domain::request::{Method, Request};
use crate::providers::ProviderMounts;

/// This plugin's config slice — a `mode` + an ordered list of [`AuthRule`]s.
/// Read from `[plugins.auth]` (global) or `[providers.<name>.plugins.auth]`
/// (scoped to that provider); the *shape* is identical, only the reach differs.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AuthConfig {
    #[serde(default)]
    pub mode: AuthMode,
    #[serde(default)]
    pub rules: Vec<AuthRule>,
}

/// How a set of Rules combine. `Any` is OR (first match wins — present *any*
/// accepted credential); `All` is AND (every Rule must match, roles unioned).
/// The mode is what makes the resolved chain dynamic: under `Any` the later
/// Rules drop out once one matches; under `All` they all run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthMode {
    #[default]
    Any,
    All,
}

/// One authentication Rule — a named CEL expression of type `request → Identity`.
/// It is evaluated against the inbound `request` (`method`, `path`, `headers`)
/// and returns a map of Identity attributes
/// (`{"id": …, "tenant": …, "roles": [...]}`) on a match, or `null` to decline.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthRule {
    /// Surfaces in the resolved chain as `auth:<name>`, so a scenario can assert
    /// *which* Rule authenticated.
    pub name: String,
    /// The CEL expression: `request → (identity-map | null)`.
    pub cel: String,
}

/// Where an attachment's Rules apply. `Global` = every route; `Provider` matches
/// a mount's `/v1/proxy/<key>` prefix (the convention the relay uses too).
#[derive(Clone, Debug)]
enum AuthScope {
    Global,
    Provider { prefix: String },
}

impl AuthScope {
    fn matches(&self, route: &RouteContext<'_>) -> bool {
        match self {
            AuthScope::Global => true,
            AuthScope::Provider { prefix } => {
                let p = route.path.as_str();
                // Prefix match on a path boundary so `/v1/proxy/anthropic` does
                // not also claim `/v1/proxy/anthropic-staging`.
                p == prefix || p.strip_prefix(prefix.as_str()).is_some_and(|rest| rest.starts_with('/'))
            }
        }
    }
}

/// One CEL Rule, compiled once at build (fail-fast on a bad expression).
struct CompiledRule {
    /// Interned `auth:<name>` — the Middleware name surfaced in the chain.
    mw_name: &'static str,
    program: Arc<Program>,
}

/// One attach point: a scope + a mode + its compiled Rules.
struct Attachment {
    scope: AuthScope,
    mode: AuthMode,
    rules: Vec<CompiledRule>,
}

impl Attachment {
    fn compile(scope: AuthScope, cfg: &AuthConfig) -> Result<Self> {
        let rules = cfg
            .rules
            .iter()
            .map(|r| {
                let program = Program::compile(&r.cel)
                    .map_err(|e| anyhow!("auth rule '{}': invalid CEL: {e}", r.name))?;
                // Middleware names are `&'static str`; rule names come from config,
                // so we intern them once. Bounded by the distinct rule names and
                // rebuilt only on hot-reload — a deliberate spike simplification.
                let mw_name: &'static str = Box::leak(format!("auth:{}", r.name).into_boxed_str());
                Ok(CompiledRule { mw_name, program: Arc::new(program) })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Attachment { scope, mode: cfg.mode, rules })
    }
}

pub struct AuthLayer {
    attachments: Vec<Attachment>,
}

impl Layer for AuthLayer {
    fn name(&self) -> &'static str {
        "auth"
    }
    fn provides(&self) -> Vec<Capability> {
        vec![Capability::AUTH_CONTEXT_RESOLVED]
    }
    fn requires(&self) -> Vec<Capability> {
        vec![]
    }
    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        // Rules first, gates last — within the AuthResolve Stage the Composer
        // preserves this order, so every Rule runs before the gate checks
        // whether anything authenticated.
        let mut mws: Vec<Arc<dyn Middleware>> = Vec::new();
        for att in &self.attachments {
            for r in &att.rules {
                mws.push(Arc::new(AuthRuleMiddleware {
                    mw_name: r.mw_name,
                    scope: att.scope.clone(),
                    mode: att.mode,
                    program: r.program.clone(),
                }));
            }
        }
        for att in &self.attachments {
            mws.push(Arc::new(AuthGateMiddleware { scope: att.scope.clone() }));
        }
        mws
    }
}

/// One CEL Rule as a Middleware at `Stage::AuthResolve`.
struct AuthRuleMiddleware {
    mw_name: &'static str,
    scope: AuthScope,
    mode: AuthMode,
    program: Arc<Program>,
}

#[async_trait]
impl Middleware for AuthRuleMiddleware {
    fn name(&self) -> &'static str {
        self.mw_name
    }
    fn stage(&self) -> Stage {
        Stage::AuthResolve
    }
    fn surface(&self) -> Surface {
        Surface::Action // a failing `all` Rule rejects the call
    }
    fn category(&self) -> Category {
        Category::Policy
    }
    fn applies_to_route(&self, route: &RouteContext<'_>) -> bool {
        self.scope.matches(route)
    }

    async fn run(&self, ctx: &ActionContext) -> Result<Vec<Action>> {
        // `any` (OR): once a prior Rule authenticated, the rest drop out of this
        // call's path — the dynamic chain in action.
        if matches!(self.mode, AuthMode::Any) && ctx.identity.is_some() {
            return Ok(vec![]);
        }
        // The inbound facts. `evaluate`/`serve` always put the request here.
        let Some(req) = ctx.request.as_ref() else {
            return Ok(vec![]);
        };

        match self.evaluate(req)? {
            Some(claim) => {
                let identity = match (self.mode, ctx.identity.as_ref()) {
                    // `all` (AND): merge onto the running Identity — keep its
                    // id/tenant, union the roles.
                    (AuthMode::All, Some(existing)) => {
                        let mut roles = existing.roles.clone();
                        roles.extend(claim.roles);
                        Identity { roles, ..existing.clone() }
                    }
                    _ => claim.into_identity(),
                };
                Ok(vec![Action {
                    kind: ActionKind::Context(ContextUpdate::Identity(identity)),
                    delegation_source: DelegationSource::gateway_default(self.mw_name),
                    middleware: self.mw_name,
                }])
            }
            None => match self.mode {
                // `all`: a Rule that declines fails the whole call.
                AuthMode::All => Ok(vec![Action {
                    kind: ActionKind::Reactive(ReactiveAction::Reject {
                        status: StatusCode(401),
                        reason: Reason::new(format!("auth rule '{}' did not authenticate", self.mw_name)),
                    }),
                    delegation_source: DelegationSource::gateway_default(self.mw_name),
                    middleware: self.mw_name,
                }]),
                // `any`: silently fall through to the next Rule (the gate decides).
                AuthMode::Any => Ok(vec![]),
            },
        }
    }
}

impl AuthRuleMiddleware {
    /// Run the compiled CEL against the request → `Some(claim)` on a map result,
    /// `None` on `null`. Anything else is a config error.
    fn evaluate(&self, req: &Request) -> Result<Option<Claim>> {
        let mut cel = CelContext::default();
        cel.add_variable_from_value("request", request_to_cel(req));
        let value = self
            .program
            .execute(&cel)
            .map_err(|e| anyhow!("auth rule '{}': CEL execution failed: {e}", self.mw_name))?;
        match value {
            CelValue::Null => Ok(None),
            CelValue::Map(m) => Ok(Some(Claim::from_cel_map(&m, self.mw_name)?)),
            other => Err(anyhow!(
                "auth rule '{}' must return an identity map or null, got {other:?}",
                self.mw_name
            )),
        }
    }
}

/// The trailing gate: if nothing authenticated, reject 401. Always present when
/// auth is attached (mode-independent — it is the net under `any`, and a no-op
/// under `all`, where Rules reject themselves).
struct AuthGateMiddleware {
    scope: AuthScope,
}

#[async_trait]
impl Middleware for AuthGateMiddleware {
    fn name(&self) -> &'static str {
        "auth-gate"
    }
    fn stage(&self) -> Stage {
        Stage::AuthResolve
    }
    fn surface(&self) -> Surface {
        Surface::Action
    }
    fn category(&self) -> Category {
        Category::Policy
    }
    fn applies_to_route(&self, route: &RouteContext<'_>) -> bool {
        self.scope.matches(route)
    }

    async fn run(&self, ctx: &ActionContext) -> Result<Vec<Action>> {
        if ctx.identity.is_some() {
            return Ok(vec![]);
        }
        Ok(vec![Action {
            kind: ActionKind::Reactive(ReactiveAction::Reject {
                status: StatusCode(401),
                reason: Reason::new("authentication required: no auth rule matched".to_string()),
            }),
            delegation_source: DelegationSource::gateway_default("auth-gate"),
            middleware: "auth-gate",
        }])
    }
}

/// A successfully-authenticated claim, parsed out of the CEL result map.
struct Claim {
    id: String,
    tenant: String,
    roles: BTreeSet<String>,
    account_type: AccountType,
}

impl Claim {
    fn from_cel_map(m: &CelMap, mw_name: &str) -> Result<Self> {
        let id = map_string(m, "id")
            .ok_or_else(|| anyhow!("auth rule '{}': result map needs a string `id`", mw_name))?;
        let tenant = map_string(m, "tenant").unwrap_or_else(|| "default".to_string());
        let roles = map_get(m, "roles").map(cel_string_list).unwrap_or_default();
        let account_type = map_string(m, "account_type")
            .map(|s| parse_account_type(&s))
            .unwrap_or(AccountType::User);
        Ok(Claim { id, tenant, roles, account_type })
    }

    fn into_identity(self) -> Identity {
        Identity {
            id: IdentityId(self.id),
            account_type: self.account_type,
            tenant: TenantId(self.tenant),
            authorship: Authorship::human_root(),
            memberships: vec![],
            // A toy authenticated caller gets the universal scope — Chapter 2 has
            // no authorization gate yet (that arrives with the Workspace chapter).
            max_scope: Scope::universal(),
            roles: self.roles,
        }
    }
}

/// Build the CEL `request` variable: `{method, path, headers}`.
fn request_to_cel(req: &Request) -> CelValue {
    use std::collections::HashMap;
    let headers: HashMap<String, CelValue> =
        req.headers.iter().map(|(k, v)| (k.to_string(), CelValue::from(v.to_string()))).collect();
    let mut map: HashMap<String, CelValue> = HashMap::new();
    map.insert("method".to_string(), CelValue::from(method_str(req.method)));
    map.insert("path".to_string(), CelValue::from(req.path.as_str().to_string()));
    map.insert("headers".to_string(), headers.into());
    map.into()
}

fn method_str(m: Method) -> &'static str {
    match m {
        Method::Get => "GET",
        Method::Post => "POST",
        Method::Put => "PUT",
        Method::Patch => "PATCH",
        Method::Delete => "DELETE",
        Method::Head => "HEAD",
        Method::Options => "OPTIONS",
    }
}

fn parse_account_type(s: &str) -> AccountType {
    match s {
        "service_account" => AccountType::ServiceAccount,
        "agent" => AccountType::Agent,
        _ => AccountType::User,
    }
}

/// Look up a string-keyed entry in a CEL map.
fn map_get<'a>(m: &'a CelMap, key: &str) -> Option<&'a CelValue> {
    m.map.iter().find_map(|(k, v)| match k {
        Key::String(s) if s.as_str() == key => Some(v),
        _ => None,
    })
}

fn map_string(m: &CelMap, key: &str) -> Option<String> {
    map_get(m, key).and_then(cel_string)
}

fn cel_string(v: &CelValue) -> Option<String> {
    match v {
        CelValue::String(s) => Some(s.to_string()),
        _ => None,
    }
}

fn cel_string_list(v: &CelValue) -> BTreeSet<String> {
    match v {
        CelValue::List(items) => items.iter().filter_map(cel_string).collect(),
        _ => BTreeSet::new(),
    }
}

/// Self-registration (F18): the `auth` Layer reads its global `[plugins.auth]`
/// slice AND the per-provider `[providers.<name>.auth]` configs (via the injected
/// `ProviderMounts` service), compiles every CEL Rule once, and fails the boot if
/// any expression is invalid. The core never names it.
pub fn register(r: &mut crate::layers::LayerRegistry) {
    r.register("auth", |deps| {
        let mut attachments: Vec<Attachment> = Vec::new();

        // Global attach: `[plugins.auth]` → every route.
        if let Some(cfg) = deps.plugin_config::<AuthConfig>("auth")? {
            if !cfg.rules.is_empty() {
                attachments.push(Attachment::compile(AuthScope::Global, &cfg)?);
            }
        }

        // Per-provider attach: `[providers.<name>.plugins.auth]` → that provider's
        // routes. Read from the mount's GENERIC plugin map (same `plugin_config`
        // path as the global slice), so the mount never names this plugin.
        if let Some(mounts) = deps.services.get::<ProviderMounts>() {
            let key = LayerName::new("auth");
            for (provider, mount) in mounts.iter() {
                let Some(value) = mount.plugins.get(&key) else { continue };
                let cfg: AuthConfig = serde_yaml::from_value(value.clone())
                    .map_err(|e| anyhow!("invalid [providers.{provider}.plugins.auth]: {e}"))?;
                if !cfg.rules.is_empty() {
                    let prefix = format!("/v1/proxy/{provider}");
                    attachments.push(Attachment::compile(AuthScope::Provider { prefix }, &cfg)?);
                }
            }
        }

        Ok(Arc::new(AuthLayer { attachments }) as Arc<dyn Layer>)
    });
}

inventory::submit! { crate::layers::LayerRegistrar(register) }
