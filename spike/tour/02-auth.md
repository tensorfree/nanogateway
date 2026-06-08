# Chapter 2 — Identity

[← Tour home](README.md) · Prev: [Passthrough](01-passthrough.md) · Next: [Delegation](03-delegation.md) · **Tests:** [`tests/chapter_2.rs`](../tests/chapter_2.rs)

> Chapter 1 forwarded the caller's own key, blindly. Chapter 2 makes the gateway **know who is
> calling** and **whether they may** — and gets right, first, the thing most "auth" gets wrong:
> **authentication is not authorization.**

## Intro

**What we look at.** Turning a credential into a *who* (**authentication**), then deciding what that
who may do (**authorization**) — with *many* ways to log in (an API key, an IdP token, …) but **one**
policy engine over all of them.

**Concepts introduced:**
- **Plugin vs Service** — the spike's split for every stateful capability (recurs in credentials,
  usage, budgets). One **`AuthService`**, many thin authenticator **plugins**.
- **Execution Context / Identity** — the resolved *who + what* a call carries.
- **CEL authorization** — one rule language over `(identity, target, request)`, run identically
  across the data plane *and* the gateway's own management routes.
- **The keystone capability** — `authorize` can't exist without an authenticator (build fails).

**Why it matters (architecture + product).** Conflating authn and authz is the classic mistake —
keep them apart and you can add a new *way to log in* (your IdP) without touching a single
authorization rule. **Product:** enterprises authenticate agents via their IdP, so there's **no
API-key to mint, hand out, or track** — exactly the direction the ecosystem is moving (Anthropic and
others issue short-lived OAuth/JWT tokens to agents). Architecturally, this is the first chapter
where the **chain depends on identity** and where a **Service** stands behind the plugins.

---

## Part 1 — what it does

### Start from the scenarios (this is the product)

```yaml
# ① Authenticate — a key resolves WHO; the call still forwards (authn ENRICHES, never blocks)
request: { method: POST, path: /v1/proxy/anthropic/v1/messages, headers: { tensorzero-api-key: sk-alice } }
expect:
  actions:
    - resolve: { provider: anthropic }
    - enrich:  { id: alice, tenant: acme, roles: [engineer] }   # ← the proof WHO was resolved
    - forward: { host: api.anthropic.com, path: /v1/messages }
```

**② Authorize** — a restricted model (rule: `provider=anthropic model=claude-opus-4-8 cel='identity.id
== "alice"'`). bob **authenticates fine** but the rule denies him — `enrich` fires, *then* `reject`.
authn ≠ authz in one trace:

```yaml
request: { method: POST, path: /v1/proxy/anthropic/v1/messages,
           headers: { tensorzero-api-key: sk-bob }, body: '{"model":"claude-opus-4-8"}' }
expect:
  reject: 403
  actions:
    - enrich: { id: bob }    # bob WAS authenticated…
    - reject: 403            # …and authorization denied. (alice → forward; no key → 401.)
```

**③ A second authenticator (IdP)** — the *same* authorize rule judges a token identity unchanged;
authorization is written **once**, only *how* the identity arrived differs.

```yaml
request: { headers: { authorization: "Bearer <jwt with sub=alice>" }, body: '{"model":"claude-opus-4-8"}' }
expect:  { actions: [ { enrich: { id: alice } }, { forward: { host: api.anthropic.com, path: /v1/messages } } ] }
```

**④ Richer CEL** — the *whole call* (`identity` + `target` + `request`), not just the caller:

```toml
[[authz.rules]]  # cel = '"prod" in identity.memberships'                                    — workspace membership
[[authz.rules]]  # cel = 'identity.attributes["contractor"] != "true" || target.model.startsWith("claude-haiku")'
[[authz.rules]]  # cel = '!request.path.contains("/batches") || "admin" in identity.roles'   — path + role
```

