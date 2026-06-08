# Chapter 19 — Quotas & fairness

[← Tour home](README.md) · Prev: [Tags](18-tags.md) · Next: [Budgets](20-budget.md) · **Tests:** [`tests/chapter_19_quota.rs`](../tests/chapter_19_quota.rs) · **Design:** [`CONTROL-MODEL.md §3a`](../CONTROL-MODEL.md)

> Chapter 15 limited per **provider** (protect the upstream). This limits per **tenant** —
> *fairness*, so one customer can't exhaust another's share. Same primitive, different *subject*.

## Intro

**What we look at.** Per-tenant request quotas — and the first use of the **generic `Meter`** state
service that the whole rate-limit family rides.

**Concepts introduced:** the **(subject × dimension × control point × coordination)** decomposition of
"rate limiting" ([`CONTROL-MODEL.md §3a`](../CONTROL-MODEL.md)); the generic **`Meter`** (`+1 per
call, compare to a cap`) so a new limit is a *config + a key*, not a new service.

**Why it matters (architecture + product).** **Product:** fairness + per-customer plans ("acme gets
more"). Architecturally it's the payoff of building the limit *abstraction* once: `quota` is
`ratelimit` keyed on a different field — no new state machinery, the Meter does the work.

---

## Part 1 — what it does

### Start from the scenarios (this is the product)

```toml
[plugins.quota]
limit = 2                       # default, per tenant — each tenant gets its own bucket
[[plugins.quota.overrides]]
tenant = "acme"
limit  = 3                      # this customer gets more
```

**① Per-tenant independence (fairness)** — `acme` burns its 2 and gets **429**; `globex` is
untouched (its own bucket). One tenant cannot starve another (`per_tenant_quotas_are_independent`).

**② Per-tenant override** — `acme`'s `limit = 3` beats the default `1`; the call that the default
would block still forwards (`a_per_tenant_override_raises_the_limit`).

```yaml
# acme's 3rd call, default limit = 2:
expect: { reject: 429 }         # quota exceeded for tenant 'acme' — before any dial
# globex's 1st call, same gateway:
expect: { forward: { host: api.openai.com, path: /v1/chat/completions } }  # independent bucket
```

> **⭐ Feature — per-tenant fairness + plans, on one primitive.** A blocked call never reaches the
> provider (pre-dispatch). The *same* limiter that protects a provider (ch15) protects a tenant —
> the only difference is the key, because the state is the generic `Meter`.

### What you can build right now

✅ Per-tenant request quotas · ✅ per-tenant overrides (customer plans) · ✅ fairness (independent
buckets) · ✅ pre-dispatch 429 (blocked calls never dial).

---

## Part 2 — under the hood

`quota` (in `src/plugins/quota.rs`) is a `Surface::Action` middleware at `PRE_EFFECT_POLICY` that
`requires` the auth context (it keys on the resolved `identity.tenant`). Its state is the generic
**`Meter`** (`src/meter/mod.rs`): `check_within(meter, tenant, limit, None)` = `+1, compare`. That's
the whole thing — `ratelimit` (ch15) is the *identical* shape keyed on the provider instead.

| Piece | In the spike |
| --- | --- |
| Per-tenant quota policy | `src/plugins/quota.rs` |
| The generic keyed state service | `src/meter/mod.rs` (`Meter` / `InMemoryMeter` / `seed`) |
| Stateful multi-call test driver | `scenarios::execute_sequence` |

## From spike to production

| Stubbed / open | Production build | Behind the seam |
| --- | --- | --- |
| window-less (permanent) count | a **time window** (sliding RPM/TPM) — `Meter::add(.., Some(window))` | the `window` param already on `Meter` |
| in-memory, single instance | a **shared-store `Meter`** (Redis) for **fleet-wide** quotas + how a global limit is split across N gateways | the `Meter` trait (swap the backend) |
| count dimension | **tokens / cost** quotas — same Meter, `+tokens`/`+cost` instead of `+1` | the `delta` arg |
| static config | quotas pre-seeded / adjusted by a control plane (`Meter::seed`) | the ingestion seam |

**The architecture consequence.** "Limit X per Y" is now a *configuration* of one primitive, not a
new subsystem: per-provider (ch15), per-tenant (here), per-key, per-token, per-dollar all differ only
in *(subject × dimension)* — the `Meter` and the pre-dispatch shape are identical. Fleet-wide limits
are a backend swap behind the `Meter` trait, not an engine change. That's the whole point of building
the abstraction once (CONTROL-MODEL.md §3a).

## Next

The cost twin of a quota — a **budget** that reserves before the call and settles the real spend
after: **[Chapter 20 — Budgets →](20-budget.md)**.
