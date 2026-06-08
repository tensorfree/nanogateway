//! Credentials — the **upstream** key plane. Distinct from auth (Chapter 2,
//! the *inbound* identity): access was already decided there. This is purely *which
//! upstream key does this call use*, and *how to attach it*.
//!
//! `(ExecutionContext, target) → a secret + how to inject it`, in two halves:
//!   * **which secret** — the [`CredentialStore`] port, resolved from scope-able
//!     `[[credentials]]` rules (provider + optional CEL over identity/target). Maps a
//!     key to a **scope** (a tenant's BYOK key, a `prod`-workspace key, …). The value
//!     lives in an **env var** (config references the name); an [`EnvSource`] reads it
//!     (process env in production, an injected map in tests — non-flaky).
//!   * **how to inject it** — the provider's [`CredentialSchema`](crate::domain::provider::CredentialSchema)
//!     (the "key schema": `x-api-key` vs `Authorization: Bearer`), provider-declared.
//!
//! The plugin (see `plugins/credentials.rs`) resolves the secret, renders it through
//! the provider's schema, and emits a `RewriteRequest` that sets the upstream header
//! and strips the caller's inbound credential. Mock-backed + config-seeded like the
//! Chapter-2 directory, so scenarios test it with no real secrets.

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::{anyhow, Result};
use cel_interpreter::{Context as CelContext, Program, Value as CelValue};
use serde::{Deserialize, Serialize};

use crate::domain::auth::Identity;
use crate::domain::secret::Secret;

/// Where secret VALUES come from. Config references env-var NAMES; this resolves them.
/// `Process` reads the real environment (production); `Fixed` is an injected map for
/// tests (so scenarios don't mutate process env — non-flaky).
#[derive(Clone)]
pub enum EnvSource {
    Process,
    Fixed(BTreeMap<String, String>),
}

impl EnvSource {
    pub fn get(&self, name: &str) -> Option<String> {
        match self {
            EnvSource::Process => std::env::var(name).ok(),
            EnvSource::Fixed(m) => m.get(name).cloned(),
        }
    }
}

/// One `[[credentials]]` rule: scope by `provider` (+ optional CEL over
/// `identity`/`target`), the secret's `env` var, and an optional schema override
/// (`header`/`format`, defaulting to the provider's).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CredentialRuleConfig {
    pub provider: String,
    #[serde(default)]
    pub cel: Option<String>,
    /// The env var holding the secret value.
    pub env: String,
    /// Optional schema override; default is the provider's `credential_schema`.
    #[serde(default)]
    pub header: Option<String>,
    #[serde(default)]
    pub format: Option<String>,
}

/// The rendered credential the plugin injects: a header name + a **`Secret`** value,
/// already formatted through the schema (`Bearer sk-…` / the raw key). The value is a
/// `Secret` so it can't leak into the trace/audit when the plugin puts it in an Action.
/// `reference` is the audit-safe provenance — WHICH credential (env var) + WHY (the
/// matched scope) — carrying **no** secret, so it's the part that *is* logged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCredential {
    pub header: String,
    pub value: Secret,
    pub reference: String,
}

/// The driven port: resolve the upstream credential for a call. Mock/in-memory now;
/// a real secret-manager backend implements the same trait later.
pub trait CredentialStore: Send + Sync {
    /// `(identity, provider, model) → the upstream credential`, or `None` when no rule
    /// scopes to this call (the call forwards keyless — the upstream will reject, which
    /// is honest). The identity is `None` for an anonymous (public-target) call.
    fn resolve(
        &self,
        identity: Option<&Identity>,
        provider: &str,
        model: Option<&str>,
    ) -> Option<ResolvedCredential>;
}

/// The shared credentials **service** — a concrete handle over the `CredentialStore`
/// port, so it lives in the typed `Services` registry (`dyn` isn't `Any`). Mirrors
/// `AuthService`. The plugin fetches this; the backend stays swappable.
#[derive(Clone)]
pub struct Credentials {
    store: Arc<dyn CredentialStore>,
}

impl Credentials {
    pub fn new(store: Arc<dyn CredentialStore>) -> Self {
        Self { store }
    }
    pub fn resolve(
        &self,
        identity: Option<&Identity>,
        provider: &str,
        model: Option<&str>,
    ) -> Option<ResolvedCredential> {
        self.store.resolve(identity, provider, model)
    }
}

