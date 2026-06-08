# Chapter 11 — Fan-out + Reconciliation

[← Tour home](README.md) · Prev: [Fallback](10-fallback.md) · Next: [Sanitize](12-sanitize.md) · **Tests:** [`tests/chapter_11_fanout.rs`](../tests/chapter_11_fanout.rs)

> Chapter 10 dispatched in *sequence* (fallback). Chapter 11 dispatches **in parallel**: run N
> candidates at once, then **reconcile** their answers into one. "Best-of-N" is the product name; the
> engine knows only *fan out + reconcile*.

## Intro

**What we look at.** Running several **fully-governed** attempts concurrently and turning N outcomes
into one served response — best-of-N (pick the best) and first-of-N (serve the fastest, cancel the rest).

**Concepts introduced:**
- **Effect kind × Reconciliation** — two *mechanical* axes; product features are *configurations* of them.
- The **dispatch kernel** — one governed attempt, reused by every strategy (`serve` stays boring).

**Why it matters (architecture + product).** **Product:** quality (best-of-N), latency (first-of-N),
consensus — all from one mechanism. Architecturally it's the payoff of the Ch10 re-entrant pipeline:
each concurrent candidate re-runs the *whole* governed chain (own credential, authz, translation,
timeout), and `serve` gains **one** generic branch, not a "best-of-N" special case.

---

## Part 1 — what it does

### Start from the scenarios (this is the product)

**① Best-of-N — both candidates governed, the winner served.** Anthropic + OpenAI dial
**concurrently, each with its own credential** (`x-api-key` vs bearer, own path) — proving each
re-ran the full pipeline, not a shared mutated request. A deterministic selector picks the longest
answer (OpenAI); the client gets it; `core.fanout-trace/v1` records both `completed` + the `selected`
winner. (`best_of_n_runs_both_governed_and_serves_the_selected_winner`.)

**② First-of-N — fastest served, losers cancelled honestly.** Anthropic hangs, OpenAI answers; the
engine serves OpenAI and **cancels** the pending Anthropic dial. The trace records Anthropic
`cancelled` — **not** a faked zero-usage success (a cancelled provider may have billed mid-flight; the
spike says so rather than lie). (`first_of_n_serves_the_fastest_and_cancels_the_rest`.)

**③ A failed candidate is excluded** — Anthropic 500s (`failed-status-500` in the trace), OpenAI wins;
the reconciler operates over *successful* candidates only, the trace keeps each candidate's **real**
outcome. (`a_failed_candidate_is_excluded_from_selection`.)

Each is a real test in [`tests/chapter_11_fanout.rs`](../tests/chapter_11_fanout.rs). Because
candidates dial concurrently, wire facts are asserted by **host** (order-insensitive) and the decision
via the deterministic `core.fanout-trace/v1`.

> **⭐ Feature — governed parallelism with honest accounting.** Every candidate is fully governed and
> **billed** (post-effect runs per candidate); a cancelled loser is recorded as cancelled, never as a
> free success.

### The concept: two mechanical axes (product names are configs)

```mermaid
flowchart TD
  plan["fanout plugin (POLICY)<br/>emits FanOutPlan + contributes a Selector — never dials"] --> ex
  subgraph ex ["serve: ONE generic branch — a FanOutPlan present → execute_fanout"]
    k1["run_attempt → Anthropic<br/>(full governed pipeline)"]
    k2["run_attempt → OpenAI<br/>(full governed pipeline)"]
  end
  k1 --> rec
  k2 --> rec
  rec{"Reconciliation"}
  rec -- "CollectAll + Selector" --> best["best-of-N: pick the winner"]
  rec -- "FirstSuccess + cancel" --> first["first-of-N: serve fastest, cancel rest"]
```

- **Effect kind** — `SingleDispatch` · `SequentialDispatch` (fallback) · **`FanOutDispatch`** ·
  `ShortcutFulfill` · `ResponseTransform` · `PostEffectObserve`. (`Forwarder` is just the transport
  *one* effect uses.)
