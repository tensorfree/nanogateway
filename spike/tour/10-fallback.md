# Chapter 10 — Fallback

[← Tour home](README.md) · Prev: [OTEL](09-otel.md) · Next: [Fan-out](11-fanout.md) · **Tests:** [`tests/chapter_10_fallback.rs`](../tests/chapter_10_fallback.rs)

> Chapter 8 built the converter; Chapter 9 used it to export. Chapter 10 uses the *same re-entrant
> pipeline* for **resilience**: when the primary target fails, re-dispatch to an alternate **through
> the whole gateway again** — not a naked side-call that skips governance.

## Intro

**What we look at.** On a retryable failure, re-running the **whole pipeline** against the next
target — so credentials, authz, translation, and timeout all re-key on it — bounded so it can't loop.

**Concepts introduced:**
- **Re-dispatch** — `serve` re-runs `evaluate` from the *pristine* request for each attempt.
- **`DispatchPlan`** — the plugin emits a declarative plan (ordered alternates); the **core** owns the loop.
- **Cycle-safety by construction** — finite plan, captured once, consumed left-to-right.

**Why it matters (architecture + product).** Most gateways fall back with a side
`client.post(fallback_url)` that **bypasses** rate-limit, credentials, translation, audit. We refuse
that. **Product:** real multi-provider resilience where the fallback is *fully governed* (right key,
right policy, right limits). This is only possible because `evaluate` is a **pure function of the
request** — a monolith can't do it without the side-call hack.

---

## Part 1 — what it does

### Start from the scenarios (this is the product)

**① Different credentials per attempt — the killer proof.** Anthropic 503s with the Anthropic key;
attempt 2 re-dispatches to OpenAI **with the OpenAI key**. A naked retry would reuse attempt 1's
mutated wire bytes and still carry the Anthropic key. It doesn't:

```yaml
upstreams:
  - { host: api.anthropic.com, status: 503 }
  - { host: api.openai.com,    status: 200, body: '{"choices":[{"message":{"content":"ok"}}]}' }
expect:
  served: 200
  body: '"ok"'                          # the SECOND upstream's body reached the client
  attempts:
    - { host: api.anthropic.com, path: /v1/messages,         header: { x-api-key: "sk-ant-test" } }
    - { host: api.openai.com,    path: /v1/chat/completions, header: { authorization: "Bearer sk-oai-test" } }
```

**② The whole pipeline re-runs, not just the URL** — Anthropic 503s, the fallback is OpenAI, but
**authz denies OpenAI** → `403`, and OpenAI is **never dialed**. A side-call would have leaked the
call to a forbidden provider (`authorization_reruns_and_denies_the_fallback_target`).

**③ Verdict-driven** — a Chapter-8 `RejectAndFallBack` (Anthropic can't express a `json-schema`
answer) re-dispatches to OpenAI **without dialing Anthropic** at all
(`a_fidelity_reject_redispatches_before_any_dial`).

**④ No fallback once bytes are sent** — a 200 that streams a chunk then breaks does NOT re-dispatch
(re-trying would double-send); only the primary is dialed (`no_fallback_once_bytes_have_been_sent`).

**⑤ Per-attempt timeout, exhaustion, and a real cassette** — each attempt gets its own deadline
(`each_attempt_gets_its_own_timeout`, paused clock); both-503 returns the last failure with **no
loop** even though OpenAI's chain points back to Anthropic (`exhausting_the_plan_returns_the_last_failure`);
and `cassette_fallback_to_a_real_openai_answer` re-dispatches to the **real** OpenAI, recorded once.

Each is a real test in [`tests/chapter_10_fallback.rs`](../tests/chapter_10_fallback.rs).

> **⭐ Feature — *governed* fallback.** The fallback target gets the right credential, the right authz
> decision, the right translation, and its own timeout — because the whole pipeline re-runs for it.
> No other gateway re-evaluates governance on the fallback path.

### The concept: re-evaluate the whole pipeline, safely

```mermaid
flowchart TD
  req["pristine request"] --> ev0["evaluate WHOLE pipeline · attempt 0 → Anthropic<br/>(resolve · authz · credentials · translate · timeout)"]
  ev0 --> plan["capture DispatchPlan ONCE → [openai]"]
  ev0 --> d0{"dial → 503 (retryable) & plan has next?"}
  d0 -- "yes" --> ev1["evaluate WHOLE pipeline AGAIN<br/>from the PRISTINE request · attempt 1 → OpenAI<br/>(NEW credential, NEW authz, NEW timeout)"]
  ev1 --> d1{"dial"}
  d1 -- "200 → deliver" --> done([client])
  d0 -- "no, or bytes already sent" --> done
  cyc["cycle-safe: the plan is finite, captured ONCE on attempt 0,<br/>consumed left-to-right; later evals re-emit a plan → IGNORED"]
```

