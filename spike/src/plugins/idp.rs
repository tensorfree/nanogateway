//! IdP authentication — the `idp` plugin (Chapter 2, slice A).
//!
//! A *second* authenticator, alongside `apikey` — proving authorization is written
//! once regardless of credential type. It validates a Bearer **JWT** and maps its
//! claims to an `Identity`, then emits the same **Enrich** action `apikey` does and
//! provides the same `auth-context-resolved` Capability. `authorize` doesn't change.
//!
//! Three pieces:
//!   * a **backend** that validates the token. The first kind is `shared-secret`
//!     (HS256) — hermetic: a test mints a token with the same secret. A real
//!     `jwks`/RS256 backend is a later kind (same trait shape).
//!   * a **CEL claim mapping** — `claims → {id, tenant, roles?, attributes?}`,
//!     compiled once at build. This is how "whatever the IdP sends" becomes our
//!     Identity (WHO + whatever the claims carry).
//!   * the shared **`AuthService`** — the mapped identity goes through
//!     `authenticate_oidc`, which either resolves an **existing directory user**
//!     (the directory is authoritative for WHAT — memberships/roles override the
//!     token) or **JIT-provisions** a new one on first login. So `idp` and `apikey`
//!     share one directory; the IdP gives WHO, the directory gives WHAT.
//!
//! Resolve-or-absent: no token, or an invalid one, leaves `Identity` absent and
//! emits nothing — it never 401s (that's `authorize`'s call).

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{anyhow, bail, Result};
use async_trait::async_trait;
use cel_interpreter::objects::{Key, Map as CelMap};
use cel_interpreter::{Context as CelContext, Program, Value as CelValue};
use jsonwebtoken::{decode, Algorithm, DecodingKey, Validation};
use serde::Deserialize;

use crate::auth::{AuthCredential, AuthKey, AuthService};
use crate::core::runtime::action::{Action, ActionKind, ContextUpdate};
use crate::core::runtime::capability::Capability;
use crate::core::runtime::context::ActionContext;
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;
use crate::domain::auth::{AccountType, Authorship, Identity, IdentityId, Scope, TenantId};
use crate::domain::names::PluginName;

#[derive(Debug, Deserialize)]
struct IdpConfig {
    /// CEL mapping `claims → {id, tenant, roles?, attributes?}`. Required.
    claims: String,
    backend: IdpBackendConfig,
}

#[derive(Debug, Deserialize)]
struct IdpBackendConfig {
    #[serde(default = "default_idp_kind")]
    kind: String,
    /// For `kind = "shared-secret"`: the HS256 signing secret.
    #[serde(default)]
    secret: String,
    /// Optional `iss` to require on the token.
    #[serde(default)]
    issuer: Option<String>,
}

fn default_idp_kind() -> String {
    "shared-secret".to_string()
}

/// How a token is validated → its claims. The first kind is HS256 shared-secret
/// (hermetic test backend); a real `jwks`/RS256 backend slots in here later.
enum IdpBackend {
    SharedSecret { secret: String, issuer: Option<String> },
}

impl IdpBackend {
    /// Validate the token; `Some(claims)` if it checks out, `None` otherwise
    /// (bad signature, wrong issuer, …) — resolve-or-absent, never an error.
    fn validate(&self, token: &str) -> Option<serde_json::Value> {
        match self {
            IdpBackend::SharedSecret { secret, issuer } => {
                let mut v = Validation::new(Algorithm::HS256);
                // TODO(security): exp/aud validation is OFF. This is acceptable ONLY for
                // the hermetic shared-secret *test* backend (minimal tokens, no clock). The
                // production path is a JWKS/RS256 backend that MUST validate exp + aud +
                // nbf; until it exists, no deployment should run shared-secret with real
                // traffic. Gate this behind an explicit opt-in (`allow_unexpiring`) when the
                // real backend lands, so production can't silently inherit "tokens never
                // expire."
                v.validate_exp = false;
                v.validate_aud = false;
                v.required_spec_claims = Default::default();
                if let Some(iss) = issuer {
                    v.set_issuer(&[iss]);
                }
                decode::<serde_json::Value>(token, &DecodingKey::from_secret(secret.as_bytes()), &v)
                    .ok()
                    .map(|d| d.claims)
            }
        }
    }
}

