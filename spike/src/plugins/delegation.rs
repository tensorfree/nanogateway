//! Delegation — the `delegation` plugin (Chapter 3).
//!
//! "Claude on behalf of Alice", across as many hops as the call actually took. A
//! THIRD authenticator alongside `apikey`/`idp` — but where those resolve a single
//! Identity, this resolves a **delegation chain**: one Principal (the human, via the
//! IdP) plus an ordered list of Actors (the agents that carried the call). The two
//! chains of `auth.md` finally meet the data plane.
//!
//! ## Carrier
//! A header `tensorzero-delegation` holding an HS256 JWT in **RFC 8693 nested-`act`**
//! shape:
//! ```json
//! { "sub": "alice", "act": { "sub": "claude", "act": { "sub": "mcp-tool" } } }
//! ```
//! `sub` is the Principal. The outermost `act` is the **most-recent** actor; nesting
//! deeper is the prior chain — so the nesting *is* the audit trail (who delegated to
//! whom, in order). The signature is the IdP's attestation that this delegation was
//! issued: the first-cut trust check. (Per-hop attestation across *different* trust
//! domains — SPIFFE-style federation, one signer per boundary — is the next step;
//! here a single shared secret stands in for one trust domain.)
//!
//! ## What it produces
//!   * `ContextUpdate::Identity(principal)` — so authorization keys on the
//!     **Principal** (commitment #4): Alice's memberships/roles decide the call,
//!     never the agent's. Resolved through the shared `AuthService` (directory wins
//!     / JIT), exactly like `idp` — the IdP gives WHO, the directory gives WHAT.
//!   * `ContextUpdate::DelegationChain(chain)` — the full who-acted-for-whom chain,
//!     carried for audit. Each Actor is added through `DelegationChain::add_actor`,
//!     which enforces the **capability-attenuation invariant**: an Actor can never
//!     hold a broader scope than the one it acts for. Authority is passed down the
//!     chain, never amplified.
//!
//! Resolve-or-absent: no header / invalid token / unresolvable principal → no
//! action, never a reject (that's `authorize`'s call).

use std::sync::Arc;

use anyhow::{anyhow, bail, Result};
use async_trait::async_trait;
use jsonwebtoken::{decode, Algorithm, DecodingKey, Validation};
use serde::Deserialize;

use crate::auth::{AuthCredential, AuthService};
use crate::core::runtime::action::{Action, ActionKind, ContextUpdate};
use crate::core::runtime::capability::Capability;
use crate::core::runtime::context::ActionContext;
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;
use crate::domain::auth::{AccountType, Actor, DelegationChain, Identity, IdentityId, TenantId};
use crate::domain::names::PluginName;
use crate::plugins::idp::OidcToken;

#[derive(Debug, Deserialize)]
struct DelegationConfig {
    backend: BackendConfig,
}

#[derive(Debug, Deserialize)]
struct BackendConfig {
    #[serde(default = "default_kind")]
    kind: String,
    /// For `kind = "shared-secret"`: the HS256 signing secret (the IdP's key).
    #[serde(default)]
    secret: String,
    /// Optional `iss` to require on the token.
    #[serde(default)]
    issuer: Option<String>,
}

fn default_kind() -> String {
    "shared-secret".to_string()
}

/// How a delegation token is validated → its claims. Mirrors `idp`'s backend: the
/// first kind is HS256 shared-secret (hermetic). A real per-domain `jwks`/RS256
/// backend — one verification key per trust domain, federated — slots in here.
enum Backend {
    SharedSecret { secret: String, issuer: Option<String> },
}

