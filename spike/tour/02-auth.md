# Chapter 2 — Auth

← [Back to tour](README.md) · Prev: [Passthrough](01-passthrough.md)

> Chapter 1 forwarded the caller's own key, blindly. That's fine for one
> developer and unacceptable for anyone else. Chapter 2 makes the gateway **know
> who is calling** — and lets you *declare who may call, in config, validated
> before you ship it.*

## One rule to authenticate

You decide who gets in by writing one rule. A rule is a **CEL expression** that
reads the inbound request and returns an **Identity** — or `null` to turn the
caller away:

```toml
# config.toml
enable = ["auth", "relay"]

[providers.anthropic]

[plugins.auth]
mode = "any"

[[plugins.auth.rules]]
name = "api-key"
cel = '"x-api-key" in request.headers && request.headers["x-api-key"] == "sk-alice" ? {"id": "alice", "tenant": "acme", "roles": ["user"]} : null'
```

A request carrying `x-api-key: sk-alice` is now **`alice`** — id, tenant, roles,
all set by your rule. A request without it gets **401** before anything is
forwarded. That's the whole contract: **auth is a function `request → Identity`,
and you write it.**

> *(Reading a key out of a header is a **toy** — not how you'd authenticate in
> production. Its real job here is to introduce CEL, the language the gateway
> evaluates the chain in. Every later policy — routing, rate limits, budgets —
> is the same shape: a CEL rule over typed context.)*

## One rule, then two — `any` and `all`

Real gateways accept more than one credential. Add a second rule and pick how
they combine with `mode`:

- **`any`** (OR) — a caller may present *any* accepted credential. The first rule
  that authenticates wins; the rest don't run.
- **`all`** (AND) — *every* rule must authenticate (an API key **and**, say, a
  tenant header). Their roles are unioned onto one Identity; if any rule declines,
  the call is rejected.

```toml
[plugins.auth]
mode = "all"                       # require BOTH factors

[[plugins.auth.rules]]
name = "api-key"
cel = '"x-api-key" in request.headers && request.headers["x-api-key"] == "sk-alice" ? {"id": "alice", "tenant": "acme", "roles": ["user"]} : null'

[[plugins.auth.rules]]
name = "tenant"
cel = '"x-tenant" in request.headers ? {"id": "alice", "tenant": request.headers["x-tenant"], "roles": ["tenant-verified"]} : null'
```

This isn't just a config flag — it **changes the chain the gateway runs**. More
on that in Part 2; it's the heart of the chapter.

## Attach it globally, or to one provider

Auth attaches wherever you put its config — and *where* sets its **scope**:

```toml
# Global — every provider behind the gateway requires auth:
[plugins.auth]
# …rules…

# Scoped — ONLY anthropic requires auth; openai stays open:
[providers.anthropic.auth]
# …rules…

[providers.openai]
```

Under the scoped form, a credential-less call to `…/anthropic/…` is rejected
while `…/openai/…` forwards untouched — openai's chain never had an auth step at
all. **This is the attach pattern the whole system reuses:** the same knob will
let you attach a policy to a specific *Model* or *Deployment* in later chapters.

## ⭐ Still validated before you ship