/// The OIDC **credential** — this adapter's type. It OWNS the `"oidc"` kind and the
/// cache id (the mapped subject today; an `(issuer, subject)` pair later). Implements
/// the cacheable interface — the service only ever sees the `AuthKey` it yields.
pub struct OidcToken {
    subject: String,
}

impl OidcToken {
    pub fn new(subject: impl Into<String>) -> Self {
        Self { subject: subject.into() }
    }
}

impl AuthCredential for OidcToken {
    fn auth_key(&self) -> AuthKey {
        AuthKey::new("oidc", self.subject.clone())
    }
}

struct IdpMiddleware {
    backend: IdpBackend,
    mapping: Arc<Program>,
    service: Arc<AuthService>,
}

impl IdpMiddleware {
    fn bearer_token(ctx: &ActionContext) -> Option<String> {
        let header = ctx.request.as_ref()?.headers.get("authorization")?;
        // Shared parser: scheme case-insensitive, token trimmed (RFC 7235).
        crate::auth::parse_bearer(&header.0).map(str::to_string)
    }
}

#[async_trait]
impl Middleware for IdpMiddleware {
    fn name(&self) -> &'static str {
        "idp"
    }
    fn stage(&self) -> Stage {
        Stage::AUTH_RESOLVE
    }
    fn provides(&self) -> Vec<Capability> {
        vec![Capability::AUTH_CONTEXT_RESOLVED]
    }
    fn surface(&self) -> Surface {
        Surface::Action
    }
    fn category(&self) -> Category {
        Category::Enrichment
    }

    async fn run(&self, ctx: &ActionContext) -> Result<Vec<Action>> {
        // Resolve-or-absent: no token / invalid token → no action, never a reject.
        let Some(token) = Self::bearer_token(ctx) else { return Ok(vec![]) };
        let Some(claims) = self.backend.validate(&token) else { return Ok(vec![]) };

        // Map the IdP's claims to our Identity via the operator's CEL.
        let mut cel = CelContext::default();
        cel.add_variable_from_value("claims", json_to_cel(&claims));
        let mapped = self
            .mapping
            .execute(&cel)
            .map_err(|e| anyhow!("idp: claim mapping CEL failed: {e}"))?;
        let from_claims = identity_from_cel(mapped)?;

        // OIDC is an EXTERNAL ASSERTION: hand the service the adapter's AuthKey plus
        // the asserted identity (Some). The service reconciles — existing directory
        // user wins (override), else JIT-provision. Store errors propagate (5xx).
        let key = OidcToken::new(from_claims.id.0.clone()).auth_key();
        let Some(exec) = self.service.resolve(key, Some(from_claims)).await? else {
            return Ok(vec![]);
        };

        // Slice: unwrap the resolved ExecutionContext to the Identity the data plane carries today.
        Ok(vec![Action::gateway(
            ActionKind::Context(ContextUpdate::Identity(exec.identity)),
            "idp",
        )])
    }
}

/// Build an `Identity` from the CEL mapping's result map (`{id, tenant, roles,
/// attributes}`). `id` is required; the rest default. `memberships` stays empty —
/// WHAT is the directory backend's job (a later slice), not the token's.
fn identity_from_cel(v: CelValue) -> Result<Identity> {
    let CelValue::Map(m) = v else {
        bail!("idp claim mapping must return a map, got {v:?}");
    };
    let id = map_string(&m, "id").ok_or_else(|| anyhow!("idp mapping result needs a string `id`"))?;
    let tenant = map_string(&m, "tenant").unwrap_or_else(|| "default".to_string());
    let roles = map_get(&m, "roles").map(cel_string_set).unwrap_or_default();
    let attributes = map_get(&m, "attributes").map(cel_string_map).unwrap_or_default();
    Ok(Identity {
        id: IdentityId(id),
        account_type: AccountType::User,
        tenant: TenantId(tenant),
        authorship: Authorship::human_root(),
        memberships: vec![],
        max_scope: Scope::universal(),
        roles,
        attributes,
    })
}

