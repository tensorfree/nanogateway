# Auth Service — design + build plan (Chapter 2)

> The plan for turning Chapter 2's two authenticators (`apikey`, `idp`) into a
> proper **ports-and-adapters** auth subsystem: one **Auth service** (users,
> memberships, keys) behind a **store port** (Postgres in prod, in-memory for
> tests), with **authenticators as adapters that share the service**, and **thin
> routes** (the service's own + adapter-contributed) that are mostly testable off
> the gateway entirely.

This is an implementation plan for the spike — not a concept doc. The concept
layer lives in [`design/abstractions-v3/auth.md`](../design/abstractions-v3/auth.md)
(the Identity model) and `behavior.md` (the authn/authz split, plugin routes).

---

## 0. Why — the shape we're after

Today `apikey` and `idp` each carry their *own* backend and bake the whole
Identity into the credential. That's fine as a toy but conflates four concerns the
research (and every mature IdP — Kratos, Keycloak, Zitadel, WorkOS) keeps apart:

| Concern | What it is | In our design |
| --- | --- | --- |
| **Authentication** | `credential → WHO` (verify a key / a JWT signature) | an **authenticator adapter** (`apikey`, `idp`) |
| **Identity resolution** | `WHO → WHAT` (memberships, roles, attributes) | the **Auth service**, authoritative |
| **Persistence** | where users/keys/memberships live | the **store port** (Postgres / in-memory) |
| **Management** | mutate the store (mint key, set membership) | **routes** — thin wrappers over the service |

The credential establishes WHO; **the gateway directory (service) is authoritative
for WHAT** — it *overrides* whatever the credential claimed. This is exactly
`auth.md`: IdP owns WHO (Group), the gateway owns WHAT (Workspace memberships).

## 1. Vocabulary (Kratos-aligned, so it reads as familiar)

- **`IdentityStore`** — the driven **port** (a trait): persistence of identities,
  credentials, memberships. Impls: `InMemoryStore` (tests/local), `PostgresStore`
  (prod). *Persistence-ignorant* — no SQL types in its signatures.
- **`AuthService`** — the domain **core**: behavior over the store (JIT
  provisioning, key lifecycle, membership resolution/override). Holds
  `Arc<dyn IdentityStore>`. This is what adapters and routes call.
- **Authenticator** (a.k.a. *strategy*) — an inbound adapter that verifies a
  credential and produces a **principal**: `apikey`, `idp`. Reserve "**IdP**" for
  the *external* OIDC issuer, never our own adapter.
- **Credential** — a stored per-method secret/metadata (an api-key hash; an OIDC
  subject binding). One identity has *many* credentials.
- **Identity** — the durable user record (the `domain::auth::Identity` we have).
- **Principal** — the verified subject flowing through a request.
- **JIT provisioning** — first IdP login → create an identity via **claims mapping**.
- **`AuthKey`** — the adapter-agnostic, hashable `(kind, id)` a credential resolves
  to: the **cache key + store credential key**. The service caches/looks-up by it and
  never branches on kind. (Named `AuthKey`, not `CredentialKey`, to stay distinct from
  the future *credentials plugin* — that holds the upstream provider key.)
- **`AuthCredential`** — the **cacheable interface** each credential type implements
  (`fn auth_key(&self) -> AuthKey`). `ApiKey` (api-key adapter) and `OidcToken` (IdP
  adapter) implement it: `ApiKey::new(raw).auth_key()`. The adapter owns its kind
  string + id derivation; **the core enumerates no kind**.
- **`ExecutionContext`** — the resolved, cacheable per-call bundle (identity + its
  resolved memberships/roles/attributes) the service returns and caches.

**The encapsulation rule (load-bearing):** the `AuthService` exposes ONE generic
`resolve(AuthKey, assertion: Option<Identity>)` and the `IdentityStore` one generic
`find_user_by_credential(&AuthKey)` — **no per-adapter method anywhere**. Adding an
authenticator = a new credential type implementing `AuthCredential` + a new kind
string it owns; the service, store, and cache are untouched (F18/F19). The
**cache is built from config** (`[auth.cache] kind = …`) like every other backend.

## 2. Architecture (hexagonal)

```
                         ┌──────────────────────────────────────────────┐
   data plane (chain)    │              AuthService  (core)              │   driven port
 ┌─────────────────┐     │   • resolve(credential-ref) → Identity        │  ┌───────────────┐
 │ apikey  (mw)    │────▶│   • resolve_or_provision_oidc(iss,sub,traits) │─▶│ IdentityStore │
 │ idp     (mw)    │────▶│   • mint_key / revoke_key                     │  │   (trait)     │
 └─────────────────┘     │   • get/set_memberships  (authoritative WHAT) │  └──────┬────────┘
        Enrich           └──────────────────────▲───────────────────────┘         │
   (auth-context-resolved)                       │                        ┌────────┴────────┐
 ┌─────────────────┐    control plane (routes)   │                        │ InMemoryStore   │ (tests)
 │ /api/v1/auth/   │─────────────────────────────┘                        │ PostgresStore   │ (prod, sqlx)
 │   keys, members │   thin handlers: extract → one service call → respond └─────────────────┘
 └─────────────────┘   guarded by the shared AuthService + AuthzEngine
```

Dependency points **inward**: the store implements the port the core defines; the
adapters and routes depend on the core; the core depends on nothing concrete.

## 3. The interfaces (sketch — signatures, not bodies)

**The port** — `#[async_trait]` because we inject `Arc<dyn IdentityStore>` (native
async-in-trait is stable but **not** `dyn`-compatible). Intent-named methods, not a
generic CRUD trait; **no `sqlx`/transaction types** leak through:

```rust
#[async_trait]
pub trait IdentityStore: Send + Sync {
    async fn find_identity(&self, user: &UserId) -> StoreResult<Option<Identity>>;
    async fn find_user_by_api_key(&self, hash: &ApiKeyHash) -> StoreResult<Option<UserId>>;
    async fn find_user_by_oidc(&self, iss: &str, sub: &str) -> StoreResult<Option<UserId>>;
    // JIT: create identity + bind the OIDC credential, atomically (unit of work).
    async fn provision_oidc_identity(&self, iss: &str, sub: &str, draft: IdentityDraft)
        -> StoreResult<UserId>;
    async fn mint_api_key(&self, user: &UserId, label: &str) -> StoreResult<(KeyId, ApiKeySecret)>;
    async fn revoke_api_key(&self, key: &KeyId) -> StoreResult<()>;
    async fn set_memberships(&self, user: &UserId, ws: Vec<WorkspaceId>) -> StoreResult<()>;
}
```

**The core** — holds the store, owns the *decisions* (so handlers stay dumb):

```rust
pub struct AuthService { store: Arc<dyn IdentityStore> }

impl AuthService {
    // data plane — used by adapters
    pub async fn authenticate_api_key(&self, key: &str) -> Option<Identity>;     // verify+resolve
    pub async fn authenticate_oidc(&self, iss: &str, sub: &str, traits: Traits)  // verify done by adapter
        -> Result<Identity>;                                                     // resolve OR JIT
    // control plane — used by routes
    pub async fn mint_key(&self, actor: &Identity, for_user: &UserId, label: &str) -> Result<MintedKey>;
    pub async fn set_memberships(&self, actor: &Identity, user: &UserId, ws: Vec<WorkspaceId>) -> Result<()>;
}
```

**Sharing it** — wrap in the concrete type and put it in the existing `Services`
registry (the composition root inserts it once; adapters `require::<AuthService>()`,
exactly how `resolve` fetches `ProviderResolver`). `dyn` isn't `Any`, so the
`Arc<dyn IdentityStore>` lives *inside* `AuthService`, which is the concrete keyed type.

## 4. The adapters become thin

- **`apikey`**: middleware reads the key → `service.authenticate_api_key(key)` →
  Identity → `Enrich`. The `[plugins.apikey.backend] kind="map"` **becomes a seed
  for `InMemoryStore`** — i.e. the config-defined users/keys load into the store.
  (Same config the user already likes; it now seeds the store instead of an
  ad-hoc map.) Provides `auth-context-resolved` — unchanged.
- **`idp`**: middleware validates the JWT (crypto — the adapter's own concern, the
  HS256/JWKS backend), extracts `sub` + maps claims → `Traits` (CEL, as built),
  then `service.authenticate_oidc(iss, sub, traits)` → resolve existing or **JIT
  provision** → Identity → `Enrich`. WHO from the token, WHAT from the store
  (override).
- **Both** still emit the same `Enrich` and provide the same capability, so
  `authorize` and the whole data-plane contract are **unchanged** — the Chapter-2
  scenario tests keep passing throughout the refactor.

## 5. The routes (control plane)

`PluginParts` gains a third contribution kind (the [plugin-routes design](../design/abstractions-v3/behavior.md#plugin--capability)):

```rust
pub struct PluginParts {
    pub middlewares: Vec<Arc<dyn Middleware>>,   // data plane (have)
    pub effectors:   Vec<Arc<dyn Effector>>,     // execution plane (have)
    pub routes:      Vec<RouteBundle>,           // control plane (NEW)
}
```

- A `RouteBundle` is "a mount prefix + an `axum::Router`" the plugin owns. The
  gateway collects them (like it collects effectors); `server.rs` **nests** each
  under `/api/v1/plugins/<name>/` *before* the proxy `fallback`. (`server.rs` is not
  frozen; the proxy router in `core/` is untouched.)
- **The service's own routes** (user/membership CRUD) are contributed by an `auth`
  service plugin: `GET/POST /api/v1/auth/users`, `PUT /api/v1/auth/users/:id/memberships`.
- **Adapter routes**: `apikey` adds `POST /api/v1/plugins/apikey/keys` (mint),
  `DELETE …/keys/:id` (revoke); `idp` may later add `/login`/`/callback`.
- **Guarding** (the "use IdP to guard the API"): the management sub-router gets an
  auth layer applied with axum's **`route_layer`** (so a 404 stays a 404, not a
  401). The guard **reuses the `AuthService`** to authenticate the caller and
  `authorize` to check they may administer — the *same logic* as the data plane,
  applied to the admin API. Resolved principal flows to handlers via `Extension`.
  Shared `AppState` via `FromRef` (one state carrying `Arc<AuthService>`), **not**
  per-module state (axum mixed-state merge/nest is a known rough edge).

> **Decision to confirm:** the guard *reuses the service* (simple) vs *runs the full
> proxy chain* for admin routes (maximally uniform, more plumbing). Recommend the
> former for the spike; note the latter as a future "uniform auth across planes."

## 6. Testing — most of it off the gateway (your point)

Three tiers, matching the research:

- **Tier 1 — service + adapters as plain async unit tests vs `InMemoryStore`.** No
  axum, no gateway, no Postgres. JIT provisioning, key mint/revoke, membership
  override, account-collision, error paths — all direct `AuthService` calls. This
  is the **bulk** of the tests and lives next to the service (`auth/service.rs`
  `#[cfg(test)]`), *not* in the `scenarios` harness.
- **Tier 2 — gateway scenario tests** (the existing `tests/chapter_2.rs`): the
  data-plane behavior (Enrich, authorize) through the real gateway. Plus a few
  thin **route** tests via `tower::ServiceExt::oneshot` (extract → status → guard:
  401 on bad credential).
- **Tier 3 — Postgres adapter** via `#[sqlx::test]` (throwaway DB per test) /
  `testcontainers`, only when `PostgresStore` lands. Not the default loop.

**The pitfall to police:** no domain logic in handlers. A handler = extract →
*one* service call → map to response. Any branch on domain state goes in the
service (else it can't be Tier-1 tested and gets duplicated across adapters).

## 7. Build order (slices — slowly but surely)

Each slice keeps the suite green; the data-plane contract never breaks.

1. ✅ **Extract the core.** `IdentityStore` (port) + `InMemoryStore` + `AuthService`
   in `src/auth/`; inserted into `Services`. `apikey` refactored to a thin adapter
   resolving via the service; the directory moved to a first-class `[users]` block
   seeding the store. Tier-1 unit tests off-gateway.
2. ✅ **IdP through the service + the adapter-agnostic refactor.** `idp` resolves via
   the generic `resolve(AuthKey, Some(asserted))`: an existing directory user
   **overrides** the assertion's WHAT; an unknown user is **JIT-provisioned** + the
   credential bound. The service/store/cache were made **fully adapter-agnostic**
   (`AuthKey` + `AuthCredential`, generic `find_user_by_credential`, no per-adapter
   method); the **cache is config-built** (`[auth.cache]`) and the service owns it
   (cache-hit + invalidation Tier-1 tests). *(OIDC keyed by mapped subject for now;
   faithful `(issuer, subject)` binding + api-key hashing are noted refinements.)*
3. ✅ **Plugin routes + richer policy.** Added `PluginParts.routes` + `RouteBundle` +
   server mounting (`nest_service` under `/api/v1/plugins/<name>`, beside the proxy
   fallback). `apikey` ships **mint/revoke** routes **guarded by the shared
   `AuthService` + `AuthzEngine`** (x-api-key or Bearer → resolve →
   `Management { resource: "api-key", action }` → CEL rule; 401/403). `authorize` grew to CEL over `identity` + `target` + `request`,
   optional/glob model match, provider-wide rules, and **fail-closed** on an
   undeterminable model. Thin route tests + policy tests. *(The guard reuses the service
   directly for authentication and the shared authorization engine for policy; it does not
   run the full proxy chain for management routes.)*
4. **Service management routes.** User/membership CRUD on `/api/v1/auth/**`.
5. **PostgresStore** (sqlx), behind the same port. Tier-3 tests. *(Prod; optional
   for the spike — the in-memory store proves the architecture.)*

## 8. Decisions (resolved)

1. **Naming** → **`AuthService`** (core) + **`IdentityStore`** (port). Kratos-aligned.
2. **Tier-1 test home** → a new **`src/auth/`** module (store + in-memory + service)
   with `#[cfg(test)]` units. Gateway-level tests stay in `tests/chapter_2.rs`.
3. **Admin-route guard** → **reuse the service** (an auth layer that calls the same
   `AuthService` + `authorize`). Run-the-proxy-chain noted as a future "uniform" option.
4. **Config / seeding → the user directory is first-class and seedable.** This is
   the load-bearing point: **scenarios must let an author DEFINE a population of
   users** (alice/bob/carol + memberships/attributes) to validate flows against.
   So:
   - **Tier-1**: seed the `InMemoryStore` *programmatically* (`store.add_identity(…)`).
   - **Tier-2 (scenarios)**: a config block defines the directory — a top-level
     **`[users.<id>]`** (the directory) that seeds the store, with credential
     adapters *referencing* those users: `[plugins.apikey.backend] kind="map"` maps
     `key → user-id`, `idp` maps `sub → user-id` (or JIT-provisions). The
     `apikey.backend.map` value MAY still inline a full user (the degenerate case),
     but the directory is the primary surface so one user can have many credentials
     and scenarios read as "here is my user population, now exercise it."
   - The store exposes a **seed API** used by both (`InMemoryStore::with_users(…)`),
     so a scenario's `[users]` and a unit test's `add_identity` hit the same path.

   *(Port granularity: one `IdentityStore` trait to start; split per-adapter read
   ports only if it bloats.)*

## 9. Pitfalls locked in (from research)

- `#[async_trait]` on the port (dyn-compatibility).
- Port stays persistence-ignorant; coarse unit-of-work methods over exposing a
  `Transaction`; **sqlx** so the adapter owns row→domain mapping.
- One shared `AppState` (`FromRef`); `route_layer` not `layer`; **add routes before
  layering** (axum gotcha).
- Handlers carry no domain logic.
- Frozen core stays frozen: the new field on `PluginParts` and the route mounting
  are in `plugins/` + `server.rs`, never `core/`.
