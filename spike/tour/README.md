# The tour

A progressive walkthrough of the v3-architecture spike. Each chapter adds **one plugin** (or one
adapter method) to the *same* frozen engine and proves it — the gateway you boot in `main` is the
gateway the tests drive.

**The chapters are product- and test-driven.** Every one follows the same shape, in this order —
*product → concept → interface → implementation*:

1. **Intro** — what we look at, which concepts it introduces, and why it matters (architecture / product).
2. **Part 1 — what it does:** the **scenarios first** (the exact thing we're building, as runnable
   `config + scenario`), *then* the concepts + interfaces behind them. Diagrams over code; ⭐ marks a
   customer-facing feature (especially the table-stakes ones competitors lack).
3. **Part 2 — under the hood:** the mechanism at the level of interfaces + modularity, always
   reconnected to the **frozen core** ([design docs](../../design/abstractions-v3/README.md)).
4. **From spike to production** — exactly what a production build adds, behind which seam, and the
   architecture consequence: each is a *modular, parallel* unit of work that never moves the engine.

That last part is the spike's whole purpose: it exists to **justify a from-scratch rebuild** by
showing — chapter after chapter — that a hard new capability lands as a plugin/service/test, additively.

## Why a plugin architecture (the *why* behind the spike)

We need to ship gateway features **~10x faster — and safer**. A plugin architecture is how:

- **A frozen core.** The orchestration model (the engine that decides + dispatches) never changes;
  4 build guards enforce it. Features ride explicit seams — a plugin, a service, a typed extension,
  a scenario test — and **never edit the handler**.
- **Faster.** The 50th feature costs like the 5th, because the foundation doesn't move. No more
  every-feature-touches-`main.rs`-and-the-dispatch-path.
- **Safer.** Blast radius is one plugin. A new feature *cannot* destabilize the engine (the guards
  make it a compile error to try), and each lands with its own scenario tests on the same gateway
  the server runs.
- **Parallel.** Independent teams ship plugins at once — no merge contention on a monolithic core.

**The catch — and why the spike is *wide*.** All of that only holds if the core has the **right
abstraction**: seams that genuinely fit the *full diversity* of gateway features, not the three we
thought of first. You can't guess those seams — you discover them. So the spike deliberately spans a
**super-wide** surface (auth · delegation · credentials · usage/pricing · routing · fallback ·
fan-out · translation · observability · tool/MCP · audit · the whole rate-limit family · admission ·
managed agents · …). Each chapter is a stress test: it either rides the existing seams (proving the
abstraction holds) **or** forces a *deliberate, documented* core change (two so far — `RoutingStrategy`
and `AdmissionController` — see [`CORE.md`](../CORE.md)). The width is the point: it's how we earn
confidence the core is right **before** committing to the rebuild — so the 10x is real, not a bet.