/// A compiled credential rule: its scope (provider + optional CEL) + the resolved
/// schema + the env var name.
struct Rule {
    provider: String,
    program: Option<Arc<Program>>,
    /// The original CEL source (kept only for the audit `reference` — the WHY); the
    /// compiled `program` is what actually evaluates.
    scope: Option<String>,
    header: String,
    format: String,
    env: String,
}

/// The config-seeded store: rules in order, **first match wins**. The value is read
/// from the `EnvSource` at resolve time. Schema defaults come from the provider, so
/// the composition root resolves each rule's provider schema when building this.
pub struct ConfiguredCredentialStore {
    rules: Vec<Rule>,
    env: EnvSource,
}

impl ConfiguredCredentialStore {
    /// Build from config. `schema_for` supplies a provider's default `(header, format)`
    /// (the composition root passes a closure over the provider registry), used unless
    /// a rule overrides it. Compiles any CEL up front — a bad expression fails the boot.
    pub fn build(
        rule_configs: &[CredentialRuleConfig],
        env: EnvSource,
        schema_for: impl Fn(&str) -> (String, String),
    ) -> Result<Self> {
        let mut rules = Vec::new();
        for rc in rule_configs {
            let program = match &rc.cel {
                Some(src) => Some(Arc::new(
                    crate::cel::compile(src).map_err(|e| anyhow!("credentials: {e}"))?,
                )),
                None => None,
            };
            let (default_header, default_format) = schema_for(&rc.provider);
            rules.push(Rule {
                provider: rc.provider.clone(),
                program,
                scope: rc.cel.clone(),
                header: rc.header.clone().unwrap_or(default_header),
                format: rc.format.clone().unwrap_or(default_format),
                env: rc.env.clone(),
            });
        }
        Ok(Self { rules, env })
    }
}

impl CredentialStore for ConfiguredCredentialStore {
    fn resolve(
        &self,
        identity: Option<&Identity>,
        provider: &str,
        model: Option<&str>,
    ) -> Option<ResolvedCredential> {
        for rule in &self.rules {
            if rule.provider != provider {
                continue;
            }
            if let Some(program) = &rule.program {
                if !cel_scope_holds(program, identity, provider, model) {
                    continue;
                }
            }
            // First matching rule wins. Read the secret from the env source; a missing
            // env var means "no credential" (resolve-or-absent) rather than a panic.
            let secret = self.env.get(&rule.env)?;
            // Audit-safe provenance: the env var NAME (not its value) + the matched
            // scope (the WHY). This is what lands in the trace; the value is a `Secret`.
            let reference = match &rule.scope {
                Some(cel) => format!("{} (scope: {cel})", rule.env),
                None => rule.env.clone(),
            };
            return Some(ResolvedCredential {
                header: rule.header.clone(),
                value: Secret::new(rule.format.replace("{key}", &secret)),
                reference,
            });
        }
        None
    }
}

/// Evaluate a rule's CEL scope over `identity` + `target` (same namespaces as authz),
/// so a key can be scoped to a tenant, workspace membership, model, etc.
fn cel_scope_holds(
    program: &Program,
    identity: Option<&Identity>,
    provider: &str,
    model: Option<&str>,
) -> bool {
    use std::collections::HashMap;
    let mut cel = CelContext::default();
    // identity (empty-ish if anonymous)
    let mut id_m: HashMap<String, CelValue> = HashMap::new();
    if let Some(id) = identity {
        id_m.insert("id".into(), CelValue::from(id.id.0.clone()));
        id_m.insert("tenant".into(), CelValue::from(id.tenant.0.clone()));
        let ms: Vec<CelValue> = id.memberships.iter().map(|w| CelValue::from(w.0.clone())).collect();
        id_m.insert("memberships".into(), CelValue::List(Arc::new(ms)));
        let roles: Vec<CelValue> = id.roles.iter().map(|r| CelValue::from(r.clone())).collect();
        id_m.insert("roles".into(), CelValue::List(Arc::new(roles)));
        let attrs: HashMap<String, CelValue> =
            id.attributes.iter().map(|(k, v)| (k.clone(), CelValue::from(v.clone()))).collect();
        id_m.insert("attributes".into(), attrs.into());
    }
    cel.add_variable_from_value("identity", id_m);
    let mut t_m: HashMap<String, CelValue> = HashMap::new();
    t_m.insert("provider".into(), CelValue::from(provider.to_string()));
    t_m.insert("model".into(), CelValue::from(model.unwrap_or("").to_string()));
    cel.add_variable_from_value("target", t_m);
    matches!(program.execute(&cel), Ok(CelValue::Bool(true)))
}