Everything from [Chapter 1's differentiator](01-passthrough.md#-the-differentiator--validate-your-gateway-before-you-ship)
holds — now for auth. An auth config is just more chain, so a scenario asserts it
the same way: hand the gateway a request and check the **terminal Action** and the
**resolved chain**.

```rust
// the SAME evaluate() the HTTP server runs — no server, no network
let d = gw.evaluate(request("/v1/proxy/anthropic/v1/messages",
                            &[("x-api-key", "sk-alice")])).await;
// d.action == Forward { api.anthropic.com } ; d.chain == ["auth:api-key", "relay"]
```

So you can prove, before shipping: *the right credential forwards; the wrong one
401s; the two-factor config really requires two factors; openai really stays
open.* No other gateway lets you test an auth-policy change as the real code path.

## What you can build right now

- ✅ Authenticate callers by any rule you can express over the request — header,
  path, method — and reject everyone else with a clean 401.
- ✅ Accept multiple credentials (`any`) or require multiple factors (`all`).
- ✅ Stamp every authenticated call with an **Identity** (id, tenant, roles) the
  rest of the chain reads.
- ✅ Require auth everywhere, or only in front of specific providers.
- ✅ Gate every auth change behind the scenario suite — before production.

---

## Part 2 — Under the hood: how auth changes the chain

*Part 1 was the **what**. This part is the **how**, and the map back to the
[design docs](../../design/abstractions-v3/README.md).*

### Auth is a Stage; each rule is a Middleware

[Chapter 1's mechanism](01-passthrough.md#the-one-mechanism-a-chain-of-middlewares)
was one invariant: the gateway is a **Pipeline of Middlewares** at named
**Stages**. Auth is nothing new — it's Middlewares at the **`AuthResolve`** Stage
(which runs before `Dispatch`, where `relay` lives). One CEL rule becomes one
Middleware named `auth:<rule>`; it evaluates its expression against `ctx.request`
and emits an **Identity** into the context (read by everything downstream), or
declines. The Stage list is the contract; auth just populates the `Identity`
[Information Source](../../design/abstractions-v3/behavior.md#information-source).

Here is the Chapter-2 request, traced:

```
POST /v1/proxy/anthropic/v1/messages   (x-api-key: sk-alice)
  │
  ▼  Stage::AuthResolve   auth:api-key   CEL(request) → {id: alice, …}  → Identity set
  │                       auth-gate      Identity present → pass
  ▼  Stage::Dispatch      relay          Forward { api.anthropic.com }   ← terminal
  ▼  serve                executes the Forward
```

### The dynamic chain — the point of the chapter

Because each rule is its own Middleware and the recorded **chain** is "the
Middlewares that fired, in order," the chain is *data that depends on the request
and the mode* — [per-call composition](../../design/abstractions-v3/behavior.md#pipeline-composition-is-per-call-resolved-not-universal),
not a fixed list every call walks:

| Config | Request | Resolved chain |
| --- | --- | --- |
| 1 rule | good key | `[auth:api-key, relay]` |
| 1 rule | no key | `[auth-gate]` → **401** |
| 2 rules, `any` | key matches | `[auth:api-key, relay]` — 2nd rule dropped out |
| 2 rules, `any` | only admin token | `[auth:admin, relay]` — *different* path |
| 2 rules, `all` | both factors | `[auth:api-key, auth:tenant, relay]` |
| 2 rules, `all` | one factor | `[auth:api-key, auth:tenant]` → **401** |

Under `any`, once a rule authenticates the later rules see an Identity already
present and step aside — so the path shortens. Under `all`, every rule runs and a
decline rejects. That divergence is the **dynamic evaluation of the chain**, and
every row above is an assertion in `tests/auth.rs`.

### Is `request → Identity` general enough?

The *shape* is right; the word "request" is the thing to question. Auth is really
**`inbound facts → Identity`**. In Chapter 2 (Direct HTTP) the inbound facts *are*
the request — method, path, headers — so the CEL namespace is literally `request`,
and that's honest. The generalization is the input, not the signature: in Indirect
traffic the inbound carries its claims differently (a vendor event, an agent-API
submission), but the function still maps *whatever arrived* to an Identity. We keep
`request` as the Chapter-2 instance and don't over-build the rest — the Identity it
produces (two chains, scope, roles) is already the full
[auth model](../../design/abstractions-v3/auth.md); the toy only fills the
single-principal case.

### Per-provider attach = build-time route scoping

Attaching a plugin to *one* provider needed one small foundation addition:
[`Middleware::applies_to_route`](../../design/abstractions-v3/behavior.md#layer--capability),
the middleware-grained twin of the existing `Layer::applies_to_route`. The
composer consults it when it assembles each route's chain, so a provider-scoped
auth rule is simply **absent** from other providers' chains.

Why *build time* and not a runtime drop? Composition refinement (the mechanism
that, e.g., drops rate-limit for a super-admin) runs **after** `AuthResolve` — too
late to keep an auth Middleware from running. So route scoping has to be decided
when the chain is built, not refined afterward. This is the same attach point
Models and Deployments will reuse — first-class, generic, and (the guard test
confirms) it names no plugin, so the frozen core stays frozen.

### Where roles go next

The Identity an auth rule produces carries **roles**, and roles are exactly what
operator policy keys on to *reshape the chain* — `[[refine]]` can drop a downstream
plugin for a given role (a super-admin bypassing rate-limit). Chapter 2 has no
downstream gate to drop yet, so that thread picks up when one arrives — but the
roles are already real, set by your CEL.

### The map — where each piece is specified

| Piece | Spec | In the spike |
| --- | --- | --- |
| Identity (two chains, scope, roles) | [auth.md](../../design/abstractions-v3/auth.md) | `domain/auth.rs` |
| AuthResolve Stage · per-call composition | [behavior.md](../../design/abstractions-v3/behavior.md) | `layers/auth.rs`, `core/runtime/` |
| Per-provider attach (route-scoped middleware) | [behavior.md → Layer/Capability](../../design/abstractions-v3/behavior.md#layer--capability) | `core/runtime/{middleware,composer}.rs` |
| Every decision is replayable to its source | [behavior.md → Action](../../design/abstractions-v3/behavior.md#action) | `DelegationSource` on each auth Action |

## What's missing — and what's next

The caller is now authenticated, but the gateway still forwards the **caller's own
upstream key**. The next step is to stop that for good: have the gateway **hold the
upstream credential** itself, so the caller authenticates to *us* and never sees the
provider's key. That's **credentials** — and it's where the auth Identity you just
built starts doing real work.