| # | Chapter | The plugin | The idea |
| --- | --- | --- | --- |
| 1 | [Passthrough](01-passthrough.md) | `relay` | Front your provider in one line; validate the gateway's decision before you ship; record/replay real calls in CI. |
| 2 | [Auth](02-auth.md) | `apikey` / `idp` / `authorize` | Know who is calling, and whether they may — authentication (API-key + IdP adapters → one Execution Context) kept separate from authorization (CEL over `identity × target × request`), one engine spanning both the data plane and plugin management routes. |
| 3 | [Delegation](03-delegation.md) | `delegation` | "Claude on behalf of Alice" — carry the **full chain** of who acted for whom (RFC 8693 nested `act`) across any number of hops, while authority stays anchored on the human Principal. |
| 4 | [Credentials](04-credentials.md) | `credentials` | The gateway holds the upstream key and swaps it in before forwarding, so the caller never sends the provider key — scoped by the same CEL vocabulary as authz. |
| 5 | [Usage](05-usage.md) | `usage` | Read token usage off the *answer* — the first **post-effect** plugin, on a new response-side plane where you can observe and cancel but (structurally) never block. |
| 6 | [Pricing](06-pricing.md) | `pricing` | `cost = usage × rates` — how cheap an *additive* plugin is: two new files, zero core edits, and its dependency on usage (`requires usage.extracted` — a token owned by the usage feature, not core) is enforced at build. |
| 7 | [Timeout](07-timeout.md) | `timeout` | A per-call **deadline** chosen by CEL over the target (`provider`/`model`), enforced at the effect over the whole stream — the first **in-flight control** plane, with deterministic paused-clock tests. |
| 8 | [Translation](08-translation.md) | `translate` | One canonical call, many wire formats: the "universal API" + a `TranslationVerdict` (exact / degraded / **reject before upstream**) — **N adapters, not N²**, with a same-provider roundtrip-lossless suite. |
| 9 | [OTEL](09-otel.md) | `otel` | The same canonical call powers **observability export**: a `unified` plugin produces the canonical shape once, `otel` **consumes** it (no re-parse) → an OpenInference span → an **OTEL Service** (backend-pluggable). One mapping, every provider; configuring `otel` auto-enables `unified` (plugin dependency resolution). |
| 10 | [Fallback](10-fallback.md) | `fallback` | On a failed target, **re-dispatch through the whole pipeline** (not a naked side-call) — proven by *different credentials per attempt*. The engine owns a bounded, cycle-safe loop; the plugin only emits a `DispatchPlan`. |
| 11 | [Fan-out](11-fanout.md) | `fanout` | **FanOut + Reconciliation**: run N candidates concurrently — each fully governed, its own credential. `CollectAll` (best-of-N) picks via a `Selector`; `FirstSuccess` (first-of-N) serves the fastest and cancels the rest with HONEST accounting. The dispatch kernel (`run_attempt`) is shared with fallback; `serve` branches only on plan *type*. |
| 12 | [Sanitize](12-sanitize.md) | `sanitize` | Redact PII from the answer **before delivery** — a `ResponseTransformer`, not post-effect. The raw answer is preserved for billing; a `sanitize.trace/v1` records what was redacted. |
| 13 | [Tool / MCP governance](13-mcp.md) | `mcp` | The central claim: a **tool call** is governed by the *same* engine as an LLM call. A `tools/call` resolves to `Target::McpTool`; the *same* `authorize`/CEL gates it — including **argument-level** policy (`target.args.repo`) — and dispatch rides the *same* `Forward`/`Forwarder`. The proof is `core_is_frozen.rs` staying green: the core gained **nothing**. |
| 14 | [Audit](14-audit.md) | `audit` | The named differentiator: one **replayable** record per call carrying *both* chains — authorship (who created this Identity, rooted at a human) and delegation (who acted for whom, RFC 8693) — plus bounded dimensions. Just another post-effect middleware (the twin of `usage`), wiring the dormant `AUDIT_EMIT` seam. |
| 15 | [Rate-limit](15-ratelimit.md) | `ratelimit` | The acid test, behavioral: the **same** pre-dispatch middleware limits an LLM provider and an MCP tool server, reading one uniform field with **no traffic-shape branch** (429 before dispatch). Introduces `execute_sequence` — the multi-call driver for state that accumulates across requests. |
| 16 | [Refine](16-refine.md) | *(`[[refine]]`)* | The inverse of every other chapter: **remove** a plugin from a call's chain *per-request*, after auth (`Composer::refine`). On-call bypasses rate-limit during an incident — drop-by-name, the bypass-safety boundary. |
| 17 | [Guard](17-guard.md) | `guard` | A pre-dispatch protection (the `timeout` sibling): reject **413** OR **truncate** an oversized request at `INGRESS`, CEL-scoped over `request.*`. A body-size cap the operator configures; more guards are more knobs, no core change. |
| 18 | [Tags](18-tags.md) | `tags` | Advisory client cost-attribution labels (`x-tz-tags: team=payments`) carried as a `tags.value/v1` value on the open seam — distinct from bounded audit *dimensions*. The attribution sibling of `usage`/`pricing`. |
| 19 | [Quotas](19-quota.md) | `quota` | Per-tenant request quotas + per-tenant overrides + **fairness** (independent buckets). The first of the **rate-limit family** to ride the generic **`Meter`** state service — `ratelimit` keyed by *tenant* instead of *provider* (CONTROL-MODEL.md §3a). |
| 20 | [Budgets](20-budget.md) | `budget` | Per-tenant **spend cap** — the 3-point control: **reserve** pre-dispatch (402 over cap) / **settle** post-dispatch (accrue the real `pricing.cost`). Same `Meter`, the *cost* dimension; `pricing` now provides a `cost-computed` capability for ordering. |
| 21 | [Admission](21-admission.md) | `admission` | Protect the **gateway itself**, at the **pre-auth door**: an IP/DDoS blocklist → **403** before identity, routing, or any dial — a new control point (CONTROL-MODEL.md §1). |
| 22 | [Concurrency](22-concurrency.md) | `concurrency` | A global **in-flight cap** → **503** at capacity — the **2nd deliberate core addition** (after `RoutingStrategy`): a new `AdmissionController` contract `serve` runs *before the pipeline*, holding a request-spanning **slot** a fire-once middleware can't. |