#[cfg(test)]
mod tests {
    //! Tier-1: credential resolution off-gateway, with a `Fixed` env (no process env,
    //! no real secrets) — the testable-mock approach.

    use super::*;
    use crate::domain::auth::{AccountType, Authorship, IdentityId, Scope, TenantId, WorkspaceId};
    use std::collections::{BTreeMap, BTreeSet};

    fn ident(tenant: &str, workspaces: &[&str]) -> Identity {
        Identity {
            id: IdentityId("u".into()),
            account_type: AccountType::User,
            tenant: TenantId(tenant.into()),
            authorship: Authorship::human_root(),
            memberships: workspaces.iter().map(|w| WorkspaceId(w.to_string())).collect(),
            max_scope: Scope::universal(),
            roles: BTreeSet::new(),
            attributes: BTreeMap::new(),
        }
    }

    fn store(rules: Vec<CredentialRuleConfig>, env: &[(&str, &str)]) -> ConfiguredCredentialStore {
        let env = EnvSource::Fixed(env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect());
        // Anthropic default schema = x-api-key; everything else = bearer (good enough for tests).
        ConfiguredCredentialStore::build(&rules, env, |p| {
            if p == "anthropic" {
                ("x-api-key".into(), "{key}".into())
            } else {
                ("authorization".into(), "Bearer {key}".into())
            }
        })
        .unwrap()
    }

    fn rule(provider: &str, cel: Option<&str>, env: &str) -> CredentialRuleConfig {
        CredentialRuleConfig {
            provider: provider.into(),
            cel: cel.map(str::to_string),
            env: env.into(),
            header: None,
            format: None,
        }
    }

    #[test]
    fn provider_rule_resolves_via_env_and_schema() {
        let s = store(vec![rule("anthropic", None, "ANTH_KEY")], &[("ANTH_KEY", "sk-gw")]);
        let c = s.resolve(Some(&ident("acme", &[])), "anthropic", Some("claude-opus-4-8")).unwrap();
        assert_eq!(c.header, "x-api-key");
        assert_eq!(c.value.expose(), "sk-gw"); // x-api-key schema → raw key
        assert_eq!(c.reference, "ANTH_KEY"); // audit shows the env var, not the secret
    }

    #[test]
    fn bearer_provider_formats_the_value() {
        let s = store(vec![rule("openai", None, "OAI_KEY")], &[("OAI_KEY", "sk-oai")]);
        let c = s.resolve(None, "openai", None).unwrap();
        assert_eq!(c.header, "authorization");
        assert_eq!(c.value.expose(), "Bearer sk-oai");
    }

    #[test]
    fn cel_scopes_the_key_to_a_tenant() {
        // acme brings its own key (BYOK); everyone else gets the gateway key. First
        // match wins, so the scoped rule is listed first.
        let rules = vec![
            rule("anthropic", Some("identity.tenant == \"acme\""), "ACME_KEY"),
            rule("anthropic", None, "GW_KEY"),
        ];
        let s = store(rules, &[("ACME_KEY", "sk-acme"), ("GW_KEY", "sk-gw")]);
        let acme = s.resolve(Some(&ident("acme", &[])), "anthropic", None).unwrap();
        assert_eq!(acme.value.expose(), "sk-acme");
        // The reference carries WHY (the matched scope), with no secret.
        assert_eq!(acme.reference, "ACME_KEY (scope: identity.tenant == \"acme\")");
        assert_eq!(s.resolve(Some(&ident("other", &[])), "anthropic", None).unwrap().value.expose(), "sk-gw");
    }

    #[test]
    fn missing_env_var_resolves_to_nothing() {
        let s = store(vec![rule("anthropic", None, "ABSENT")], &[]);
        assert!(s.resolve(None, "anthropic", None).is_none());
    }

    #[test]
    fn unscoped_provider_has_no_credential() {
        let s = store(vec![rule("anthropic", None, "K")], &[("K", "v")]);
        assert!(s.resolve(None, "openai", None).is_none(), "no rule for openai → keyless");
    }
}
