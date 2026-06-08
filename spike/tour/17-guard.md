# Chapter 17 — Guard

[← Tour home](README.md) · Prev: [Rate-limit](15-ratelimit.md) · Next: [Tags](18-tags.md) · **Tests:** [`tests/chapter_17_guard.rs`](../tests/chapter_17_guard.rs)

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

**① Within the cap → forwarded** (the guard is silent) · **② over the cap → 413 at the door** (no
auth, no routing, no dial):

```yaml
request: { method: POST, path: /v1/proxy/openai/v1/chat/completions, body: '<a body over 50 bytes…>' }
expect:  { reject: 413 }
```

Both are real tests in [`tests/chapter_17_guard.rs`](../tests/chapter_17_guard.rs)
(`a_request_within_the_cap_is_forwarded`, `an_oversized_request_is_rejected_413`).

```mermaid
flowchart LR
  req["request"] --> g["guard @ INGRESS<br/>body.len() > max_body_bytes?"]
  g -- "no" --> chain["auth · routing · dispatch …"]
  g -- "yes" --> rej["Reject 413 (nothing else runs)"]
```

> **⭐ Feature — reject before any work.** A blocked request never reaches auth, routing, or the
> upstream — the cheapest possible rejection, and one config line.

### What you can build right now

✅ Body-size cap → 413 before dispatch · ✅ within-cap requests forward untouched · ✅ a build that
refuses an unbounded guard (content-required config).

---

## Part 2 — under the hood

`guard` (in `src/plugins/guard.rs`) is `Surface::Action` at `INGRESS` — the same shape `mcp` uses to
400 a malformed tool call: read `ctx.request.body` length, proceed if within the cap, else
`Reject 413`. Content-required config (an unbounded "guard" is a footgun); the fingerprint includes
the cap so a hot-reload that changes it rebuilds.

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
