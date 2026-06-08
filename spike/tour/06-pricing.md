# Chapter 6 — Pricing

[← Tour home](README.md) · Prev: [Usage](05-usage.md) · Next: [Timeout](07-timeout.md) · **Tests:** [`tests/chapter_6_pricing.rs`](../tests/chapter_6_pricing.rs)

> Chapter 5 read the *usage*. Chapter 6 turns it into **cost** — `cost = usage × rates`. But the real
> lesson isn't pricing; it's **how cheap an additive plugin is**: two new files, **zero edits** to
> the core / gateway / composer, and its dependency on usage is *declared*, then enforced for free.

## Intro

**What we look at.** A second post-effect enrichment, downstream of usage: read the `usage.value/v1`
extension, multiply by per-deployment rates, emit a `Cost`.

**Concepts introduced:** a **declared cross-plugin dependency** (the capability edge `pricing requires
usage.extracted`) that the composer turns into both **fail-fast** *and* **ordering**, for free.

**Why it matters (architecture + product).** This is the additivity claim made literal — a whole
capability *with a cross-plugin dependency* is two files and two `mod` lines. **Product:** exact,
driftless cost per call (incl. cached tokens) is what cost-attribution, budgets, and chargeback need.

---

## Part 1 — what it does

### Start from the scenarios (this is the product)

**① Price the usage** (incl. **cached** tokens). An answer with `17 in / 5 out` on
`claude-opus-4-8@anthropic` prices to **630 µ$** (= 17×$15 + 5×$75 per Mtok); add `2` cached at
`$1.5/Mtok` and it's **633 µ$** — cost is fixed-point **micro-dollars** (rates rounded to integer
micro-per-Mtok at build, so costs sum with no `f64` drift):

```toml
[plugins.usage]   # produces the usage pricing reads
[plugins.pricing]
[[plugins.pricing.rates]]                 # $ per 1M tokens, per deployment (model@provider)
deployment      = "claude-opus-4-8@anthropic"
input_per_mtok  = 15.0
output_per_mtok = 75.0
cache_per_mtok  = 1.5                      # cached input priced separately
```

```yaml
expect:
  forward:   { host: api.anthropic.com, path: /v1/messages }
  extension: { kind: "pricing.cost", value: { micro_usd: 630 } }   # value-matched, like usage
```

**② No rate → no cost** — an unpriced deployment records nothing; pricing never guesses
(`no_rate_for_the_deployment_records_no_cost`).

**③ The dependency has teeth** — `[plugins.pricing]` *without* `[plugins.usage]` **refuses to build**,
naming the missing `usage.extracted` (`refuses_to_build("usage.extracted")`).

**④ Frozen replay** — cost computed off a *real recorded* answer's usage
(`cassette_cost_from_a_real_replayed_answer`).

Each is a real test in [`tests/chapter_6_pricing.rs`](../tests/chapter_6_pricing.rs).

> **⭐ Feature — exact per-call cost, cached-aware, no float drift.** Integer micro-dollars sum
> exactly; cached input is priced on its own rate (the thing naive `tokens × price` misses).

### The concept: a dependency you *declare*, the DAG enforces

`pricing` needs usage. It says so in one line — `requires(usage.extracted)` — and the capability DAG
does the rest, with **no new mechanism**:

```mermaid
flowchart LR
  usage["usage<br/><i>provides usage.extracted</i>"] -- "the edge" --> pricing["pricing<br/><i>requires usage.extracted</i>"]
  pricing -. "missing usage → BUILD FAILS (fail-fast)" .-> boom([⛔ won't boot])
  pricing -. "always ordered AFTER usage (even vs a priority override)" .-> ok([✓ order guaranteed])
```

So "pricing comes after usage" isn't documentation or luck — it's **structural**: a consumer never
precedes its provider, and a misconfigured gateway never boots (the same edge that makes `authorize`
require an authenticator).

### What you can build right now

✅ Exact per-call cost (input/output/cached) in driftless micro-dollars ·
✅ per-deployment rates; unpriced deployments record nothing ·
✅ a build that refuses to start if pricing is configured without usage ·
✅ cost as a typed Extension (read by budgets/audit) + a `CostSink` row.

---

## Part 2 — under the hood

### The whole cost of adding it

| Change | File | Core edit? |
| --- | --- | --- |
| `Cost`, `PricingService` (the math), `CostSink` | **new** `src/pricing/mod.rs` | no |
| the plugin | **new** `src/plugins/pricing.rs` | no |
| register it | one `mod` line in `lib.rs` + `plugins/mod.rs` | no |
| the `usage.extracted` edge | already in `capability.rs` | **none** |

A whole pricing capability — *with a cross-plugin dependency enforced at build* — is two new files and
two `mod` lines. `serve`, the composer, the pipeline, the `Stage` axis, the core enums: untouched (the
`frozen_enums` guard makes a core-enum edit a *compile error*). That's the additivity claim, literal.

### It's a post-effect observer, structurally

`pricing` is `Surface::Observability` at `ResponseStream`, so the post-effect non-blocking rule
(Chapter 5) makes blocking a *build error*. It reads the `usage` extension off `ctx`, never the
request; it records, never denies.

### The map

| Piece | In the spike |
| --- | --- |
| `cost = usage × rates` (incl. cached, integer µ$) | `pricing::PricingService::price` |
| the declared dependency | `requires(Capability::USAGE_EXTRACTED)` → composer fail-fast + ordering |
| `Cost` as context state | `ContextUpdate::Extension` (core names nothing) |
| where cost rows go | `pricing::CostSink` (inverse of `UsageSink`) |

## From spike to production

| Stubbed / open | Production build / decision | Behind the seam |
| --- | --- | --- |
| `LogCostSink` | a **billing warehouse** sink (the cost ledger) | the `CostSink` port |
| one canonical end-to-end (Tokyo) | a **second canonical case** + an explicit **streaming** cost test (pricing inherits unary/stream from usage, but should be pinned both ways) | *(test gap — flagged)* |
| `PricingService` (math) + a separate `CostSink` | **design Q:** should the `CostSink` be *owned by* `PricingService` rather than held alongside it by the plugin? (compute vs persist are distinct concerns, but the service could own its sink — mirrors the usage/value-vs-sink question) | `pricing/mod.rs` |
| static `[[rates]]` | a **rates service** (per-tenant negotiated rates, time-versioned) | `PricingService::from_config` → a backend |

**The architecture consequence.** Pricing is the proof that the *next* feature costs almost nothing:
a new module, a declared edge, and the composer enforces correctness. A billing team swaps the
`CostSink` for a warehouse and adds a rates backend without touching usage, the engine, or any other
plugin — the declared-dependency model means "downstream of usage" is guaranteed, not maintained.

> **⭐ Cost follows a second provider for free.** Once OpenAI usage is extracted by its adapter
> (see [Chapter 5](05-usage.md)), `cost = usage × rates` works with no pricing change — only a rate
> row for `gpt-5@openai`. Proven in `openai_cost_is_usage_times_rates`: the additivity claim, cashed
> in for pricing across vendors.

## Next

Usage and cost are both *post-effect*. Next is the first **in-flight** control — a per-call deadline,
chosen by CEL, enforced at the Effect over the whole stream: **[Chapter 7 — Timeout →](07-timeout.md)**.