Two halves, the usual split: **policy** is the `fallback` plugin (reads `[[plugins.fallback.rules]]`,
emits a generic `DispatchPlan` on the `Extensions` seam — like `timeout`'s `Deadline`; it never dials
or re-enters the engine, it produces a *value*). **Mechanism** is the **core** (`serve` owns a
bounded, non-recursive loop). Only the core can own the loop: a middleware is `fn(ctx)->Vec<Action>`
— it produces values, it doesn't drive control flow. So re-entry is a **core affordance** driven by
the plugin's declarative plan, cycle-safe **by construction**:

- the plan is **finite**, **captured once** (attempt 0), **consumed** left-to-right — re-evaluations re-emit a plan, but `serve` ignores it;
- every attempt starts from the **clean request**, never the prior attempt's mutated bytes;
- the fallback decision sits **before `deliver`**, so once a byte reaches the client, no fallback.

> **One primitive, two execution models.** `fallback` and `fanout` (Chapter 11) are the *same*
> routing primitive — "match a primary → a list of targets" — sampled differently: `fallback` is
> **sequential** (advance on failure), `fanout` is **concurrent**. They share the `rules`/`when`/`to`
> config vocabulary; the dispatch policy is the difference. See **[CONTROL-MODEL.md](../CONTROL-MODEL.md)**
> for the full (dispatch × resolution) decomposition. Note every "advance" is a **fresh governed
> dispatch from the pristine request**, never a continuation — there is no mid-stream re-route.

### What you can build right now

✅ Ordered multi-provider fallback chains ·
✅ each attempt fully governed (own credential, authz, translation, timeout) ·
✅ a fidelity-reject as a fallback trigger ·
✅ no double-send after bytes are out ·
✅ bounded, loop-free even with circular chains.

---

## Part 2 — under the hood

`DispatchPlan { attempts }` is a generic primitive in `core/runtime/context.rs` (rides `Extensions`,
like `Deadline`). `serve` (in `gateway.rs`) runs a **bounded, non-recursive loop**: re-`evaluate` the
pristine request with the attempt's *forced* target, capture the plan once, and on a retryable status
with a next target, `continue`; else `deliver`. The forced target reaches the pipeline through
`resolve`, now **idempotent** — a pre-seeded `ctx.upstream` wins over the route — so authz /
credentials / translate / timeout all re-evaluate against the fallback. *That* is the difference from
a naked retry, and why `authorize` keying on `ctx.upstream`/`ctx.model` is governed for the **final**
dispatch target, not just ingress.

### The map

| Piece | In the spike |
| --- | --- |
| `DispatchPlan`/`DispatchAttempt` (plane primitive) | `core/runtime/context.rs` |
| The bounded re-dispatch loop + `is_retryable` | `gateway.rs::serve` |
| Forced-target seed → idempotent resolve | `gateway.rs::evaluate_inner`, `plugins/resolve.rs` |
| Resolve a provider by name → `Upstream` | `providers/mod.rs::resolve_provider` |
| Policy (rules → plan) | `src/plugins/fallback.rs` |
| The decision record | `core.dispatch-trace/v1` (per-attempt target + outcome) |

## From spike to production

| Stubbed / open | Production build / decision | Behind the seam |
| --- | --- | --- |
| status-based `is_retryable` | **retryable / non-retryable policy** — *(design Q: define this in the timeout chapter, per the roadmap — it pairs with the deadline and feeds the fallback trigger here)* | a per-rule classification feeding the loop's `continue` |
| fixed chains | richer **when-to-fall-back** (error class, latency, cost ceiling, health) | the `fallback` plugin emits the plan; the trigger is policy |
| good coverage, mock + one cassette | **more scenarios** — explicitly with *and* without cassettes across the failure modes | *(test breadth — flagged)* |

**The architecture consequence.** The re-dispatch loop is a *core affordance* (a few lines `serve`
owns); everything else — which targets, when to retry, what's retryable — is **plugin policy** behind
the `DispatchPlan` value. A resilience team enriches the policy without touching the loop, and the
loop's invariants (finite, clean-request, pre-deliver) are proven once. The whole point: fallback
isn't a bypass — it's the *same governed pipeline*, re-run, which only a pure-`evaluate` engine can do.

## Next

Re-dispatch runs alternates **in sequence**. Next: run them **concurrently** and reconcile —
best-of-N / first-of-N, each candidate fully governed: **[Chapter 11 — Fan-out →](11-fanout.md)**.
