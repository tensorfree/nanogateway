# Boundary chapters — pushing the spike past "regular gateway"

Fallback (Chapter 10) proved one thing: **every extra upstream call re-runs the whole governed
pipeline** (authz, credentials, translation, timeout, usage, pricing, audit, cassette), driven by
a generic `DispatchPlan` the engine consumes — never a plugin calling providers directly. These
chapters push that primitive to its limits: **fan-out, response selection, cancellation, and
multi-call accounting.** They are where "we're an engine, not a proxy" is either true or it isn't.

The non-negotiable invariant for all of them:

> Every candidate call, judge call, and sanitizer call goes through the SAME pipeline —
> credentials, translation, timeout, usage, pricing, audit, cassette. No naked side-calls. Token
> usage and cost must be **accurate per call**, and **honest** when a call is cancelled.

---

## Step 0 (detour) — the SERVED model

The response carries the authoritative served model (`gpt-4o-mini-2024-07-18`,
`claude-haiku-4-5-20251001`) — often a dated pin distinct from what was requested, and *always*
the right thing to attribute usage/cost to (especially under fallback, where the served target ≠
the requested one).

- **DONE (test side):** scenarios can now assert any served-response field via `response_json:`
  (a JSON-subset matcher folded into `matches_body`) — e.g. `response_json: { model:
  "gpt-4o-mini-2024-07-18" }`. So the fan-out chapters can pin the served model / per-candidate
  usage from the real recorded responses with NO bespoke matcher. Pure harness affordance; the
  gateway never JSON-parses the response to serve it.
- **Optional (product side):** add `WireFormatAdapter::extract_served_model(bytes) -> Option<ModelId>`
  (twin of `extract_usage`; anthropic reads `message.model`, openai `.model`) and have `usage`
  attribute to it (carrying requested vs served). Rides the post-effect plane; no core change.
  Only needed if we want the *gateway's own* usage rows keyed to the served model, beyond what
  the scenario can already assert.

---

## The unifying primitive — FanOut + Reconciliation (NOT "best-of-N")

"Best-of-N" / "first-of-N" are PRODUCT language. The core primitive is **fan out governed
attempts, then reconcile the results.** Two orthogonal mechanical axes — never a product name in
the engine:

- **Effect kind** — the *shape* of execution after the pipeline decides a terminal:
  `SingleDispatch` · `SequentialDispatch` (fallback) · `FanOutDispatch` · `ShortcutFulfill`
  (cassette/cache) · `ResponseTransform` (sanitize) · `PostEffectObserve` (usage/pricing/recorder)
  · `ImperativeSideEffect`. **`Forwarder` is just the transport one effect uses** — not a special
  path in `serve`.
- **Reconciliation** — when a fan-out yields N candidate outcomes, how to make ONE result:
  `FirstSuccess { cancel_losers }` · `CollectAll { selector }` · `Quorum { min_successes, selector }`
  · `AllSettled`.

Product features are then *configurations* on top: best-of-N = `FanOut + CollectAll{selector}`;
first-of-N / hedge = `FanOut + FirstSuccess{cancel_losers:true}`; consensus = `FanOut + Quorum`;
multi-sample eval = `FanOut + AllSettled`; race-keep-usage = `FanOut + FirstSuccess{cancel:false}`.

### The boundary (chosen: kernel + dispatch executor, not a full handler registry)

```
Pipeline          decides actions / plans
Dispatch kernel   runs ONE governed attempt   ← DONE (Gateway::run_attempt)
Dispatch executor performs the effect plan: picks strategy BY PLAN PRESENT
                    none        → single  (kernel.attempt(primary))
                    DispatchPlan→ sequential fallback loop      ← DONE (Chapter 10)
                    FanOutPlan  → fan out + reconcile           ← Phase 2
Delivery plane    transform + stream to client + post-effect
```

`serve` stays boring — `evaluate → match terminal → (Forward ⇒ executor) → deliver`. It branches
only on generic *plan type*, never a product feature. **The rule:** new product behavior adds an
*effect implementation* or a *reconciliation strategy* — never a special-case branch in `serve`.

### Phase 1 — DONE

`Gateway::run_attempt` (the kernel) is extracted: re-run the whole pre-effect pipeline for a
(possibly forced) target + dial bounded by `Deadline`. The sequential-fallback loop is rebuilt on
it. No naked calls anywhere; the suite stays green.

