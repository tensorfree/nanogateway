# Control plane — uniform auth + an admin console (plan + effort)

> Two connected ideas: **(A)** the gateway's own management API is authed by the
> gateway's *own* auth — the **same** authenticate → authorize mechanism as proxy
> traffic, just over a different target shape; and **(B)** an **admin console** (a
> website) that logs in via the IdP and drives that API to create workspaces, add
> users, mint keys. Part A is built; Parts B/C are a plan + work estimate.
> Companion to `AUTH-SERVICE-PLAN.md`.

---

## The vision in one line

**One pipeline, two planes.** Every request — proxy *or* management — resolves to an
[Execution Context](../design/abstractions-v3/auth.md#execution-context--what-a-call-resolves-to)
(authentication) and is judged against a **target** (authorization), then acted on.
The planes differ only in the *target shape* and the *handler*:

| | authenticate | authorize target | handler |
|---|---|---|---|
| **Data plane** (proxy) | credential → ExecutionContext | `Llm { provider, model }` | relay upstream |
| **Control plane** (management) | credential → ExecutionContext | `Management { resource, action }` | the management route |

Today the data plane does this (the `authorize` plugin); the control plane uses a
bespoke `admin_guard` (resolve + hard-coded `roles.contains("admin")`). **Part A makes
them one mechanism.**

---

## Part A — uniform authorization across both planes ✅ DONE

**Shipped.** The shared **`AuthzEngine`** (`src/auth/authz.rs`) is built by the
composition root from top-level `[authz]` and inserted as a service. The data-plane
`authorize` middleware and the api-key management guard both hold it and call
`decide(identity, target, request)` — `Llm` target for proxy, `Management { resource,
action }` for admin routes. `admin_guard`'s hard-coded role check is **gone**; the
admin gate is an `[[authz.rules]] resource = "api-key"` rule. Defaults differ by plane
(Llm public, Management deny). Tier-1 engine tests + gateway tests (incl. action-scoped
management authz + default-deny) all green. The rest of this section is the original
design, kept for reference.

### The problem with today's split (historical)

- `authorize` (data plane) evaluates **CEL over `(identity, target, request)`**, where
  `target = (provider, model)` — read from `ctx.upstream`/`ctx.model` (authorize.rs:136).
  It's a chain **middleware**.
- `admin_guard` (control plane) is a tower layer that resolves the credential and
  inline-checks `roles.contains("admin")` (apikey.rs:125-138). **Different code, weaker
  expressiveness** (no CEL, no per-action rules, can't say "only the `platform` team may
  create workspaces in tenant X").

Two authorization implementations is exactly the duplication this architecture fights.

### The design: a shared `AuthzEngine` + a generalized target

1. **Generalize the target.** Add a `Management { resource, action }` shape alongside
   the data-plane `Llm { provider, model }` (the `Target` enum in `domain/targets.rs`
   already has `Llm`/`McpTool` — this is one more variant). `resource` ∈
   {`workspace`, `user`, `api-key`, `policy`, …}; `action` ∈ {`create`, `delete`,
   `list`, `read`, …}.

2. **Extract the decision into a shared `AuthzEngine`** — the compiled rule set with one
   method:
   ```
   fn decide(&self, exec: &ExecutionContext, target: &Target, request: &RequestFacts) -> Decision
   ```
   It evaluates the configured CEL rules (now able to match either target kind) and
   returns allow / deny(403) / unauthenticated(401). It's a **shared service** (in the
   `Services` registry, like `AuthService`).

3. **Both planes wrap the one engine:**
   - The data-plane `authorize` **middleware** builds an `Llm` target from `ctx` and calls
     `engine.decide(...)` — its current logic, refactored to delegate.
   - The control-plane **guard** (replacing `admin_guard`) authenticates via `AuthService`,
     builds a `Management` target from the matched route (e.g. `POST /keys` →
     `Management { resource: api-key, action: create }`), and calls the same
     `engine.decide(...)`. **No bespoke role check** — it's CEL rules now.

4. **CEL grows a `target.kind`.** Rules can target either plane:
   ```toml
   # data plane (today)
   [[plugins.authorize.rules]]
   provider = "anthropic"
   model    = "claude-opus-4-8"
   cel      = '"prod" in identity.memberships'

   # control plane (new) — only admins may mint keys; only platform may create workspaces
   [[plugins.authorize.rules]]
   resource = "api-key"
   action   = "create"
   cel      = '"admin" in identity.roles'

   [[plugins.authorize.rules]]
   resource = "workspace"
   action   = "create"
   cel      = '"platform" in identity.memberships'
   ```

### What this buys

- **One authorization mechanism, audited once.** The same "every decision traces to the
  policy that authorized it" story covers admin actions too.
- **Admin policy becomes as expressive as data policy** — CEL over the full Execution
  Context, per resource+action, instead of a single hard-coded `admin` role.
- **`admin_guard` deleted.** The bespoke check is gone; management routes are guarded by
  rules, like everything else.

### Effort: **M** (~2–4 days)

- `Target::Management` variant + `RequestFacts` carrier: small.
- `AuthzEngine` extraction (move authorize's rule-compile + CEL eval into a shared service;
  the middleware becomes a thin caller): moderate — careful refactor, but the CEL/rule code
  already exists.
- The management guard calling the engine; route → target mapping: small.
- Tests: data-plane rules unchanged (regression), new control-plane rule tests (mint gated
  by CEL, workspace-create gated by membership). Tier-1 engine tests off-gateway.
- Frozen core: `Target` is a domain type (not core runtime); the engine + guards live in
  `plugins/` + `auth/`. No core unfreeze.

---

## Part B — the management API surface (what the console drives)

The console needs CRUD over the directory. Today only `apikey` mint/revoke exists. Add the
**service's own management routes** (`AUTH-SERVICE-PLAN.md` slice 4), each a thin wrapper
over `AuthService` ops, guarded by Part A:

| Surface | Routes (under `/api/v1/auth/…`) | Service op |
|---|---|---|
| Users | `POST /users`, `GET /users`, `GET /users/{id}`, `POST /users/{id}/deactivate` | create / list / get / deactivate identity |
| Memberships | `PUT /users/{id}/memberships`, `DELETE …` | set / remove Workspace nodes (authoritative WHAT) |
| Workspaces | `POST /workspaces`, `GET /workspaces` | create / list directory nodes |
| API keys | (exists) `POST /plugins/apikey/keys`, `DELETE …` | mint / revoke |
| Policies *(opt)* | `GET /policies`, `POST /policies` | read/author authorize rules |

- **Store grows write methods** (`create_identity`, `set_memberships`, `create_workspace`,
  `deactivate`). Still behind the `IdentityStore` port; in-memory impl for tests, Postgres
  later. (Possibly a separate `DirectoryAdmin` port to keep the read port lean.)
- **Every write invalidates the cache** for affected credentials (the service owns it).
- **Tested at every level**: Tier-1 service ops in-process; thin route tests + the Part-A
  authorization on each.

### Effort: **M–L** (~4–7 days)

Mechanical once the mint/revoke pattern is set, but it's a lot of endpoints + store methods
+ tests. Scope to what the console needs first (users, memberships, workspaces).

---

## Part C — the admin console (website)

> **Status: DEFERRED — not implementing now.** The console is a *UX layer* over the
> management API; it adds no capability the gateway doesn't already expose. Everything
> it would do is exercisable today **without any frontend** (see below). Captured here
> as a design so it's ready when a UI is actually wanted.

### The console is optional — everything is showcaseable without it

The gateway's features live in config + the API, not the UI. Without writing a line of
frontend you can already:

- **Test at every level** — Tier-1 unit tests (`src/auth/`, off-gateway), decision tests
  (`decide`), the execute grid (`execute(InProcess|OverHttp, Mock|LocalHttp)`), and the
  management routes over real HTTP (`control_call`). Both planes, every behavior.
- **Run it locally** — `cargo run` boots the real server from `config.toml`; then `curl`
  exercises everything:
  - *proxy plane*: `POST /v1/proxy/anthropic/v1/messages` with `x-api-key` → authenticate
    → authorize → forward (or 401/403).
  - *control plane*: `POST /api/v1/plugins/apikey/keys` (mint), `DELETE …/keys/{id}`
    (revoke) — guarded by the same `[authz]` rules.
  - *policy / directory*: edit `[users]` and `[[authz.rules]]` in config and watch the
    decisions change (hot-reload).
- **Demo the differentiator** — define a user population + policies in config and *prove*
  them with the scenario suite before shipping. That's the whole "validate before you
  ship" story, no UI required.

So the console is the *last* thing to build, not a prerequisite: it just puts a face on
the API that config + curl + scenarios already drive. The plan below is for when that
face is wanted.

A web app where an admin logs in via the IdP and manages the directory. Two halves:

### C1 — IdP login flow (backend) — the `idp` adapter's own management routes

The OIDC **authorization-code** flow, contributed by the `idp` plugin as *its* management
routes (symmetric with `apikey` contributing mint routes — the same `PluginParts.routes`
mechanism):
- `GET /api/v1/plugins/idp/login` → redirect to the IdP's authorize endpoint (PKCE).
- `GET /api/v1/plugins/idp/callback` → exchange the code for tokens, resolve/JIT the
  Execution Context (the existing `resolve(…, Some(asserted))` path), mint a **session**
  (a cookie or a short-lived gateway token) for the console.
- Session → the console calls the management API as that admin; Part A authorizes each call.

This is real OIDC (not the HS256 test backend) — needs the `jwks`/RS256 IdP backend
(`openidconnect`/`oauth2` crates) and session handling. It's the first production-grade IdP
integration.

### C2 — the frontend, **assembled from the active plugins**

The load-bearing requirement (and the hard part): **the console surface must equal the
active plugin set.** Run IdP-only (no `apikey` plugin) → there is **no API-keys panel**,
automatically. Don't run `authz` → no Policies panel. A monolithic SPA that hard-codes
screens can't do this without conditionals that drift; the console must be **composed
from what each plugin contributes** — the frontend analog of "plugins contribute routes."

So a plugin contributes **its own UI**, the same way it contributes middlewares,
effectors, and routes. Three ways to realize that, cheapest first:

**Option 1 — server-rendered fragments + HTMX (the "cute" version, recommended).**
A plugin's UI is just **more of its own routes**, serving HTML. It already owns
`/api/v1/plugins/<name>/**` (JSON) — it now also serves `GET /console/plugins/<name>`
(its panel as HTML) and registers a **nav entry**. The console **host** is a tiny shell:
check the session (C1), render a layout (logged-in admin + logout), build the sidebar
**from the active plugins' nav entries**, and load the selected plugin's HTML panel
(HTMX `hx-get` into the content area). Forms POST (HTMX) to the plugin's JSON routes,
which Part A authorizes. *No JS build, no framework, one binary; templating via `maud`/
`askama`, HTMX from a CDN.* Plugin-contributed UI = HTML route + nav entry — reusing the
exact `PluginParts.routes` mechanism. The "not running apikey → no apikey UI" property
is **free**: the nav is built from `built` plugins.
  - `PluginParts` gains a small `console: Vec<ConsolePanel>` (`{ title, href }`); the host
    collects them like it collects `routes`/`effectors`.

**Option 2 — schema-driven UI (more principled, more work).** A plugin contributes a
**UI manifest** (this resource has these fields, these actions) instead of HTML; a generic
renderer draws forms/tables. Plugins ship no HTML/JS; the host renders everything. Elegant
and keeps UI tech in one place, but you build the manifest format + the generic renderer
first. Worth it once there are many plugins with similar CRUD shapes.

**Option 3 — micro-frontends (full product).** Each plugin ships a JS bundle the host
loads at runtime (ESM / module federation). Maximum flexibility (rich custom UIs), but a
real frontend build, versioning, and bundle-loading machinery. Overkill until the console
is a product in its own right.

Recommendation: **Option 1 for the cute version** — it sidesteps the hard micro-frontend
problem entirely (UI stays server-side and per-plugin), gives the active-plugin-set =
console-surface property for free, and keeps the gateway one binary. Evolve to Option 2
when CRUD repetition justifies a generic renderer; Option 3 only if rich custom UIs demand it.

### Effort — the **cute** version (Option 1)

| Piece | What | Size | Range |
|---|---|---|---|
| C1 login | OIDC code flow + session (start with a **dev login** against the HS256 backend; real JWKS later) | **S–M** | 2–4 days |
| Console host | session check, layout, sidebar built from plugin nav, HTMX content swap | **S–M** | 2–3 days |
| Plugin UI seam | `PluginParts.console` (nav + HTML routes); host collects + mounts | **S** | 1–2 days |
| Plugin panels | `apikey` (list / mint→show-once / revoke), `authz` (view rules), `users` (list / add) — HTML + HTMX over the Part-B API | **S–M** | 3–5 days |

**Cute console total: ~1.5–2 weeks** (server-rendered, plugin-assembled, dev login, a few
panels). A polished one (real OIDC, workspace tree UI, audit view, styling) adds ~1–2 weeks.
A **non-UI proof** (login flow + management API via curl) is ~2–3 days and proves the loop
without any frontend.

Caveat: the cute version is server-rendered HTML — fine for an admin console, not a rich
SPA. If the console later needs heavy client interactivity, that's the Option-2/3 jump, and
the plugin seam (`console` contribution) is what lets you swap the rendering strategy without
touching the plugins.

---

## Effort summary

| Part | Scope | Size | Rough range |
|---|---|---|---|
| **A** | Uniform authz: shared `AuthzEngine`, `Management` target, kill `admin_guard` | **M** | ✅ done |
| **B** | Management API: users / memberships / workspaces CRUD | **M–L** | 4–7 days |
| **C1** | OIDC login + session (start dev-login, real JWKS later) | **S–M** | 2–4 days |
| **C2 (cute)** | Console: server-rendered + HTMX, **assembled from active plugins** (host + plugin-UI seam + a few panels) | **M–L** | ~1.5–2 wks |
| **C2 (polished)** | + real OIDC, workspace tree UI, audit, styling | **L** | +1–2 wks |

**Cute end-to-end** (Part A ✅ + B-minimal + C1 dev-login + the cute plugin-assembled
console): ~**2–3 weeks**. **A polished, usable console**: ~**4–6 weeks** all in. A **non-UI
proof** (login + management API via curl): ~2–3 days.

These are spike-quality estimates (in-memory backends, hermetic IdP where possible), not
hardened-production figures (Postgres, real IdP tenants, RBAC depth, audit, multi-tenant UI
all push it further).

---

## Recommended sequencing

1. **Part A first** — it's the architecturally important unlock, smallest, and makes every
   later management route correctly guarded *by construction*. High value / low cost.
2. **Part B incrementally** — add the endpoints the console's first screens need (users,
   memberships, workspaces), each guarded by Part A.
3. **C1 (OIDC login)** — unblocks a real admin identity; reuses the `idp` adapter + the
   `PluginParts.routes` mechanism.
4. **C2 minimal proof** — login + list + mint, to prove the loop; then grow the console.

Each step keeps the suite green and the frozen core frozen (all of A/B/C1 live in
`plugins/` + `auth/` + `server.rs`).

## Open questions

- **Session model for the console** — cookie vs gateway-minted token (a gateway "virtual
  key" for the admin session)? The latter reuses the api-key path.
- **Policy authoring via API** — do authorize rules become directory data (editable in the
  console) or stay config-file only? Editable rules = a bigger control-plane concept (rules
  as a stored, versioned resource).
- **Where the frontend lives** — served by the gateway (a static bundle under `/console`) or
  a separate deploy? Separate is cleaner; gateway-served is one-binary convenient.
- **Multi-tenant console** — one admin console across tenants, or per-tenant? Affects the
  authz rules and the UI scoping.