*(The original "multi-provider usage" chapter folded into [Usage](05-usage.md)/[Pricing](06-pricing.md)
— a second provider is the wire-adapter seam doing what ch5/6 promised, not its own chapter; its
slot is now **Refine**. More chapters — provider capacity, managed agents — append at the end.)*

## The guarantee — what makes the core *frozen*

Every chapter above adds a plugin and changes **nothing** under `src/core/`. That's not a
convention we hope holds — it's **mechanically enforced** by four guards in
[`tests/core_is_frozen.rs`](../tests/core_is_frozen.rs). They're the reason "additive" is a
fact, not a promise. Two *different* properties, kept apart:

**Encapsulation — the core can't even NAME a feature.** Three guards:
- `core_names_no_concrete_plugin_or_provider` greps all of `src/core/` (comments stripped) for
  a forbidden list of concrete names (`anthropic`, `"recorder"`, `cassette`, `"pricing"`, …).
  A hit fails the build. The core knows `Stage`/`Capability`/`Action`; it must never know
  `anthropic` or `rate-limit`.
- `core_capability_tokens_are_core_namespaced` catches the subtler leak the grep misses: every
  `Capability("…")` literal *defined in core* must be `core.`-prefixed. A feature ordering token
  (`usage.extracted`) living in core would fail — feature tokens belong at the feature boundary
  (the composer resolves by string, so their *location* is free).
- `context_value_kinds_are_namespaced_by_location` does the same for `ContextValue::kind()`
  strings: a value's kind is `core.*` IFF its type lives under `src/core/`. Catches a `kind()`
  that lies about ownership — a plugin value wearing `core.my-feature`, or a core type wearing
  `dispatch.fanout`. The namespace IS the ownership claim; this makes it enforceable.

**Additivity — a feature can't GROW the core.** `core_enums_are_frozen` is the one with teeth:
a hidden `mod frozen_enums` writes an **exhaustive `match`** over every closed core enum
(`ContextUpdate`, `ReactiveAction`, `SourceKind`, `Surface`, …). Those functions are never
called — they exist only so that *adding a variant* makes the match non-exhaustive and the
**test crate fails to compile**. So you cannot land a feature that silently extends the core.
When you reach for a new variant, the guard's doc points you to the OPEN seam instead:

| You want… | Ride this open seam, NOT a new variant |
| --- | --- |
| new context state | `ContextUpdate::Extension(Arc<dyn ContextValue>)` (type-keyed) |
| new lifecycle point | a `Stage` integer (`Stage(750)` / a named const) — the Stage axis is open |
| new ordering dependency | a named `Capability` string, not a type |
| a plugin's own effect | `ImperativeAction::Custom(…)` |

`Stage` is *deliberately absent* from the frozen enums: it's an open integer axis, so adding a
lifecycle position is "pick an integer," never a core edit. Growing a closed enum IS allowed —
but only as a **deliberate** core change (update the match AND justify it in
[`CORE.md`](../CORE.md)), never an incidental feature edit. That's exactly how `RewriteRequest {
set_body }` (Ch8's generic body-rewrite) landed: the compile-error forced a conscious decision
that it's a generic *mechanism*, not a feature leak.

## How to read the tests

Every chapter's tests are the same artifact a customer writes — an inline **config** (TOML)
+ a **scenario** (YAML) — run against the real gateway. There are two entry points, and they
assert **different faces** of the gateway. Neither is a superset of the other:

- **`decide(config, scenario)` — the PLAN.** Runs the chain *up to* `EFFECT` only
  (`gw.evaluate`): no dial, no upstream, no response. Asserts the **decision** — the ordered
  `actions:` (resolve / enrich / injects / delegation), the terminal `forward`/`reject`, the
  `chain` of middleware names. Answers *"what did the gateway decide to do?"* This is most of
  ch2 (auth) and ch3 (delegation): the decision **is** the product.

- **`execute(Drive, Upstream, config, scenario)` — the WIRE.** Runs the **whole** chain,
  actually executing the forward (`gw.serve`). Asserts the **outcome** — served
  `status`/`body`/`headers`, *that it dialed* (host + path, once / not at all), and
  post-effect `extension:` values. Answers *"when we ran that decision, what came back?"*
  This is most of ch5 (usage): you can't observe an answer that was never produced.

`execute` is a 2×2 grid over the *execution* face:

| | **`Upstream::Mock`** | **`Upstream::LocalHttp`** | **`Upstream::Live`** |
| --- | --- | --- | --- |
| **`Drive::InProcess`** (`gw.serve`) | canned forwarder, records the dial — no network | real `HttpForwarder` → localhost mock; asserts what the upstream *received* | real provider (`#[ignore]`) |
| **`Drive::OverHttp`** (real axum socket) | same, through the server `main` boots | full wire path end to end | — |