/// serde_json::Value → CEL Value (so the mapping CEL can read `claims.sub`, etc).
fn json_to_cel(v: &serde_json::Value) -> CelValue {
    match v {
        serde_json::Value::Null => CelValue::Null,
        serde_json::Value::Bool(b) => CelValue::Bool(*b),
        serde_json::Value::Number(n) => n
            .as_i64()
            .map(CelValue::Int)
            .unwrap_or_else(|| CelValue::Float(n.as_f64().unwrap_or(0.0))),
        serde_json::Value::String(s) => CelValue::from(s.clone()),
        serde_json::Value::Array(a) => CelValue::List(Arc::new(a.iter().map(json_to_cel).collect())),
        serde_json::Value::Object(o) => {
            let m: HashMap<String, CelValue> =
                o.iter().map(|(k, v)| (k.clone(), json_to_cel(v))).collect();
            m.into()
        }
    }
}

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

fn cel_string_set(v: &CelValue) -> std::collections::BTreeSet<String> {
    match v {
        CelValue::List(items) => items.iter().filter_map(cel_string).collect(),
        _ => std::collections::BTreeSet::new(),
    }
}

fn cel_string_map(v: &CelValue) -> std::collections::BTreeMap<String, String> {
    match v {
        CelValue::Map(m) => m
            .map
            .iter()
            .filter_map(|(k, v)| match k {
                Key::String(s) => cel_string(v).map(|val| (s.to_string(), val)),
                _ => None,
            })
            .collect(),
        _ => std::collections::BTreeMap::new(),
    }
}

/// Self-registration (F18). Compiles the claim-mapping CEL at build; builds the
/// token-validation backend. Fingerprints over its own config slice.
pub fn register(r: &mut crate::plugins::PluginRegistry) {
    r.register(
        "idp",
        |deps| {
            let cfg: IdpConfig = deps
                .plugin_config("idp")?
                .ok_or_else(|| anyhow!("[plugins.idp] is present but empty"))?;
            let backend = match cfg.backend.kind.as_str() {
                "shared-secret" => {
                    // An empty HMAC key verifies attacker-minted tokens — refuse at build,
                    // never at request time. (Same guard `delegation` enforces.)
                    if cfg.backend.secret.is_empty() {
                        bail!("idp: shared-secret backend needs a non-empty `secret` (an empty HMAC key accepts forged tokens)");
                    }
                    IdpBackend::SharedSecret { secret: cfg.backend.secret, issuer: cfg.backend.issuer }
                }
                other => bail!("idp: unknown backend kind '{other}' (known: shared-secret)"),
            };
            let mapping = crate::cel::compile(&cfg.claims)
                .map_err(|e| anyhow!("idp: invalid claim-mapping CEL: {e}"))?;
            let service = deps.services.require::<AuthService>()?;
            Ok(crate::plugins::PluginParts::middleware(Arc::new(IdpMiddleware {
                backend,
                mapping: Arc::new(mapping),
                service,
            })))
        },
        // Depends on its own config slice AND the directory (resolved via the
        // shared service), so fingerprint over both — stable because `users` is a
        // BTreeMap.
        |cfg| {
            serde_json::to_string(&(cfg.plugins.get(&PluginName::new("idp")), &cfg.users))
                .unwrap_or_else(|e| format!("<unserializable idp config: {e}>"))
        },
    );
}

inventory::submit! { crate::plugins::PluginRegistrar(register) }