**⑤ The gateway's own management routes**, guarded by the *same* engine + CEL (one mechanism, two
planes — rule `'"admin" in identity.roles'`):

```
POST /api/v1/plugins/apikey/keys   (tensorzero-api-key: sk-admin)  →  200 {"key":"sk-…"}
                                   (sk-engineer)                   →  403   # same engine, different rule
```

```yaml
# ⑥ A cassette HIT is STILL gated by auth — replay is not a bypass
request: { headers: { tensorzero-api-key: sk-alice, tensorzero-vcr: capital-of-japan } }
expect:  { body: Tokyo }      # alice authorized → the recorded answer; an unauthorized caller is rejected, no replay
```

Every one is a real test in [`tests/chapter_2.rs`](../tests/chapter_2.rs) — 37 of them, the same
*validate-before-ship* discipline from Chapter 1, now for **identity**: you define a user population
and prove your auth policy behaves *before production*.

> **⭐ Feature — IdP auth, no keys to track.** Authenticate agents with your existing IdP's
> short-lived tokens; the gateway maps claims → Identity. No API-key minting/rotation/leakage. And
> the *same* authorization rules apply whether the caller used a key or a token.

### The concept that runs through it all: Plugin vs Service

This is the spike's split for **every stateful capability** (credentials, usage, budgets all follow
it). The two have different jobs:

```mermaid
flowchart TD
  req[request: a key, or a Bearer token] --> ak["apikey<br/><i>plugin (thin)</i>"]
  req --> idp["idp<br/><i>plugin (thin)</i>"]
  ak -- "resolve(AuthKey)" --> svc
  idp -- "resolve + JIT-provision" --> svc
  subgraph svc ["AuthService — owns domain logic + state, behind ports"]
    store[("IdentityStore<br/>the directory")]
    cache[("context cache")]
  end
  ak --> ec["Execution Context<br/>(one shape, however you logged in)"]
  idp --> ec
  ec --> authz["authorize — ONE engine (CEL)<br/>data plane AND management plane"]
```

- A **Service** stands on its own: it owns the domain logic, the **state**, and its **ports** (the
  `AuthService` holds the directory + a cache behind traits). It exposes an **internal API** (a Rust
  trait) that plugins call, and — for control-plane operations — the gateway exposes that API as
  **management routes** *using the exact same tooling as any route* (so authz guards them like
  anything else; §⑤).
- A **Plugin** is the thin middleware that **depends on a Service** (typed DI:
  `deps.services.require::<AuthService>()`), turns its result into chain Actions, and may **contribute
  its own gateway API** (the apikey plugin adds `POST/DELETE /keys`).

**Two plugins, one Service.** `apikey` and `idp` are different *adapters* over the **one**
`AuthService` — and each produces the **same** Execution Context shape, which is exactly why
authorization is written once. Adding an authentication method is **a new plugin, not a new
service**, and the authz engine + directory + every rule stay untouched.

> They differ only in how they relate to the directory: `apikey` is **stored** — it looks the
> subject up (the user must exist). `idp` is **external-assertion** — it can JIT-create a user on
> first login and seed roles from claims, after which the directory is authoritative (WHO from the
> token, WHAT from the directory).

### Service-first — and "static config" is a real backend

The directory is a **Service**, accessed through an `IdentityStore` **port**. The spike's backend is
**in-memory, seeded from `[users]`** — and that's not a toy: it's a *static-config backend* of a real
service interface (a production deployment swaps in a Postgres store behind the same port). Seeding
from config **is state ingestion** — you preload the population, then validate policy against it:

```toml
[users.alice]
tenant       = "acme"
roles        = ["engineer"]
workspaces   = ["engineering/platform", "prod"]       # named, NESTED nodes (a child implies its parents)
attributes   = { tier = "premium", team = "infra" }   # open metadata bag
credentials  = { api-key = ["sk-alice"], oidc = [] }  # keyed by KIND — one user, many credentials

[plugins.apikey]    # an authenticator adapter on the service
[plugins.idp]       # a second one — same service, same Execution Context shape
```