### Phase 2 — FanOut (best-of-N) — DONE

- `FanOutPlan { candidates, reconciliation }` + `Reconciliation::CollectAll` + `FanOutTrace` —
  generic core types on the `Extensions` seam (mechanical names; `frozen_enums` pins
  `Reconciliation`, so first-of-N's `FirstSuccess` is a conscious add).
- The kernel is split `evaluate_attempt` + `dial`, so `serve` evaluates the primary, reads the
  plan, and branches to `execute_fanout` BEFORE dialing — every candidate (incl. the primary)
  starts the race together, no sequential head start. `execute_fanout` runs all candidates fresh
  concurrently (`join_all`). **Discard bug fixed** (planning steps not double-logged).
- Post-effect runs **per candidate** (each billed). Deterministic `LongestBodySelector` contributed
  via `PluginParts.selectors`; `serve` branches only on `FanOutPlan` presence.
- `core.fanout-trace/v1` trace; `scenarios::fanout` harness asserts dials by host (order-insensitive,
  since concurrent).

### Phase 3 — first-of-N + sanitize — DONE

- **First-of-N DONE** (Chapter 11) — `Reconciliation::FirstSuccess { cancel_losers }`: `fanout_race`
  via `FuturesUnordered`, first 2xx wins, `break`+drop cancels pending losers. HONEST accounting:
  cancelled losers are recorded `cancelled` and NOT billed (never billed-as-zero). NOTE: cancellation
  is by dropping the future, not yet a reusable `CancellationToken` primitive (a follow-up).
- **Sanitize DONE** (Chapter 12) — a `ResponseTransformer` (deterministic email redaction); the
  transform trait gained an optional trace return → `sanitize.trace/v1`; raw answer preserved for billing.

### Phase 4 — still open

- **`cost.total/v1`** — aggregate per-candidate costs (each candidate already runs post-effect;
  this sums once `usage`/`pricing` ride a fan-out).
- **The judge** — make the best-of-N selector an LLM, configured as a target (provider+model+prompt),
  run as a MANAGED sub-call through the kernel (governed + billed). Plus the LLM sanitizer.
- **Generic `CancellationToken`** — promote first-of-N's drop-to-cancel into a reusable in-flight
  primitive (Deadline's sibling), also usable for client-disconnect cancel.

---

## Chapter — Best-of-N

**Goal:** run N full upstream calls to completion, pick the best with a decider, **bill all N**,
serve only the winner.

**Steps**
1. `DispatchMode::ParallelBestOfN`; the plugin resolves N candidates + a `selector` target from
   config (`best-of-n: 2` header → N; `[plugins.best_of].selector` → judge provider/model/prompt).
2. `serve` fans out: clone pristine request per candidate → `evaluate_inner` (forced target) →
   forward, concurrently. Each runs its own credentials/translation/timeout.
3. **Await ALL** candidates to completion (best-of-N has no early exit). Collect each
   `CollectedResponse`.
4. **Run post-effect per candidate** → `usage`/`pricing` produce a record for EACH (this is the
   accuracy requirement: 2 calls = 2 usage rows = 2 costs). Aggregate `cost.total/v1`.
5. **Selector** picks the winner. *First version: a deterministic fake* (e.g. "longest answer" /
   "the one from provider X") so the chapter is hermetic. *Then* an LLM judge — itself a
   `DispatchAttempt` run through the **same** machinery (a nested governed dispatch the engine
   orchestrates; NOT a plugin re-entering serve). The judge's own usage/cost is billed too.
6. Serve only the winner's response (through the transform plane — sanitize etc. still apply).
7. Emit `selection.trace/v1` (mode, candidates, winner) + `cost.total/v1` (charged_attempts: N).

**Architectural decisions to nail**
- The selector LLM call is the first **managed sub-call**: core-orchestrated, fully governed,
  billed. This is the seam the eventual managed-agent capstone formalizes.
- `Accounting::AllAttempts` for best-of-N — every candidate is charged (the customer asked for N).

**Test (deterministic selector)**
```yaml
request: { headers: { best-of-n: "2" } }
upstreams:
  - { host: api.anthropic.com, body: '{"content":[{"text":"weak"}],"usage":{"input_tokens":10,"output_tokens":5}}' }
  - { host: api.openai.com,    body: '{"choices":[{"message":{"content":"better answer"}}],"usage":{"prompt_tokens":12,"completion_tokens":7}}' }
expect:
  served: 200
  body: '"better answer"'
  attempts:                              # both dialed, each with its OWN credential
    - { host: api.anthropic.com, header: { x-api-key: "sk-ant-test" } }
    - { host: api.openai.com,    header: { authorization: "Bearer sk-oai-test" } }
  extension: { kind: "selection.trace/v1", value: { mode: "best-of-n", candidates: 2, winner: "openai/gpt-5" } }
  extension: { kind: "cost.total/v1",      value: { charged_attempts: 2 } }
```

---

## Chapter — First-of-N

**Goal:** launch N calls, serve the FIRST successful response, cancel the rest — **honest
accounting for the cancelled losers.**

**Steps**
1. `DispatchMode::ParallelFirstOfN`; reuse the plan + fan-out.
2. Spawn candidate futures each with a **`CancellationToken`** (the in-flight-control primitive
   the cancel work introduces — `Deadline`'s sibling; cancel-by-signal vs cancel-by-time).
3. First completed **successful** (2xx) response wins → fire the token → abort the others, drop
   their bodies.
4. **Accounting honesty** (the whole point):
   - winner → real usage from its response.
   - cancelled losers → usage is **unknown/partial**; the provider may have billed mid-flight.
     Do NOT fake zero. Mark each as `cancelled-before-usage` / `partial-usage` /
     `unknown-provider-billing`.
5. Emit `selection.trace/v1` (winner + cancelled list) + `usage.v1` carrying the uncertainty.

**Architectural decisions to nail**
- `CancellationToken` is generic core in-flight control (mirrors `Deadline`): the engine cancels,
  a plugin/policy can request it. Reuse it later for client-disconnect cancel.
- `Accounting::CompletedOnly` won't do — we must REPRESENT the cancelled-but-maybe-billed state,
  not omit it. This is where the spike is more honest than real gateways.

**Test**
```yaml
expect:
  served: 200
  body: '"fast answer"'
  extension:
    kind: "selection.trace/v1"
    value: { mode: "first-of-n", winner: "openai/gpt-5", cancelled: ["anthropic/claude-opus-4-8"] }
  extension:
    kind: "usage.v1"
    value: { status: "partial-or-unknown-for-cancelled" }
```

---

## Chapter — Response Sanitize

**Goal:** rewrite/redact the response BEFORE the client sees it — a true response-transform, not
post-effect.

**Steps**
1. Implement as a **`ResponseTransformer`** (the plane built in Chapter 8 — `serve` runs it before
   delivery, buffering). NOT post-effect: post-effect observes the delivered answer; sanitize must
   change what's delivered.
2. Config selects `provider`/`model`/`policy`/`prompt` (`[plugins.sanitize]`).
3. *First version: deterministic* — redact emails / phone numbers via regex. Hermetic, no model.
4. *Then* an LLM sanitizer — a managed call through the dispatch machinery (selector-like), billed.
5. Post-effect records BOTH the raw upstream metadata (usage off the REAL answer — sanitize must
   not corrupt attribution) AND a `sanitize.trace/v1` policy record (what was redacted).

**Architectural decisions to nail**
- usage/cost read the **raw** upstream response (transform plane preserves `ctx.response`, as
  Chapter 8 established) — so redaction never skews billing.
- The transform plane already runs on BOTH live and cassette/shortcut paths (the Chapter 10
  `deliver` fix), so a sanitized answer replays correctly.

**Test**
```yaml
upstream: { body: '{"choices":[{"message":{"content":"Alice email alice@example.com"}}]}' }
expect:
  served: 200
  body: '"Alice email [REDACTED_EMAIL]"'
  extension: { kind: "sanitize.trace/v1", value: { policy: "pii-redaction", redactions: 1 } }
```

---

## Order

1. **Detour:** served-model extraction (Step 0) — de-risks accounting.
2. Generalize `DispatchPlan` to `mode` (sequential stays as-is; add the fan-out execution path).
3. **Best-of-N** with a deterministic selector + per-candidate accounting + `cost.total`.
4. **First-of-N** with `CancellationToken` + honest cancelled-usage accounting.
5. **Sanitize** as a `ResponseTransformer` (deterministic redaction).
6. **Only then** make selector + sanitizer LLM-powered (managed sub-calls through the machinery).

Each step lands tests + a tour chapter, cassettes committed, frozen-core guards green.
