# Chapter 20 — Budgets

[← Tour home](README.md) · Prev: [Quotas](19-quota.md) · Next: [Admission](21-admission.md) · **Tests:** [`tests/chapter_20_budget.rs`](../tests/chapter_20_budget.rs) · **Design:** [`CONTROL-MODEL.md §3`](../CONTROL-MODEL.md)

> The cost twin of a quota: a per-tenant **spend cap** that **reserves** before the call and
> **settles** the real cost after. The cleanest demonstration of *budget = a three-point control*.

## Intro

**What we look at.** A per-tenant spend cap in micro-dollars — reject **402** once a tenant has spent
its budget, accruing the real `pricing.cost` per call.

**Concepts introduced:** **budget = reserve → meter → settle** (CONTROL-MODEL.md §3) — the same
generic `Meter` as quotas, but accumulating **cost** (`+micro_usd`) instead of **calls** (`+1`), and
spanning **two** control points (pre-dispatch reserve + post-dispatch settle).

**Why it matters (architecture + product).** **Product:** hard spend caps / per-customer budgets —
table stakes for selling to finance. Architecturally it's the proof that a limit spanning *both*
planes (gate before, account after) rides the existing pre- and post-effect seams with one shared
`Meter` — no new machinery.

---

## Part 1 — what it does

### Start from the scenarios (this is the product)

```toml
[plugins.usage]      # extract tokens
[plugins.pricing]    # cost = usage × rates   (provides `pricing.cost-computed`)
[plugins.budget]
micro_usd = 1000     # per-tenant cap; [[plugins.budget.overrides]] for per-customer plans
```

**① Spend accrues, the cap blocks pre-dispatch.** At `630µ$`/call (opus, 17/5 tokens), call 1 → spent
630, call 2 → 1260, and call 3's **reserve** rejects **402** (1260 ≥ 1000) *before any dial*. The
running spend is observable (`budget.spent/v1`) (`spend_accumulates_and_the_cap_blocks_pre_dispatch`).

**② Per-tenant override.** `acme`'s `1500µ$` beats the `500` default (which would block call 2);
calls 1–3 forward, call 4 trips (`a_per_tenant_budget_override_raises_the_cap`).

```yaml
# call 3, budget 1000, after 1260 spent:
expect: { reject: 402 }   # budget exceeded for tenant 'acme' — never dialed
```

> **⭐ Feature — hard spend caps, real cost.** The cap gates on the *actual* priced cost the
> post-effect plane computed (not an estimate), and a blown budget never reaches the provider.

### What you can build right now

✅ Per-tenant spend caps (402) · ✅ per-customer budget plans (overrides) · ✅ accrual on real
`pricing.cost` · ✅ pre-dispatch gate (blown budgets never dial).

---

## Part 2 — under the hood

One plugin (`src/plugins/budget.rs`), **two middlewares sharing one `Meter`**:

- **reserve** — `Surface::Action` at `PRE_EFFECT_POLICY`: `if meter.current(tenant) ≥ cap → Reject 402`.
- **settle** — `Surface::Observability` at the post-effect stage, `requires(pricing.cost-computed)`
  (so it runs after `pricing` — a capability `pricing` now *provides*): `meter.add(tenant, cost)`.

```mermaid
flowchart LR
  r["reserve (pre-dispatch)<br/>spent ≥ cap? → 402"] -->|under cap| dial[dial upstream]
  dial --> u[usage] --> p["pricing → Cost"] --> s["settle (post)<br/>meter.add(tenant, cost)"]
```

| Piece | In the spike |
| --- | --- |
| Reserve + settle (one plugin, two middlewares, one Meter) | `src/plugins/budget.rs` |
| The generic keyed state service (accumulator) | `src/meter/mod.rs` |
| Cost source + ordering capability | `pricing.cost` + `pricing.cost-computed` (`src/pricing`) |

## From spike to production

| Stubbed / open | Production build | Behind the seam |
| --- | --- | --- |
| settle is **async post-effect** → reserve is **eventually consistent** (a tenant can marginally overspend before settle lands; the test awaits the spend to stay deterministic) | a **true reservation** — estimate + hold pre-dispatch, reconcile on settle (strong cap) | the reserve/settle pair |
| **in-flight** cap not enforced | cancel a stream mid-flight when it crosses the cap | the `Stream→Stream` frontier (CONTROL-MODEL §5) |
| per-tenant, single instance | fleet-wide budgets via a shared-store `Meter` | the `Meter` trait |

**The architecture consequence.** A budget is the *same* `Meter` as a quota, sampled on the **cost**
dimension and spanning **two** control points — so "spend cap" is reserve + settle on the existing
pre/post-effect seams, not a new subsystem. The honest gap (eventual consistency under concurrency,
and the in-flight cap) is named, not hidden: strong reservations and mid-stream enforcement are the
known next steps on the same spine.

## Next

The pre-auth front door — protect the **gateway itself** (IP/DDoS filter + a concurrency gauge):
**Admission control** *(coming next in the rate-limit family)*.