> **⭐ State ingestion as a test/validation primitive.** Because the in-memory backend is seeded from
> config, a scenario can stand up *any* population — "alice the premium contractor in `prod`" — and
> assert the policy, with no DB and no live IdP. Every Service in later chapters ships the same:
> an in-memory backend you can pre-seed (so multi-request and existing-state tests are cheap).

### Authorization — one engine, the whole call, both planes

`authorize` is **public-by-default** on the data plane (a target with no rule is open; a restricted
one admits only identities whose **CEL** rule passes) and **deny-by-default** on the management plane
(the mirror). The rule is CEL over `identity` (the resolved context — `id`, `tenant`, `roles`,
`memberships`, `attributes[…]`), `target` (provider + model, model optional + `*` glob), and
`request` (method + path). Compiled once at build — a bad expression fails the boot. Rules **compose
with AND** (allowlists without a separate mode) and the gate **fails closed** (model-scoped policy +
undeterminable model → reject, never silently public).

The matrix (each a test):

| Request to `claude-opus-4-8` | authenticator | `authorize` | Outcome |
| --- | --- | --- | --- |
| `tensorzero-api-key: sk-alice` | resolves **alice** | rule passes | **forward** |
| `tensorzero-api-key: sk-bob` | resolves **bob** | rule fails | **403** |
| `Authorization: Bearer <alice jwt>` | `idp` resolves **alice** | *same* rule passes | **forward** |
| no credential | resolves nothing | restricted, no identity | **401** |
| any/no credential, a *public* model | (n/a) | no rule matches | **forward** |

> **The keystone.** `authorize` **requires** the `auth-context-resolved` capability `apikey`/`idp`
> **provide**. Configure `authorize` with no authenticator and the gateway **refuses to build** — the
> Chapter-1 "never run an invalid config" guarantee, now with a consumer. (`idp_empty_shared_secret_refuses_to_build`.)

And the management plane is the *same engine*: minting a key authenticates the caller → Execution
Context, then asks the shared `AuthzEngine` to authorize a `Management { resource: "api-key", action }`
target. Same CEL grammar (`'"admin" in identity.roles'`, `'identity.id == "alice"'`), per-`(resource,
action)` granularity ("engineers may create keys, only admins delete"). One mechanism, two planes —
only the *target shape* differs.

### The console adapts to the plugins, too

A plugin that contributes an **API** should contribute its **UI** — else additivity stops at the
backend. The console is a *projection of the active plugin set*: an IdP-only deployment shows no
api-key panel; turn `apikey` on and a key-management panel appears. SOTA leads (not yet built):
**module federation / micro-frontends** (each plugin ships a UI bundle the shell mounts), **schema-
driven UI** (auto-render forms from each route's OpenAPI/JSON-Schema — the key panel falls out of
`POST /keys`), or a **plugin manifest** declaring console contributions. (Tracked in
[`CONTROL-PLANE-PLAN.md`](../CONTROL-PLANE-PLAN.md).)

### What you can build right now

✅ Authenticate with API keys **or** your IdP (JWT), same authz over both ·
✅ define & validate a user population before production (state-seeded directory) ·
✅ public-by-default data plane, deny-by-default management plane, one CEL engine ·
✅ gate on the whole call — identity × target × request ·
✅ a misconfigured auth gateway **won't start** ·
✅ mint/revoke keys over guarded management routes.

---

## Part 2 — under the hood

*The shape, not the detail — ports, the one engine, where each level is tested.*

### Ports-and-adapters: the Service is testable without the gateway

