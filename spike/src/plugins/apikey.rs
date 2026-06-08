//! API-key authentication — the `apikey` plugin (Chapter 2).
//!
//! An **authenticator adapter**: it reads the presented gateway key (`tensorzero-api-key`, else
//! `Authorization: Bearer …`) and resolves it through the shared **`AuthService`**.
//! The service maps the key to a user (WHO) and returns the full Identity (WHAT —
//! memberships/roles/attributes, from the directory). The adapter is thin: verify
//! the credential's presence, call one service method, emit the `Enrich`.
//!
//! **Resolve-or-absent**: a missing or unknown key leaves `Identity` unset and the
//! middleware emits NOTHING — it never 401s (that's `authorize`'s call). It PROVIDES
//! `auth-context-resolved`, the Capability `authorize` requires.
//!
//! There is no per-plugin backend anymore — the directory (users + key bindings)
//! lives in the shared store, seeded from `[users]`. Adding a key, or a whole user,
//! is a directory edit, not a plugin edit.

use std::sync::Arc;

use async_trait::async_trait;

use crate::auth::{AuthCredential, AuthKey, AuthService, AuthzEngine, AuthzTarget, Decision, RequestFacts};
use crate::domain::auth::IdentityId;
use crate::core::runtime::action::{Action, ActionKind, ContextUpdate};
use crate::core::runtime::capability::Capability;
use crate::core::runtime::context::ActionContext;
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;

/// The api-key **credential** — this adapter's type. It OWNS the `"api-key"` kind
/// and how the cache id is derived (the raw key today; a hash later — the transform
/// lives here, symmetric with the directory seed). It implements the cacheable
/// interface and that's all the service needs.
pub struct ApiKey(String);

impl ApiKey {
    pub fn new(raw: impl Into<String>) -> Self {
        Self(raw.into())
    }
}

impl AuthCredential for ApiKey {
    fn auth_key(&self) -> AuthKey {
        AuthKey::new("api-key", self.0.clone())
    }
}

// ── Management (control plane) ──────────────────────────────────────────────────
// The api-key-specific half of minting: generate an unguessable key + form its
// `AuthKey`; the generic bind/revoke + cache invalidation live in `AuthService`.
// These are PLAIN functions — testable in-process (no HTTP). The HTTP routes (next
// sub-step) are thin wrappers over exactly these.

/// Mint a new api-key for `user`: generate an unguessable key, bind it via the
/// service, and return the plaintext **once** (the caller shows it to the user; it's
/// never recoverable after). The kind + key derivation stay in this adapter.
pub async fn mint(service: &AuthService, user: &IdentityId) -> anyhow::Result<String> {
    let key = format!("sk-{}", uuid::Uuid::new_v4().simple());
    service.bind_credential(ApiKey::new(&key).auth_key(), user).await?;
    Ok(key)
}

/// Revoke an api-key — unbind + cache-invalidate via the service, so it fails on the
/// very next request.
pub async fn revoke(service: &AuthService, raw_key: &str) -> anyhow::Result<()> {
    service.revoke_credential(&ApiKey::new(raw_key).auth_key()).await
}

// ── The control-plane routes (thin HTTP wrappers over mint/revoke) ──────────────
// `/api/v1/plugins/apikey/keys` — a plugin OWNS this subtree (targets.md "two
// roots"). Handlers do extract → one call → respond; the behavior lives in the
// `mint`/`revoke` functions above (Tier-1 tested). A guard reuses the SAME
// `AuthService` to authenticate the caller and require the `admin` role — the
// gateway's own API authed by the same machinery as proxy traffic.

use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
struct MintRequest {
    /// The directory user the new key authenticates as.
    user: String,
}

#[derive(Serialize)]
struct MintResponse {
    /// The plaintext key — shown ONCE; never recoverable after.
    key: String,
}

/// The management routes' shared state: the `AuthService` (authenticate the caller +
/// run mint/revoke) and the shared `AuthzEngine` (the SAME authorization the data
/// plane uses).
#[derive(Clone)]
struct MgmtState {
    service: Arc<AuthService>,
    engine: Arc<AuthzEngine>,
}

