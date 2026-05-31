# Chapter 2 — Auth

← [Back to tour](README.md) · Prev: [Passthrough](01-passthrough.md)

> Chapter 1 forwarded the caller's own key, blindly. Fine for one developer,
> unacceptable for anyone else. Chapter 2 makes the gateway **know who is
> calling** — and lets you *declare who may call, in config, and prove it before
> you ship.*

## Declare who may call — one rule

You decide who gets in by writing a rule. A rule is a **CEL** expression that
reads the inbound request and returns an **Identity** — or `null` to turn the
caller away:

```toml
# scenarios/chapter-2/single.toml — no `enable`: the [plugins.auth] block turns
# auth on (resolve + relay are the automatic floor).
[providers.anthropic]

[plugins.auth]
mode = "any"

[[plugins.auth.rules]]
name = "api-key"
cel = '''
"x-api-key" in request.headers && request.headers["x-api-key"] == "sk-alice"
  ? {"id": "alice", "tenant": "acme", "roles": ["user"]}
  : null
'''
```

A request carrying `x-api-key: sk-alice` is now **`alice`** — id, tenant, roles,
all set by your rule, and readable by every plugin downstream. A request without
it gets **401** before anything is forwarded. That's the whole contract:

> **Auth is a function `request → Identity`, and you write it — in CEL.**

*(Reading a key out of a header is a **toy**, not production auth. Its real job is
to introduce CEL, the language the gateway evaluates the chain in. Every later
policy — routing, limits, budgets — is the same shape: a CEL rule over typed
context.)*

## One rule, then two — `any` and `all`

Real gateways accept more than one credential. Add a rule and pick how they
combine with `mode`:

- **`any`** (OR) — present *any* accepted credential. The first rule that
  authenticates wins; the rest don't run.
- **`all`** (AND) — *every* rule must authenticate (an API key **and**, say, a
  tenant header); their roles are unioned onto one Identity. A declining rule
  rejects the call.

```toml
# scenarios/chapter-2/all.toml — two factors, both required
[plugins.auth]
mode = "all"

[[plugins.auth.rules]]
name = "api-key"
cel = '''"x-api-key" in request.headers && request.headers["x-api-key"] == "sk-alice"
  ? {"id": "alice", "tenant": "acme", "roles": ["user"]} : null'''

[[plugins.auth.rules]]
name = "tenant"
cel = '''"x-tenant" in request.headers
  ? {"id": "alice", "tenant": request.headers["x-tenant"], "roles": ["tenant-verified"]} : null'''
```

This isn't just a flag — it **changes the chain the gateway runs**. That's the
heart of the chapter; Part 2 shows it.

## Attach it globally — or to one provider

Auth attaches wherever you put its config, and *where the table sits* sets its
**reach**:

```toml
# Global — applies to every provider:
[plugins.auth]

# Scoped — applies to anthropic's routes ONLY (openai stays open):
[providers.anthropic.plugins.auth]
```

Those are the **same plugin, the same config shape** — the second is just nested
under a provider. Under the scoped form, a credential-less call to `…/anthropic/…`
is rejected while `…/openai/…` forwards untouched: openai's chain never had an
auth step at all.

The mount carries a **generic `plugins` map** — it names no plugin. So the day you
attach a *rate limiter* to one provider it's the identical move (`[providers.x
.plugins.rate-limit]`), and **Models and Deployments will take the same
`.plugins.<name>` sub-table** in later chapters. One attach mechanism, everywhere.

## ⭐ Prove it before you ship

[Chapter 1's differentiator](01-passthrough.md#-the-differentiator--validate-your-gateway-before-you-ship)
holds — now for auth. An auth config is just more chain, so a scenario asserts it
the same way: hand the gateway a request, check the **terminal Action** *and* the
**resolved chain**. These are real files, run by the **same harness as Chapter 1**:

```yaml
# scenarios/chapter-2/any.yaml  (run against any.toml)
- name: admin token matches → a DIFFERENT chain
  request:
    method: POST
    path: /v1/proxy/anthropic/v1/messages
    headers: { x-admin-token: root }
  expect:
    forward: { host: api.anthropic.com, path: /v1/messages }
    chain: ["resolve", "auth:admin", "relay"]   # api-key declined silently; admin authenticated
```

`tests/chapter_2.rs` builds the gateway from each `.toml` and runs its `.yaml` in
both lenses — **Internal** (the decision + the chain, no server) and **External**
(`serve` through a recording forwarder; the 401 dials nothing, the forward dials
once). So you can prove, before shipping: *the right credential forwards, the
wrong one 401s, two-factor really needs two factors, openai really stays open.*
**No other gateway lets you test an auth-policy change as the real code path.**

## What you can build right now

- ✅ Authenticate callers by any rule you can express over the request — header,
  path, method — and reject everyone else with a clean 401.
- ✅ Accept multiple credentials (`any`) or require multiple factors (`all`).
- ✅ Stamp every authenticated call with an **Identity** (id, tenant, roles) the
  rest of the chain reads.
- ✅ Require auth everywhere, or only in front of specific providers — the same
  knob you'll later point at a Model or Deployment.
- ✅ Gate every auth change behind the scenario suite — before production.

---

## Part 2 — Under the hood: how auth changes the chain

*Part 1 was the **what**. This is the **how**, mapped back to the
[design docs](../../design/abstractions-v3/README.md).*

### Auth is a Stage; each rule is a Middleware

[Chapter 1's mechanism](01-passthrough.md#the-one-mechanism-a-chain-of-middlewares)
was one invariant: the gateway is a **Pipeline of Middlewares** at named
**Stages**. Auth is nothing new — Middlewares at the **`AuthResolve`** Stage
(which runs before `Dispatch`, where `relay` lives). One CEL rule becomes one
Middleware `auth:<rule>`; it evaluates its expression against `ctx.request` and
emits an **Identity** into the context (the [Information Source](../../design/abstractions-v3/behavior.md#information-source)
everything downstream reads), or declines. A trailing `auth-gate` rejects 401 when
nothing authenticated.

```
POST /v1/proxy/anthropic/v1/messages   (x-api-key: sk-alice)
  │
  ▼  Stage::AuthResolve   auth:api-key   CEL(request) → {id: alice, …}  → Identity set
  │                       auth-gate      Identity present → pass
  ▼  Stage::Dispatch      relay          Forward { api.anthropic.com }   ← terminal
  ▼  serve                executes the Forward