```mermaid
flowchart LR
  subgraph service ["AuthService (src/auth/)"]
    resolve["resolve / provision / bind / revoke"]
    resolve --> isp["IdentityStore (port)"]
    resolve --> csp["ContextCache (port)"]
  end
  isp -.-> mem["InMemoryStore<br/>(seeded from [users])"]
  isp -.-> pg["Postgres<br/>(production)"]
  csp -.-> memc["in-memory"]
  csp -.-> redis["Redis<br/>(production)"]
```

The service exposes **one** adapter-agnostic op the authenticators call — `resolve(AuthKey, …)` — and
never names a credential type. An authenticator implements `AuthCredential` (produce an `AuthKey`)
and that's all the service needs; adding one changes nothing in the service. Authorization is a
single shared `AuthzEngine` both planes call as `decide(identity, target, request)`.

### Where each level is tested

| Level | What | Example |
| --- | --- | --- |
| **Service** (in-process) | resolve, directory-override/JIT, cache hit/invalidate, bind/revoke | `src/auth/service.rs` unit tests |
| **Adapter** (in-process) | mint → authenticate → revoke round-trip | `src/plugins/apikey.rs` |
| **`decide`** | the Enrich + authorize Actions, the plan | `authorize_allows_…`, `authorize_denies_…`, `idp_*` |
| **`execute` grid** | the served outcome across Drive×Upstream | `authorized_call_forwards_across_the_grid`, `denied_…`, `anonymous_…` |
| **management (OverHttp)** | the mint/revoke routes + engine guard | `admin_mints_a_key`, `management_authz_is_action_scoped` |
| **cassette** | an authenticated real call, frozen; a HIT still gated | `cassette_authenticated_real_call`, `cassette_hit_does_not_bypass_auth` |
| **build-negative** | a misconfig refuses to start | `idp_empty_shared_secret_refuses_to_build` |

### The map

| Piece | Spec | In the spike |
| --- | --- | --- |
| Authn / authz split · Execution Context | [auth.md](../../design/abstractions-v3/auth.md) | `src/auth/`, `src/plugins/{apikey,idp,authorize}.rs` |
| AuthService (store + cache ports) | [auth.md](../../design/abstractions-v3/auth.md#execution-context--what-a-call-resolves-to) | `src/auth/service.rs` |
| CEL over identity × target × request | [behavior.md](../../design/abstractions-v3/behavior.md) | `src/auth/authz.rs` |
| Keystone capability edge | [behavior.md](../../design/abstractions-v3/behavior.md#plugin--capability) | `core.auth-context-resolved` |
| Management plane (same engine) | [targets.md](../../design/abstractions-v3/targets.md#ingress-not-a-concept) | `src/plugins/apikey.rs` routes |

## From spike to production

| Stubbed here | Production build | Behind the seam |
| --- | --- | --- |
| in-memory directory (seeded from `[users]`) | **Postgres** `IdentityStore` (SCIM sync, the real user/team source) | the `IdentityStore` port — `resolve` doesn't change |
| in-memory context cache | **Redis** (multi-replica, with the service's precise invalidation) | the `ContextCache` port |
| HS256 shared-secret IdP backend | **JWKS / RS256**, `exp`/`aud`/`iss` validation, multiple issuers | the IdP backend trait (`shared-secret` is one kind) |
| no console | the **plugin-aware UI** (micro-frontend / schema-driven) | the plugin's API + a manifest |

**The architecture consequence.** Each is a backend behind a trait the gateway already depends on — a
directory team builds the Postgres store, a platform team the Redis cache, a security team the
JWKS backend, **in parallel**, none touching `authorize` or each other. The whole authorization
surface — the engine, the CEL, every rule, both planes — is **written once and never revisited** as
authentication methods multiply. That "authz is singular, authn is plural" payoff is the chapter's
argument for the rebuild.

## Next

A real call is rarely one actor — a human talks to an agent, which calls a tool, which spawns another
agent. Next the gateway carries the **full chain of who acted for whom** across every hop, while
authority stays anchored on the human: **[Chapter 3 — Delegation →](03-delegation.md)**.
