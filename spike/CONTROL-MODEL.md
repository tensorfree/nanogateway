# The Control Model

> The reference for how dispatch, routing, fallback, fan-out, timeout, rate-limit, cost/duration
> caps, and (future) managed-agent observation **all fit one model**. New chapters in this space
> should land *on* this spine, not beside it.

Seven things that look like seven features are really **(control point × signal × predicate ×
action)**, plus **budget** as a three-point control. This note names the spine so each new feature
is a new *point on it*, not a new mechanism.

---

## 1. The model

A governed dispatch is a **process observed at control points**. At each point, a **predicate**
(CEL) over the **signals** available *there* selects an **action** from a point-appropriate
vocabulary.

```
POINT              SIGNALS available                 ACTIONS available
─────────────────  ────────────────────────────────  ──────────────────────────────────
admission          ip, raw conn, gateway load         Accept · Block · Queue · Shed   (pre-auth: protect the gateway)
pre-dispatch       request, identity, target          Block · Route(candidates)
attempt boundary   the finished attempt's outcome      Advance · Deliver · Fail
resolution         the candidate set + scores          Select(winner)
in-flight          accumulating duration/cost/tokens,  Cancel · Continue
                   (later) streamed content
post-dispatch      final usage, status                 Settle · Observe
```

**`admission` is a NEW point, *before* identity** — it protects the gateway itself (global concurrency
cap, IP/DDoS filter) and so runs before we even know who's calling. Distinct from the per-tenant
rate-limit, which is `pre-dispatch` (after identity). See §3a for the rate-limiting sub-domains.

**There is no mid-stream re-route — it isn't even coherent at the transport layer.** An in-flight
response is a single open connection to *one* upstream; you cannot splice a different upstream or a
new payload into a stream already in progress. The only sound in-flight action is `Cancel` (close the
connection). Re-dispatch — whether fallback's `Advance` or a managed agent reacting in-flight — is
*always* a **fresh governed call from the pristine request** (a new payload, its own
credentials/authz/timeout), never a continuation of an open stream. So a managed agent that trips a
predicate does **`Cancel` the in-flight request, then issue a different call** (different API,
completely different payload) as a brand-new dispatch. "Kill + fresh call," never "splice mid-stream."

Two invariants — both already true in the code today:

- **Authority shrinks left-to-right.** You may `Block` only at *admission*/`pre-dispatch`; once bytes
  flow you may only `Cancel` / `Observe`, never deny. The available action vocabulary is **gated by
  the control point**. (See `block-is-pre-dispatch, cancel-is-in-flight`.)
- **CEL is the predicate language at every point** — the same engine `authz` (over `identity.*`)
  and `timeout` (over `target.*`) already use, extended with a `flight.*` signal namespace
  (`flight.duration`, `flight.cost`, `flight.tokens`) for the in-flight point.

### The action vocabulary (the small, frozen surface)

`Block · Route · Advance · Select · Cancel · Settle · Observe`. Everything in this space composes
from these; a new feature should map to existing actions at a point, not invent a verb. (Most
already exist: `Block`=`ReactiveAction::Reject`, `Route`=`RoutePlan`, `Advance`/`Select`= the
sequential loop + `Selector`, `Cancel`= the `Deadline` cut-off, `Settle`= the post-effect plane.)
Note there is **no `Re-route`**: `Advance` and "issue a different call after a `Cancel`" are both a
fresh `Route`/dispatch from the pristine request, not a mid-stream splice.

---

## 2. Routing = dispatch policy × resolution policy

fallback / first-of-N / best-of-N are **not three features** — they are two orthogonal axes over one
candidate set:

| | dispatch policy | resolution policy |
| --- | --- | --- |
| **fallback** | sequential — dial N+1 only *if* N failed (lazy) | first-success |
| **first-of-N** | concurrent — dial all at once (eager) | first-success |
| **best-of-N** | concurrent | best-judged (the judge = a `Selector`, itself a governed dispatch) |
| *consensus-of-N (future)* | concurrent | quorum / vote |

The **candidate-set production** is identical in all of them — that's the `RoutePlan`
(`Sequential(DispatchPlan)` | `FanOut(FanOutPlan)`). fallback's "advance on failure" is just a
**predicate over a finished attempt** at the *attempt-boundary* point — the same predicate→action
shape as resolution, evaluated one attempt at a time instead of across a concurrent set.