async fn mint_handler(
    State(st): State<MgmtState>,
    Json(req): Json<MintRequest>,
) -> Result<Json<MintResponse>, StatusCode> {
    // TODO(backend): once the store distinguishes not-found from I/O, split this into
    // 404 (no such directory user) vs 500 (store failure). For now every error is a
    // store failure (the in-memory backend can't fail) — but we log it, never swallow.
    match mint(&st.service, &IdentityId(req.user)).await {
        Ok(key) => Ok(Json(MintResponse { key })),
        Err(e) => {
            eprintln!("[apikey] mint failed: {e:#}");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn revoke_handler(State(st): State<MgmtState>, Path(key): Path<String>) -> StatusCode {
    match revoke(&st.service, &key).await {
        Ok(()) => StatusCode::NO_CONTENT,
        Err(e) => {
            eprintln!("[apikey] revoke failed: {e:#}");
            StatusCode::INTERNAL_SERVER_ERROR
        }
    }
}

/// The management guard — **the same auth mechanism as the data plane**. It
/// authenticates the caller (via the `AuthService`, tensorzero-api-key or Bearer) into an
/// Execution Context, then asks the shared `AuthzEngine` to authorize a
/// `Management { resource: "api-key", action }` target (action derived from the HTTP
/// method). No bespoke role check — the policy is `[[authz.rules]]`, exactly like
/// proxy traffic. Default-deny: a management target with no granting rule is 403.
async fn admin_guard(State(st): State<MgmtState>, req: Request, next: Next) -> Response {
    let action = match *req.method() {
        axum::http::Method::POST => "create",
        axum::http::Method::DELETE => "delete",
        axum::http::Method::GET => "read",
        axum::http::Method::PUT | axum::http::Method::PATCH => "update",
        _ => "other",
    };
    let target = AuthzTarget::Management { resource: "api-key".into(), action: action.into() };
    let request = RequestFacts {
        method: req.method().as_str().to_string(),
        path: req.uri().path().to_string(),
    };

    // Same credential rule as the data plane (`extract_key`): `tensorzero-api-key`,
    // else `Authorization: Bearer`.
    let presented = extract_key(
        req.headers().get("tensorzero-api-key").and_then(|v| v.to_str().ok()),
        req.headers().get("authorization").and_then(|v| v.to_str().ok()),
    );
    let exec = match &presented {
        Some(k) => st.service.resolve(ApiKey::new(k.clone()).auth_key(), None).await.ok().flatten(),
        None => None,
    };
    let identity = exec.as_ref().map(|e| e.identity());

    match st.engine.decide(identity, &target, &request) {
        Ok(Decision::Allow) => next.run(req).await,
        Ok(Decision::Deny { status, reason }) => {
            let code = axum::http::StatusCode::from_u16(status.get())
                .unwrap_or(axum::http::StatusCode::FORBIDDEN);
            (code, reason).into_response()
        }
        Err(e) => {
            eprintln!("[apikey] authz error: {e:#}");
            (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "authorization error").into_response()
        }
    }
}

/// Build the api-key management `RouteBundle` — state-applied, so the server nests
/// it as a Service. The guard runs only on matched routes (`route_layer`), so an
/// unknown path under the prefix stays a 404, not a 401.
fn management_routes(service: Arc<AuthService>, engine: Arc<AuthzEngine>) -> crate::plugins::RouteBundle {
    let state = MgmtState { service, engine };
    let router = Router::new()
        .route("/keys", post(mint_handler))
        .route("/keys/{key}", delete(revoke_handler))
        .route_layer(middleware::from_fn_with_state(state.clone(), admin_guard))
        .with_state(state);
    crate::plugins::RouteBundle { prefix: "/api/v1/plugins/apikey".to_string(), router }
}

struct ApiKeyMiddleware {
    service: Arc<AuthService>,
}

/// The presented GATEWAY key from the request headers: `tensorzero-api-key` (the
/// gateway's OWN product key — named so it's never confused with the upstream
/// provider's `x-api-key` that credentials injects on the way out), else
/// `Authorization: Bearer <key>` (scheme case-insensitive). ONE definition, used by
/// both the data-plane middleware and the management guard, so they accept exactly the
/// same credentials. (Deliberately NOT `x-api-key` — that header is the provider's, on
/// the outbound side; accepting it inbound is the collision Chapter 4 untangles.)
fn extract_key(tensorzero: Option<&str>, authorization: Option<&str>) -> Option<String> {
    if let Some(k) = tensorzero {
        return Some(k.to_string());
    }
    authorization.and_then(crate::auth::parse_bearer).map(str::to_string)
}

impl ApiKeyMiddleware {
    fn presented_key(ctx: &ActionContext) -> Option<String> {
        let headers = &ctx.request.as_ref()?.headers;
        extract_key(
            headers.get("tensorzero-api-key").map(|v| v.0.as_str()),
            headers.get("authorization").map(|v| v.0.as_str()),
        )
    }
}

#[async_trait]
impl Middleware for ApiKeyMiddleware {
    fn name(&self) -> &'static str {
        "apikey"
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

    async fn run(&self, ctx: &ActionContext) -> anyhow::Result<Vec<Action>> {
        // Resolve-or-absent. No key, or a key the directory doesn't know, → no
        // action. Whether an absent Identity is fatal is `authorize`'s call. A
        // *store* error (vs not-found) propagates as a 5xx — never silent anon.
        let Some(key) = Self::presented_key(ctx) else { return Ok(vec![]) };
        // The adapter's own credential type yields the AuthKey; a stored credential
        // carries no assertion (None) → it must already exist, else absent.
        let Some(exec) = self.service.resolve(ApiKey::new(key).auth_key(), None).await? else {
            return Ok(vec![]);
        };
        // Slice: the data plane still carries `Identity`; unwrap the resolved
        // ExecutionContext to it. (It grows to carry the full context later.)
        Ok(vec![Action::gateway(
            ActionKind::Context(ContextUpdate::Identity(exec.identity)),
            "apikey",
        )])
    }
}

/// Self-registration (F18). The adapter holds the shared `AuthService` (the
/// composition root built it from `[users]`); it carries no backend of its own.
pub fn register(r: &mut crate::plugins::PluginRegistry) {
    r.register(
        "apikey",
        |deps| {
            let service = deps.services.require::<AuthService>()?;
            let engine = deps.services.require::<AuthzEngine>()?;
            Ok(crate::plugins::PluginParts {
                // data plane: the authenticator middleware.
                middlewares: vec![Arc::new(ApiKeyMiddleware { service: service.clone() })],
                effectors: vec![],
                // control plane: the mint/revoke management routes — guarded by the
                // SAME AuthService + AuthzEngine the data plane uses.
                routes: vec![management_routes(service, engine)],
                ..Default::default()
            })
        },
        // This plugin's behavior depends on BOTH the directory (the adapter resolves
        // against `[users]`) AND the authz rules (its management routes enforce `[authz]`
        // via a captured `AuthzEngine`). So fingerprint over both: an authz-only change must
        // rebuild this plugin too, or its management routes keep a stale engine after a
        // reload. A serialization failure becomes a non-empty sentinel (not `""`) so
        // distinct-but-unserializable configs can't alias to the same fingerprint.
        |cfg| {
            serde_json::to_string(&(&cfg.users, &cfg.authz))
                .unwrap_or_else(|e| format!("<unserializable apikey deps: {e}>"))
        },
    );
}

inventory::submit! { crate::plugins::PluginRegistrar(register) }

#[cfg(test)]
mod tests {
    //! Tier-1: the api-key management LOGIC, in-process — no HTTP, no gateway. The
    //! HTTP route (next) is a thin wrapper over these same functions.

    use super::*;
    use crate::auth::{AuthService, InMemoryStore};
    use crate::domain::auth::{AccountType, Authorship, Identity, Scope, TenantId};
    use std::sync::Arc;

    fn service_with_alice() -> AuthService {
        let store = InMemoryStore::new();
        store.add_identity(Identity {
            id: IdentityId("alice".into()),
            account_type: AccountType::User,
            tenant: TenantId("acme".into()),
            authorship: Authorship::human_root(),
            memberships: vec![],
            max_scope: Scope::universal(),
            roles: Default::default(),
            attributes: Default::default(),
        });
        AuthService::new(Arc::new(store))
    }

    #[tokio::test]
    async fn minted_key_authenticates_then_revocation_kills_it() {
        let svc = service_with_alice();

        // Mint → the returned key authenticates as alice.
        let key = mint(&svc, &IdentityId("alice".into())).await.unwrap();
        let ctx = svc.resolve(ApiKey::new(&key).auth_key(), None).await.unwrap();
        assert_eq!(ctx.expect("authenticates").identity().id.0, "alice");

        // Revoke → the same key fails immediately.
        revoke(&svc, &key).await.unwrap();
        let after = svc.resolve(ApiKey::new(&key).auth_key(), None).await.unwrap();
        assert!(after.is_none(), "revoked key no longer authenticates");
    }

    #[tokio::test]
    async fn minted_keys_are_unique() {
        let svc = service_with_alice();
        let a = mint(&svc, &IdentityId("alice".into())).await.unwrap();
        let b = mint(&svc, &IdentityId("alice".into())).await.unwrap();
        assert_ne!(a, b, "each mint yields a fresh, unguessable key");
    }
}