Rule of thumb: assert a **decision** (a reject, who-was-resolved, what-was-injected) with
`decide`; assert a **wire fact** (relayed bytes, the dial, an extracted value) with `execute`.
The same scenario can be run at both levels.

## What's next — the roadmap

> The consolidated forward roadmap — the architecture stress tests still to run, the inclusion
> rule, and the next chapter (**Audit emission**, now that Tool/MCP governance has landed) — lives
> in **[`../ROADMAP.md`](../ROADMAP.md)**. The list below is the original design-doc ranking;
> ROADMAP folds it together with the reliability/control-plane/failure-semantics blind spots.

The core is now **complete and frozen** (see [`CORE.md`](../CORE.md)): the lifecycle is an
open `Stage` integer axis, feature state rides `ContextUpdate::Extension`, and a
`frozen_enums` guard makes growing a closed core enum a *compile* error. So everything
below is **additive** — a new plugin file (and at most an *auth-domain* type, which is not
the frozen core), never a core edit. Each item names the seam it rides.

Roughly in priority order (the design docs' own ranking):

1. **Tool / MCP governance** — ✓ **DONE (Chapter 13).** *The moat, and the architecture's
   central claim — now proven.* A `tools/call` resolves to `Target::McpTool` (the `mcp` plugin,
   on the existing context seams); `authorize` builds the `AuthzTarget` from traffic *shape* and
   runs the **same** `AuthzEngine`/CEL — including **argument-level** policy (`target.args.repo`,
   the doc's Phase-1 deliverable #1); dispatch rides the **same** `Forward`/`Forwarder` (no MCP
   wire adapter — tool bytes ride the byte-blind forwarder). The falsification test failed to
   falsify: `core_is_frozen.rs` stayed green. See [Chapter 13](13-mcp.md).

2. **Audit emission** — ✓ **DONE (Chapter 14).** An `audit` plugin at `Stage::AUDIT_EMIT`
   assembles one record per call carrying both chains + bounded dimensions, emitted to an
   `AuditSink` port via the open `Custom` effect — just another post-effect middleware, core
   frozen. (Open follow-ups: the full per-Action `policies_fired` trace; a durable/tamper-evident
   sink — the competitive whitespace.) See [Chapter 14](14-audit.md).

3. **Composition-time totality checks** — *make "a valid config never 500s on dispatch"
   real.* `behavior.md` says a terminal with no delivery, or an unsatisfiable Source read,
   is a **build** error; today both are runtime 500s (`gateway.rs`, `pipeline.rs::verify_reads`).
   *Hints:* in the composer (build time) add a delivery-coverage pass (every terminal a
   composed middleware can emit has a registered effector) and a reads-coverage pass (every
   declared `reads()` has a producer ordered before it). *(S–M.)*

4. **Real authorship chain + spawn-authority** — *occupy the seam the frozen-core fix
   already created.* `Stage::SPAWN_AUTHORITY` (−100) is a named position with no plugin.
   *Hints:* a spawn-authority plugin there gates agent-identity creation; populate
   `Authorship::created_by` for non-human identities so every chain roots at a human gate
   (commitment: *no non-human identity without a human gate*). Best after #1 gives a real
   agent-spawning scenario to gate. *(M.)*

5. **Budgets** — *the one concern that spans both planes.* Reserve an estimate **before**
   the effect (pre-effect → can **block** on spend) and settle to the actual **after**
   (post-effect → observe only). The block-vs-cancel structural rule already enforces that
   shape; budgets is the plugin that uses both halves. *(M.)*

6. **Indirect plane** — *the distinguishing half of the model, still entirely Direct today.*
   Vendor-managed runtimes, A2A, event-stream ingest. *Hints:* the `Surface`
   (`Observability` vs `Action`) split is the seam — in Indirect, observability is
   network-bound and action is API-bound (they coincide only in Direct). Genuinely large;
   explicitly Phase-2/3 in the docs. *(L.)*