**Design rule:** keep `fallback` and `fanout` as distinct plugin surfaces (their execution models —
lazy/conditional vs eager/concurrent — are genuinely different and deserve to stay legible), but
give them a **shared config vocabulary** so they read as siblings of one routing contract: a list of
`rules`, each `{ when, to = [targets] }`, with `fanout` adding the resolution knob (`reconcile`).
Do **not** fold them into one tagged `mode` config until the judge-model work fixes the shape of the
concurrent resolution config — designing that union before the judge exists is guessing at half of
it.

---

## 3. Budget = a three-point control

rate-limit, timeout, cost-cap, token-cap are all **budgets**, and a budget is the *same* abstraction
sampled at three points:

```
reserve (pre-dispatch)  →  meter & enforce (in-flight: breach → Cancel)  →  settle (post-dispatch)
```

- `timeout` (`Deadline`) is a **duration** budget that only meters+cancels.
- `rate-limit` is a **count** budget that reserves+settles (the post-effect work).
- `cost-cap` ("kill a stream over \$1") is a **money** budget that does all three.
- a managed-agent **token/price** cap is the same money/token budget, in-flight.

This is why "rate-limit post-effect" and "cancel a \$1 stream in-flight" feel related: they're the
*settle* and the *enforce* of one budget concept.

**Design rule:** build the post-effect rate-limit as a **budget** (reserve/meter/settle), not a
one-off counter — so timeout, cost-cap, and rate-limit converge on one abstraction with one CEL
predicate surface, instead of three bespoke mechanisms.

---

## 3a. "Rate limiting" is six sub-domains, not one

"Rate limiting" collapses several distinct concerns. Every limit is
**(subject × dimension × control point × coordination)**:

- **subject** — *who/what the limit is for*: an IP, a caller/key, a tenant, a provider/model, or the
  gateway instance / the whole fleet.
- **dimension** — *what's metered*: **requests** (rate, RPM), **concurrency** (in-flight count — a
  *gauge*, not a rate), **tokens** (TPM), **cost** (\$), **bytes**.
- **control point** — admission / pre-dispatch / in-flight / post-dispatch (above).
- **coordination** — single-instance (local counter) vs **fleet-wide** (shared store + how a global
  quota is *split* across N gateways: divide-and-rebalance vs central counter vs lease).

Two distinctions that are easy to miss:

- **Rate ≠ concurrency.** "Number of connections" is a **concurrency gauge** — acquire a slot on
  start, release on finish (a *reserve/settle budget on slots*, §3). RPM is a **token bucket over
  time**. Different primitives, often conflated.
- **The trip response is its own axis** — when a limit trips you can **reject (429)**, **queue/wait
  for a slot**, **shed (load-shed under overload)**, or **degrade** (smaller model / drop optional
  work). Concurrency usually *queues*; rate usually *rejects*; overload *sheds*. Pick it per limit.

The sub-domains (each a small chapter; build one at a time, each on the budget/in-flight spine):

1. **Admission control** — gateway global concurrency cap + IP / DDoS filter, at the new pre-auth
   `admission` point. (protect the gateway; subject = gateway/IP; dimension = concurrency/requests)
2. **Client quotas & fairness** — per-tenant/key RPM/TPM + fairness so one tenant can't starve
   others. The *classic* API rate limit; ch15 (`ratelimit`) is its seed, generalized here.
3. **Budgets** — cost/token, `reserve → meter → settle`, with the **in-flight cap → `Cancel`** (§3,
   §4); ties directly to the managed-agent chapter.
4. **Provider capacity & backpressure** — per-provider connection pools / concurrency, **honoring the
   upstream's** limits (`429 + Retry-After`, `x-ratelimit-remaining-*`) by pacing/queueing (the
   gateway as a shock absorber), fleet quota assignment, **amplification control** (fan-out/retry
   multiply provider load — a fan-out of 3 spends 3× the provider's quota), and **circuit-breaking**
   a failing provider (pairs with health-aware routing).

Cross-cutting *mechanisms* (used by all four, not chapters themselves): the **trip response**
(reject/queue/shed/degrade) and **fleet coordination** (shared-store algorithms).

**Design rule:** every one of these is a *budget* (§3) or an *admission gate* sampled at a different
(subject × dimension × point). Don't build four bespoke limiters — build the budget abstraction + the
admission point once, and parameterize. `bytes` is the seed already shipped (ch17 `guard` → 413).

### 3b. Scoped in-flight limits need a 3rd core seam — a *post-auth lease plane* (R10, design)

Global concurrency is `admission` (§1): pre-identity, request-spanning slot, RAII release — built.
But **per-tenant / per-model concurrency** cannot ride it, and *cannot* be a `Middleware` either —
this is a genuine gap the spike surfaced:

- It needs the **resolved** subject (tenant/model), so it must run **after auth + resolve** — past
  the pre-identity `admission` door.
- It must hold a slot to **body-EOF with RAII** release, so it can't leak on a mid-stream error or a
  dropped response — exactly why `admission` uses a slot, not a middleware.
- A fire-once `Middleware` can't return a request-spanning slot; it gets `&ctx` (can't stash an RAII
  guard); and an `Action` can't carry a non-`Serialize` guard. The acquire-pre-effect /
  release-post-effect **middleware pair is wrong, not just partial**: post-effect is *suppressed* on
  a stream error (so the release never fires → the gauge leaks), and a gate rejecting *after* acquire
  leaks too. A leak-free release on every exit path requires the body-attached guard (`Response::hold`,
  the R3 mechanism) — which only the kernel can attach.