- **Reconciliation** — `CollectAll{selector}` (best-of-N) · `FirstSuccess{cancel_losers}` (first-of-N)
  · `Quorum` · `AllSettled`.

So **best-of-N = `FanOut + CollectAll + selector`** — a configuration, never a name in the engine. New
product behavior (consensus) becomes a new `Reconciliation`, not a `serve` branch.

### What you can build right now

✅ Best-of-N (concurrent, pick the winner) · ✅ first-of-N (serve fastest, cancel losers) · ✅ each
candidate fully governed + billed · ✅ a failed/cancelled candidate handled honestly in the trace.

---

## Part 2 — under the hood

### The kernel: one governed attempt, shared by every strategy

No strategy makes a naked call. `Gateway::run_attempt` (in `gateway.rs`) is the shared unit: it
re-`evaluate`s the pristine request for a forced target (re-keying authz/credentials/translate/timeout),
then dials if the terminal is `Forward` — the same governed attempt fallback uses, just invoked
concurrently. `execute_fanout` runs **every candidate fresh** through the kernel concurrently —
including the primary's target (it is re-evaluated and dialed like the rest, not a reused
attempt) — then reconciles. **Accounting:** post-effect runs **per candidate** (each billed) —
losers inline, the winner via the normal `deliver`.

The boundary that keeps `serve` boring:

| Plane | Job |
| --- | --- |
| Pipeline | decides the plan |
| Dispatch **kernel** (`run_attempt`) | runs ONE governed attempt |
| Dispatch **executor** | sequential loop OR fan-out — picked **by plan type** |
| Delivery plane | transform + stream + post-effect |

The `Selector` is a plugin-contributed plane (the spike's picks the longest answer; an LLM judge
would run later as a *managed sub-call* the engine orchestrates).

> **One primitive, two execution models.** `fanout` and `fallback` (Chapter 10) are the *same*
> routing primitive — "match a primary → a list of targets" (shared `rules`/`when`/`to` config) —
> differing only in **execution**: `fallback` is sequential (advance on failure), `fanout` is
> concurrent. Within `fanout`, best-of-N vs first-of-N is purely the **resolution** policy
> (`reconcile`: `collect-all` + judge, vs `first-success` + cancel-losers). That's the
> **(dispatch × resolution)** decomposition in **[CONTROL-MODEL.md](../CONTROL-MODEL.md)**; the
> judge is the `Selector` plane.

### The map

| Piece | In the spike |
| --- | --- |
| `FanOutPlan`/`Reconciliation`/`FanOutTrace` | `core/runtime/context.rs` (Extensions seam) |
| Dispatch kernel (one governed attempt) | `gateway.rs::run_attempt` |
| Fan-out executor + reconcile | `gateway.rs::execute_fanout` |
| `Selector` plane | `core/runtime/effector.rs` |
| Policy (rules → plan) + the selector | `src/plugins/fanout.rs` |
| Concurrent-dial harness (host-keyed) | `scenarios::fanout` |

## From spike to production

| Stubbed / open | Production build | Behind the seam |
| --- | --- | --- |
| deterministic selector (longest answer) | an **LLM judge** — a *managed sub-call* through the same governed kernel (configured provider+model+prompt, itself billed) | the `Selector` plane |
| per-candidate cost only | **`cost.total/v1`** — aggregate the per-candidate costs (each already billed; this sums them) | a post-fan-out value |
| two reconciliations | **`Quorum` / `AllSettled`** — each a one-variant `frozen_enums` change (the conscious core growth the guard is for) | the `Reconciliation` enum |

**The architecture consequence.** Parallelism added **one** generic `serve` branch and a couple of
core variants; everything else is policy (the plan) + a plane (the selector). A team adds consensus or
an LLM judge as a new reconciliation / a managed sub-call — no new dispatch path, the kernel and its
governance reused. "New product behavior = a new effect or reconciliation, never a `serve` special
case" is the whole bet, and it held.

## Next

Fan-out runs candidates concurrently; the next concern *rewrites the answer* before delivery — redact
PII on the response-transform plane (the same plane translation used): **[Chapter 12 — Sanitize →](12-sanitize.md)**.
