# Chapter 17 — Guard

[← Tour home](README.md) · Prev: [Refine](16-refine.md) · Next: [Tags](18-tags.md) · **Tests:** [`tests/chapter_17_guard.rs`](../tests/chapter_17_guard.rs)

> A pre-dispatch protection in the spirit of the early chapters — the `timeout` sibling: a limit the
> operator configures, enforced by an ordinary middleware, **at the door**.

## Intro

**What we look at.** Rejecting a request that violates a configured limit *before* it's
authenticated, routed, or dialed — first cut: a body-size cap → **413**.

**Concept:** a guard is *policy* (which limit, which routes) the operator owns, enforced by an
`INGRESS` `Surface::Action` middleware — not a hardcoded core check.

**Why it matters (architecture + product).** **Product:** basic DoS/abuse protection. Architecturally
it's the proof that "reject at the door" is just another plugin — more guards (header count,
content-type) are config knobs, never engine edits.

---

## Part 1 — what it does

### Start from the scenarios (this is the product)

```toml
[providers.openai]
[plugins.guard]
max_body_bytes = 50
```

**① Within the cap → forwarded** (silent) · **② over the cap → 413 at the door** (no auth, no
routing, no dial):

```yaml
request: { method: POST, path: /v1/proxy/openai/v1/chat/completions, body: '<a body over 50 bytes…>' }
expect:  { reject: 413 }
```

**③ A `truncate` action proceeds instead of rejecting**, and **④ a CEL rule scopes the guard** —
to the *resolved provider*, the honest way (see "Why after routing?" below):

```toml
[[plugins.guard.rules]]
cel            = 'target.provider == "openai"'   # scope: the RESOLVED OpenAI upstream
max_body_bytes = 4096
action         = "truncate"     # cut the body to the cap and forward (default is "reject" → 413)
```

> **Not** `request.path.startsWith("/v1/proxy/openai")` — that matches a URL *prefix* (the route
> address), which a `/v1/proxy/openai-decoy/…` lookalike defeats and which silently misses
> non-path addressing. `target.provider` is the provider *identity*. The `request.*` vocabulary is
> still there for genuine request-shape rules (a raw body cap needs nothing else).

All real tests in [`tests/chapter_17_guard.rs`](../tests/chapter_17_guard.rs)
(`a_request_within_the_cap_is_forwarded`, `an_oversized_request_is_rejected_413`,
`a_truncate_rule_proceeds_instead_of_rejecting`, `a_cel_scoped_rule_only_guards_matching_requests`,
`a_provider_scoped_rule_guards_by_resolved_target`).

```mermaid
flowchart LR
  req["request"] --> g["guard @ INGRESS<br/>for each rule: CEL(request) matches? & body > cap?"]
  g -- "no rule trips" --> chain["auth · routing · dispatch …"]
  g -- "reject rule" --> rej["Reject 413 (nothing else runs)"]
  g -- "truncate rule" --> trunc["RewriteRequest: body cut to cap → forward"]
```

> **⭐ Feature — reject *or* truncate, at the door, scoped by CEL.** A blocked request never reaches
> auth, routing, or the upstream — the cheapest rejection — and `truncate` lets you clamp oversized
> input and proceed, all selected per-request by CEL over `request.path`/`method`/`body_bytes`.

### What you can build right now

✅ Body-size cap → 413 before dispatch · ✅ `truncate` action (clamp + forward) · ✅ CEL-scoped
rules over the request · ✅ within-cap requests forward untouched · ✅ a build that refuses an
unbounded guard (content-required config) and a bad CEL predicate (fails at boot).

---

## Part 2 — under the hood

`guard` (in `src/plugins/guard.rs`) is `Surface::Action` at `INGRESS` — the same shape `mcp` uses to
400 a malformed tool call: read `ctx.request.body` length, proceed if within the cap, else
`Reject 413`. Content-required config (an unbounded "guard" is a footgun); the fingerprint includes
the cap so a hot-reload that changes it rebuilds.

### Why "after routing"? (and why that's still "at the door")

The instinct is "reject *before* routing — cheapest possible." But look at the stage axis: `resolve`
(routing) **already runs at `INGRESS`**, and it's a pure in-memory route-table lookup — nothing
expensive happens before it. The work you actually want to skip for a doomed request is **auth +
dispatch** (`AUTH_RESOLVE` = 100, `EFFECT` = 800), not routing (0).

So guard declares `requires(UPSTREAM_RESOLVED)`. The Composer's Capability DAG orders it **after
`resolve`** while it stays at `INGRESS` — ahead of auth, credentials, and dispatch. That gives a
guard rule **both** vocabularies at zero cost:

| Vocabulary | When | Use |
| --- | --- | --- |
| `request.{path, method, body_bytes}` | always | raw DoS / body-size caps |
| `target.{provider, model}` | after `resolve` | honest provider/model-scoped caps |

The truly pre-everything backstop — a **32 MiB hard cap** on the buffered request body — lives even
earlier, at the server ingress (`to_domain`), not in this plugin: an over-cap body is a clean `413`
before any plugin runs, so a corrupt/truncated body is never forwarded as if the client sent it.

| Piece | In the spike |
| --- | --- |
| Pre-dispatch body-size guard → 413 | `src/plugins/guard.rs` |

## From spike to production

| Stubbed / open | Production build | Behind the seam |
| --- | --- | --- |
| body-size only | more guard rules — max header count, required `content-type`, max URL length, max tools | config knobs over the inbound request the plugin already reads |
| static cap | per-route / per-tenant caps (CEL, like `timeout`) | the rule shape |

**The architecture consequence.** "Reject at the door" is one `INGRESS` middleware; every additional
guard rule is a config knob, not an engine change — the early-chapter additivity, applied to
protection. A security team adds DoS rules without touching the core.

## Next

The attribution sibling — carry client-supplied cost labels on the open seam:
**[Chapter 18 — Tags →](18-tags.md)**.
