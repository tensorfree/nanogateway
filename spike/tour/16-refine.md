# Chapter 16 — Refine: shape the chain per-call

[← Tour home](README.md) · Prev: [Rate-limit](15-ratelimit.md) · Next: [Guard](17-guard.md) · **Tests:** [`tests/chapter_16_refine.rs`](../tests/chapter_16_refine.rs)

> Every other chapter *adds* a plugin to the chain. This one **removes** one — *per call*, once the
> Identity is known. The classic case: **on-call bypasses rate-limit** during an incident.

## Intro

**What we look at.** Operator policy that drops a middleware from a *specific* call's chain after
auth resolves — dynamic, per-call chain shaping.

**Concepts introduced:** the chain is **not static**. `Composer::refine(base, ctx)` re-composes it
once roles are known; a middleware leaves the chain when an operator `[[refine]]` rule excludes it,
or its own `applies_to_call(ctx)` predicate does. The dropped plugin never even sees the call
(FINDING F23).

**Why it matters (architecture + product).** **Product:** "on-call ignores rate-limit / budgets
during an incident," "internal tenant skips the content filter" — without a redeploy.
Architecturally it's the proof that *per-call composition* is a first-class core capability, with a
deliberate **bypass-safety** boundary.

---

## Part 1 — what it does

```toml
[plugins.ratelimit]
limit = 1

[[refine]]
when_role = "on-call"     # when the resolved Identity has this role…
drop      = ["ratelimit"] # …drop these middlewares from THIS call's chain
```

**On-call bypasses the limit** — `alice` (role `on-call`) is never rate-limited (her calls don't
even count against the bucket); `bob` (no role) is blocked at 1 (`an_on_call_role_bypasses_rate_limit`).

```yaml
# bob's 2nd call → 429;  alice's calls → always forward (ratelimit absent from her chain)
```

> **⭐ Feature — per-call chain shaping, safely.** Drop a gate for a role *at request time* — no
> redeploy. It drops by **explicit name**, so an operator can't sweep "all policy gates" and
> accidentally disable `authorize`. (And a dropped *in-flight* gate is bypassed too: drop `timeout`/
> a budget and no `Deadline`/cap is armed, so the core cancels nothing — the bypass is data-driven.)

### What you can build right now

✅ Role-gated bypass of any named middleware (rate-limit, budget, a content filter) · ✅ per-call,
post-auth re-composition · ✅ drop-by-name safety (can't nuke authz by category).

---

## Part 2 — under the hood

`Composer::refine(base, ctx)` runs in the pipeline *after* auth/scope resolve (`pipeline.rs`): it
returns a composition with every middleware dropped that (a) a `[[refine]]` rule names for a role on
the resolved Identity, or (b) excludes itself via `applies_to_call(ctx)`. The 99% path (no rule
matches) returns the base composition unchanged — refinement is free.

| Piece | In the spike |
| --- | --- |
| Per-call re-composition | `Composer::refine` (`src/core/runtime/composer.rs`) |
| Operator rule | `RefineRule { when_role, drop }` (`src/config/manager.rs`) |
| Self-exclusion predicate | `Middleware::applies_to_call` (`src/core/runtime/middleware.rs`) |

## From spike to production

| Stubbed / open | Production build | Behind the seam |
| --- | --- | --- |
| `when_role` only | a **CEL predicate** over the Identity (workspace/membership/attrs), mirroring authz | the `RefineRule` shape |
| drops **middlewares** | also reach the **admission** plane (bypass a concurrency cap for on-call) | `refine` consulted in the admission step too |
| drop-by-name | **category-targeted bypass** with security-critical plugins structurally un-droppable | the `Category` enum + a `bypassable` contract (`TODO(F24)`) |

**The architecture consequence.** Per-call chain shaping isn't a special case bolted onto the
handler — it's a property of the composer (compose, then refine), so "on-call skips X" is an operator
config line, not code. The genuinely hard part — making bypass *safe* (you may drop rate-limit, never
authz) — is named and bounded (drop-by-name today; a category/bypassable contract before shipping
category sweeps), not hand-waved.

## Next

A pre-dispatch protection in the spirit of the early chapters — reject (or truncate) an oversized
request at the door: **[Chapter 17 — Guard →](17-guard.md)**.
