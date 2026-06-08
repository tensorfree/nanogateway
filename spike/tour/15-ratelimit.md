# Chapter 15 — Rate-limit

[← Tour home](README.md) · Prev: [Audit](14-audit.md) · Next: [Guard](17-guard.md) · **Tests:** [`tests/chapter_15_ratelimit.rs`](../tests/chapter_15_ratelimit.rs)

> The acid test `tool-governance.md` named: *"if an LLM rate-limit middleware can't be used on an MCP
> tool call without modification, transport and domain are still conflated."* Chapter 13 proved
> **authorization** is shared; this proves a second, independent concern — **rate limiting** — is too,
> behaviorally.

## Intro

**What we look at.** A per-scope call budget enforced **before dispatch** — by the *same* middleware,
the *same* way, for an LLM provider and an MCP tool server.

**Concepts introduced:**
- A **uniform governance field** (`ctx.upstream`) every traffic shape resolves — read with **no branch**.
- **`execute_sequence`** — the multi-call test driver for state that accumulates across requests.

**Why it matters (architecture + product).** This is the Chapter-13 claim *behaviorally proven for a
second concern*: governance is generic over traffic shape. **Product:** one rate-limit policy across
LLM and tool traffic. The core gains nothing — one plugin file, guards green.

---

## Part 1 — what it does

### Start from the scenarios (this is the product)

**① The falsification proof — one limiter, both shapes.** `limit = 2`: three OpenAI calls (3rd →
429), then three GitHub *tool* calls (fresh per-scope counter, 3rd → 429 **by the same middleware**).
Per-scope independence and the shared mechanism, in one sequence:

```toml
[providers.openai]
[providers.github]
[plugins.mcp]
[plugins.ratelimit]
limit = 2
```

```yaml
steps:
  - request: { … openai … }      # 1,2 allowed → forward
    expect: { forward: { host: api.openai.com, path: /v1/chat/completions } }
  - request: { … openai … }      # 3rd → 429, never dialed
    expect: { reject: 429 }
  - request: { … github tool … } # fresh per-scope counter → forward
    expect: { forward: { host: mcp.github.local, path: /mcp } }
  - request: { … github tool … } # 3rd → 429, by the SAME middleware
    expect: { reject: 429 }
```

**② Per-scope independence** — `limit = 1`: a provider's 2nd call is 429; a *different* provider has
its own budget (`the_limit_is_enforced_per_scope`). The counter is per-scope, not global.

Both are real tests in [`tests/chapter_15_ratelimit.rs`](../tests/chapter_15_ratelimit.rs).

> **⭐ Feature — one rate-limit policy across LLM *and* tool traffic.** No "MCP rate-limiter" — the
> LLM middleware works on tool calls unmodified, which is the whole tool-governance bet.

### The concept: a uniform field, read with no branch

```mermaid
flowchart LR
  llm["LLM call → openai"] --> rl
  tool["tool call → github"] --> rl
  rl["ratelimit @ PRE_EFFECT_POLICY<br/>scope = ctx.upstream.provider (present for BOTH)<br/>counter[scope]++"]
  rl -- "≤ limit" --> fwd["proceed → dial"]
  rl -- "over limit" --> rej["Reject 429 (before any dial)"]
```

`ctx.upstream` is resolved for an LLM provider and an MCP server alike, so the middleware reads **one
field, no branch**. It's `Surface::Action` at `PRE_EFFECT_POLICY` — block-is-pre-dispatch, so a 429'd
call **never reaches the provider**. (The finer per-deployment / per-tool dimension is the uniform
`Target::key()` from Chapter 13 — same architecture, a different key.)

### `execute_sequence` — the multi-call test primitive

`execute` builds a fresh gateway per call (great for stateless assertions, useless for a counter).
**`execute_sequence(config, scenario)`** takes a **sequential scenario** (a `steps:` list, each step a
full scenario) and builds the gateway **once**, so a plugin's in-memory state persists across calls.
It **reuses `execute`'s own matchers** per step (no second matcher to keep honest; teeth proven once,
plus a `sequence_caught` teeth test for the driver). This is the reusable primitive budgets / session
aggregation will use.

### What you can build right now

✅ Per-scope rate limits across LLM + tool traffic, one middleware · ✅ 429 before dispatch (blocked
calls never hit the provider) · ✅ independent per-scope counters · ✅ multi-call validation via
`execute_sequence`.

---

## Part 2 — under the hood

The scope is `ctx.upstream.provider` (in `src/plugins/ratelimit.rs`) — present for both shapes; if
within the limit the middleware proceeds, else it emits `Reject 429`. The `RateLimiter` (a per-scope
counter) is built **once** in the plugin's `register`, per gateway generation, and shared by the
middleware — which is why `execute_sequence` builds the gateway once; its config fingerprint includes
the `limit`, so a hot-reload that changes it rebuilds the limiter.

### The map

| Piece | In the spike |
| --- | --- |
| Per-scope counter + `RateLimitConfig` | `src/ratelimit/mod.rs` |
| Pre-dispatch `Reject 429` middleware | `src/plugins/ratelimit.rs` |
| Multi-call test driver | `execute_sequence` in `src/scenarios/mod.rs` |

## From spike to production

| Stubbed / open | Production build | Behind the seam |
| --- | --- | --- |
| in-memory **fixed window** | a **sliding window** + a **Redis-backed** count for multi-replica gateways | the `RateLimiter` (a state service behind a trait) |
| scope = provider | richer scopes — identity / tenant / `target.key()` (per-tool limits) | config over fields the chain already resolves |
| time-only quotas | **budgets** — the cost twin: reserve pre-effect (can block, like this), settle post-effect | the block-vs-cancel split + a state service |

**The architecture consequence.** Rate-limit is a per-scope counter behind a trait + a pre-dispatch
middleware reading one uniform field — so the production limiter (sliding window, Redis, shared across
replicas) is a *backend swap*, and budgets are *the same shape with cost instead of count*. The
behavioral proof that one middleware governs both traffic shapes is the chapter's point; everything
else is a state backend behind a port.

## Next

A pre-dispatch protection in the spirit of the early chapters — reject an oversized request at the
door before any work: **[Chapter 17 — Guard →](17-guard.md)**.

> *(Usage & pricing **generalizing** to a second provider — OpenAI via one `extract_usage` adapter
> method — now lives where it belongs, in [Chapter 5](05-usage.md) / [Chapter 6](06-pricing.md): the
> adapter seam, not a separate chapter.)*