So the correct shape is a **`LeaseProvider`** seam (the 3rd deliberate core addition, after
`RoutingStrategy` and `AdmissionController`): after the pipeline resolves identity+target, `serve`
asks each provider `lease(&resolved) -> Option<Lease>` (a `Meter`-backed `reserve` on a
`tenant:model` key against a cap → 503 if over), and **holds the returned `Lease` on the response
body** exactly like an `AdmissionSlot`. The `Meter` reservation (§3, now atomic — R8) is the
counter; the new seam is only *where the slot is acquired and held*. It's the centerpiece of the
**provider-capacity chapter**, alongside per-provider pools and circuit-breaking — built deliberately
there, with its own `core_is_frozen.rs` documentation, not bolted on. (The `Meter` half is done; this
is the missing *plane*.)

---

## 4. In-flight observation = the general loop (managed agent rides it)

"Observe the event stream and act on duration/price/content → stop the session, then issue a
different call" (the Anthropic managed-agent shape) is the **in-flight point's** general form:

> observe an accumulating signal → evaluate a CEL predicate → `Cancel` (or `Continue`).

cost-cap and duration-cap are the **quantitative** special case. The managed agent is the same loop
with *richer signals* (stream content, not just counts); its reaction is still `Cancel` — and any
follow-up "call a different API with a different payload" is a **fresh governed dispatch**, not a new
in-flight verb. So there's nothing new in the action set, only in the signals.

**Design rule:** when we build the quantitative in-flight cap, build it as the **general**
"signal → predicate → `Cancel`" loop (duration first, then cost, then tokens), so the managed agent
later is *adding signals*, not a second machine.

---

## 5. The one true frontier: `Stream → Stream`

Be blunt about which of these is hard:

- **Tractable now:** budgets metered on *quantities* (time, bytes, token counts) that accumulate
  without parsing content. The in-flight loop meters and cancels. Natural next step after the
  post-effect rate-limit.
- **The frontier:** acting on **stream content** (event *semantics*, not just counts). The response
  plane today **buffers** for transforms and the in-flight plane is **signal-level**
  (`Deadline`/cancel), not content-level. There is **no mid-stream re-route** to build (no case calls
  for it) — the open work is true **`Stream → Stream`**, and it becomes a **first-class citizen built
  on `Unified`**: the canonical streaming representation (`UnifiedResponse::Stream` deltas) carries
  the stream so observers/transforms act on it incrementally, instead of buffer-and-reparse. The
  quantitative budgets do **not** need this; content-driven managed-agent observation does. Keep the
  two unconflated, and route the streaming frontier through `Unified`, not a bespoke stream plane.

---

## 6. What exists today (the fragments)

The spine is not a rewrite — these are already in the tree, as special-cases to be recognized:

| Model element | Today |
| --- | --- |
| Route(candidates) | `RoutingStrategy` → `RoutePlan` (`fallback`, `fanout`) |
| Advance (attempt boundary) | the bounded re-dispatch loop in `serve` (retryable-status / fidelity-reject) |
| Select (resolution) | `Selector` (best-of-N); first-success in the fan-out racer |
| Cancel (in-flight) | `Deadline` (timeout) cut-off — duration budget, meter+cancel |
| Settle (post-dispatch) | the post-effect plane (`usage`, `pricing`; rate-limit to come) |
| CEL predicates | `authz` (`identity.*`), `timeout` (`target.*`) |
| Block (pre-dispatch) | `ReactiveAction::Reject` |

**The job ahead is not to unify these into one engine now — it is to make the next few features
(rate-limit-as-budget, in-flight cost/duration cap, then managed-agent) land on this spine instead
of beside it.**