```

### The dynamic chain — the point of the chapter

Each rule is its own Middleware, and the recorded **chain** is "the Middlewares
that fired, in order." So the chain is *data that depends on the request and the
mode* — [per-call composition](../../design/abstractions-v3/behavior.md#pipeline-composition-is-per-call-resolved-not-universal),
not a fixed list every call walks:

Every chain begins with the ingress `resolve` (omitted below to keep the focus on
auth) and, on success, ends with `relay`:

| Config | Request | Resolved chain (after `resolve`) |
| --- | --- | --- |
| 1 rule | good key | `[auth:api-key, relay]` |
| 1 rule | no key | `[auth-gate]` → **401** |
| 2 rules, `any` | key matches | `[auth:api-key, relay]` — 2nd rule dropped out |
| 2 rules, `any` | only admin token | `[auth:admin, relay]` — *different* path |
| 2 rules, `all` | both factors | `[auth:api-key, auth:tenant, relay]` |
| 2 rules, `all` | one factor | `[auth:api-key, auth:tenant]` → **401** |

Under `any`, once a rule authenticates the later rules see an Identity already set
and step aside — the path shortens. Under `all`, every rule runs and a decline
rejects. That divergence is the **dynamic evaluation of the chain**, and every row
is a scenario in `scenarios/chapter-2/`.

### Is `request → Identity` general enough?

The *shape* is right; the word "request" is what to question. Auth is really
**`inbound facts → Identity`**. In Chapter 2 (Direct HTTP) the inbound facts *are*
the request — method, path, headers — so the CEL namespace is literally `request`,
and that's honest. The generalization is the *input*, not the signature: under
Indirect traffic the inbound carries its claims differently (a vendor event, an
agent-API submission), but the function still maps *whatever arrived* to an
Identity. We keep `request` as the Chapter-2 instance and don't over-build; the
Identity it produces is already the full [two-chain auth model](../../design/abstractions-v3/auth.md)
— the toy only fills the single-principal case.

### Per-provider attach = a generic plugin map, scoped at build time

Attaching a plugin to *one* provider rests on two pieces, both deliberately
generic:

1. **The config is an opaque per-mount `plugins` map** — `[providers.<name>.plugins
   .<plugin>]`, the same shape as the top-level `[plugins.<plugin>]`. The mount
   names no plugin, so attaching a new plugin per-provider never edits a shared
   struct (the god-struct the [plugin architecture](../../design/abstractions-v3/whats-narrow.md)
   exists to avoid).
2. **[`Middleware::applies_to_route`](../../design/abstractions-v3/behavior.md#layer--capability)** —
   the middleware-grained twin of `Layer::applies_to_route`. The Composer consults
   it while assembling each route's chain, so a provider-scoped rule is simply
   *absent* from other providers' chains.

Why *build time* and not a runtime drop? Composition refinement (the mechanism that
drops, say, rate-limit for a super-admin) runs **after** `AuthResolve` — too late
to keep an auth Middleware from running. So route scoping is decided when the chain
is built. The guard test confirms the addition names no plugin, so the **frozen
core stays frozen**. This is the one attach point Models and Deployments reuse.

### Where roles go next

The Identity an auth rule produces carries **roles**, and roles are exactly what
operator policy keys on to *reshape the chain* — a `[[refine]]` rule can drop a
downstream plugin for a given role (a super-admin bypassing rate-limit). Chapter 2
has no downstream gate to drop yet, so that thread picks up when one arrives — but
the roles are already real, set by your CEL.

### The map — where each piece is specified

| Piece | Spec | In the spike |
| --- | --- | --- |
| Identity (two chains, scope, roles) | [auth.md](../../design/abstractions-v3/auth.md) | `domain/auth.rs` |
| AuthResolve Stage · per-call composition | [behavior.md](../../design/abstractions-v3/behavior.md) | `layers/auth.rs`, `core/runtime/` |
| Per-provider attach (route-scoped middleware) | [behavior.md → Layer/Capability](../../design/abstractions-v3/behavior.md#layer--capability) | `core/runtime/{middleware,composer}.rs`, `providers/mod.rs` |
| Every decision is replayable to its source | [behavior.md → Action](../../design/abstractions-v3/behavior.md#action) | `DelegationSource` on each auth Action |

## What's missing — and what's next

The caller is now authenticated, but the gateway still forwards the **caller's own
upstream key**. The next step is to stop that for good: have the gateway **hold the
upstream credential** itself, so the caller authenticates to *us* and never sees the
provider's key. That's **credentials** — where the Identity you just built starts
doing real work.