impl Backend {
    /// `Some(claims)` if the token checks out, `None` otherwise — resolve-or-absent.
    fn validate(&self, token: &str) -> Option<serde_json::Value> {
        match self {
            Backend::SharedSecret { secret, issuer } => {
                let mut v = Validation::new(Algorithm::HS256);
                // TODO(security): exp/aud OFF — fine for the hermetic shared-secret test
                // backend, NOT for production. Per-hop federation (SPIFFE-style, one
                // verification key per trust boundary) must validate exp/aud/nbf; gate
                // this behind an explicit opt-in when that backend lands.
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

/// Parse the RFC 8693 nested-`act` claims into `(principal, actors)`. `actors` is
/// returned **earliest-first** (Principal-adjacent first), the order
/// `DelegationChain::add_actor` expects — so the innermost `act` (the first agent
/// the Principal delegated to) leads, the outermost (the current caller) trails.
fn parse_chain(claims: &serde_json::Value) -> Option<(String, Vec<String>)> {
    let principal = claims.get("sub")?.as_str()?.to_string();
    // Walk the `act` nesting outermost→innermost (most-recent → earliest).
    let mut outer_to_inner = Vec::new();
    let mut cur = claims.get("act");
    while let Some(act) = cur {
        outer_to_inner.push(act.get("sub")?.as_str()?.to_string());
        cur = act.get("act");
    }
    outer_to_inner.reverse();
    Some((principal, outer_to_inner))
}

struct DelegationMiddleware {
    backend: Backend,
    service: Arc<AuthService>,
}

impl DelegationMiddleware {
    fn delegation_token(ctx: &ActionContext) -> Option<String> {
        ctx.request
            .as_ref()?
            .headers
            .get("tensorzero-delegation")
            .map(|h| h.0.clone())
    }
}

#[async_trait]
impl Middleware for DelegationMiddleware {
    fn name(&self) -> &'static str {
        "delegation"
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
        // Resolve-or-absent: no token / bad signature → nothing.
        let Some(token) = Self::delegation_token(ctx) else { return Ok(vec![]) };
        let Some(claims) = self.backend.validate(&token) else { return Ok(vec![]) };
        let Some((principal_id, actor_ids)) = parse_chain(&claims) else { return Ok(vec![]) };

        // Resolve the PRINCIPAL through the shared directory — Alice's real
        // memberships/roles, so authorization decides on her (commitment #4).
        // Same path `idp` uses: the IdP asserts WHO, the directory is authoritative
        // for WHAT (directory-wins, else JIT-provision on first contact).
        let asserted = Identity {
            id: IdentityId(principal_id.clone()),
            account_type: AccountType::User,
            tenant: TenantId("default".to_string()),
            authorship: crate::domain::auth::Authorship::human_root(),
            memberships: vec![],
            max_scope: crate::domain::auth::Scope::universal(),
            roles: Default::default(),
            attributes: Default::default(),
        };
        let key = OidcToken::new(principal_id).auth_key();
        let Some(exec) = self.service.resolve(key, Some(asserted)).await? else {
            return Ok(vec![]);
        };
        let principal = exec.identity;

        // Build the chain Principal → Actor₁ → … . `add_actor` enforces capability
        // attenuation per link (an Actor's scope ⊆ the one it acts for) and refuses
        // a chain that tries to amplify authority — splicing protection lives here.
        let mut chain = DelegationChain::single(Actor {
            identity: principal.id.clone(),
            scope: principal.max_scope.clone(),
            account_type: principal.account_type,
        });
        for actor_id in actor_ids {
            chain
                .add_actor(Actor {
                    identity: IdentityId(actor_id),
                    // First cut: an Actor inherits the Principal's scope (equal —
                    // attenuation holds). A per-Actor scope (from the token or each
                    // Actor's directory entry) is the refinement that lets the chain
                    // genuinely narrow.
                    scope: principal.max_scope.clone(),
                    account_type: AccountType::Agent,
                })
                .map_err(|e| anyhow!("delegation: {e}"))?;
        }

        Ok(vec![
            Action::gateway(ActionKind::Context(ContextUpdate::Identity(principal)), "delegation"),
            Action::gateway(ActionKind::Context(ContextUpdate::DelegationChain(chain)), "delegation"),
        ])
    }
}

/// Self-registration (F18). Builds the token-validation backend; fingerprints over
/// its own config slice AND the directory (the principal resolves through it).
pub fn register(r: &mut crate::plugins::PluginRegistry) {
    r.register(
        "delegation",
        |deps| {
            let cfg: DelegationConfig = deps
                .plugin_config("delegation")?
                .ok_or_else(|| anyhow!("[plugins.delegation] is present but empty"))?;
            let backend = match cfg.backend.kind.as_str() {
                "shared-secret" => {
                    // Fail-fast: an empty HMAC `secret` would VERIFY attacker-minted
                    // tokens (anyone can sign with `""`). Refuse at build, not runtime.
                    if cfg.backend.secret.is_empty() {
                        bail!("delegation: shared-secret backend needs a non-empty `secret` \
                               (an empty HMAC key accepts attacker-minted tokens)");
                    }
                    Backend::SharedSecret { secret: cfg.backend.secret, issuer: cfg.backend.issuer }
                }
                other => bail!("delegation: unknown backend kind '{other}' (known: shared-secret)"),
            };
            let service = deps.services.require::<AuthService>()?;
            Ok(crate::plugins::PluginParts::middleware(Arc::new(DelegationMiddleware {
                backend,
                service,
            })))
        },
        |cfg| {
            serde_json::to_string(&(cfg.plugins.get(&PluginName::new("delegation")), &cfg.users))
                .unwrap_or_else(|e| format!("<unserializable delegation config: {e}>"))
        },
    );
}

inventory::submit! { crate::plugins::PluginRegistrar(register) }
