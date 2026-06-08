# Spike roadmap — the architecture stress tests still to run

> The spike does not end when it has "enough features." It ends when it has proven, **repeatedly**:
>
> **A materially new gateway capability can be added by composing plugins, services, typed
> extensions, and scenario tests — *without reopening the core orchestration model.***

So every remaining chapter is **two things at once**: a feature demo AND an architecture stress
test. The best outcome isn't "look how many features" — it's *"we kept adding hard features and the
core did not get dragged into them."* Each chapter below names **what it stress-tests** (the plane /
stage / service / test-primitive it pressures) and **the seam it should ride**.

## The inclusion rule

> If a feature could force a **new core plane, new lifecycle Stage, new service boundary, or new
> testing primitive**, include a small chapter NOW (the smallest credible slice). If it's just a
> production backend detail, leave it a `TODO` behind a proven seam.

The spike must touch every *scary architectural area* — each with the smallest slice that proves
the next hard feature lands as a plugin/service/test, not as edits sprayed through the gateway.

---

## How a chapter is built — the template

Every tour chapter is **product- and test-driven**: the order is always **product → concept →
interface → implementation**, never the reverse. We show *what a customer gets* (as scenarios they
could write), then name the concepts and interfaces those scenarios reveal, and only then peek at the
mechanism. The fixed shape:

1. **Header** — `[← Tour home] · Prev · Next · Tests:` (no chapter index line).
2. **Intro** — *what* we look at, *which* concepts are introduced, and *why it matters* (architecture
   and/or product). One short paragraph each.
3. **Part 1 — what it does.** **Scenarios FIRST** (the exact thing we're building, as runnable
   `config + scenario`), *then* the concepts + interfaces behind them. Diagrams (mermaid) over code;
   short real code extracts only where they *validate a claim*. **Highlight every customer-facing
   feature** — especially table-stakes ones competitors lack — with a ⭐.
4. **Part 2 — under the hood.** The mechanism at the level of **interfaces and modularity**, not
   implementation detail. Always reconnect to the **frozen core** (the reason a from-scratch rebuild
   is justified: everything is additive, the engine never moves).
5. **From Spike to Production** *(new — required ending, see below).*

**The test matrix (every chapter, every feature).** Positive **and** negative, at **all applicable
levels** (`decide` / `execute(InProcess|OverHttp × Mock|LocalHttp)` / `Live`) **and** a cassette where
a real answer is involved. A **second canonical case** (unary **and** streaming) wherever the answer
shape matters — streaming is the hard one and must be shown, not hand-waved. Matcher *teeth* are
proven once in the harness, not per chapter.

**Remember this is a SPIKE.** Its job is to **justify rebuilding from scratch**. So every chapter
must make the **architecture payoff explicit** — additivity, the frozen core, parallel development,
"this fell out of the shape rather than being bolted on."

### Service convention (cross-cutting — applies to every chapter that has a Service)

A **Service** is a stateful subsystem a plugin talks to (auth directory, credentials, usage, OTEL
sinks, …). It is **not** a plugin: it owns its own API and lifecycle. Standing rules:

- **Every Service defines its API as a trait (or a small set of them)** — the gateway/plugins depend
  only on the trait, never a concrete backend.
- **Every Service ships an in-memory backend** behind that trait. It is the **default for scenarios**
  *and* for the production-like local script — so the whole gateway runs end-to-end with no external
  dependency. A real backend (Postgres/Redis/an OTEL collector) is the same trait, swapped by config.
- **In-memory backends support state ingestion** — a way to **pre-seed** the backend's state before a
  run. This is what makes multi-request and *request-against-existing-state* tests easy: seed "alice
  already has 9 of her 10 calls used", then assert the 10th is throttled, without driving 9 calls. It
  pairs with `execute_sequence` (one gateway, many requests). Wire it through the generic
  `Services`/scenario seam so the harness — and a future control-plane — can load state uniformly.

### The production-like local script

One runnable, **prod-shaped** config + script that boots the *whole* gateway locally with the
in-memory backends: a couple of real providers, **no auth** (open for local dev), **every request
gets the proper upstream key injected**, and **OTEL wired to a local Phoenix** (the script starts
Phoenix, points the OTEL sink at it). This is the "see it all working together" artifact and a
living integration test of the in-memory backends. (Tracked under Chapter 9 / OTEL.)

### "From Spike to Production" — required ending for every chapter

Each chapter closes with a **From Spike to Production** section: *exactly what would need to be built*
to take this chapter's feature to production (the real backend behind the in-memory one, the hard
edges the spike stubbed, the scale/durability concerns) — **and the architecture consequence**: that
because the core is frozen and the seam is proven, this is a **modular, independently-shippable** unit
of work that a separate team can build **in parallel** without touching the engine or other plugins.
The point is to show the spike doesn't just demo features — it *de-risks and parallelizes* the real
build.

---

## Where we are (done)

All green: passthrough · auth · delegation · credentials · usage (+ **second-provider** OpenAI
extraction, folded in) · pricing (+ OpenAI cost) · timeout · translation · OTEL (now **`unified`
producer → `otel` consumer** + OTEL Service) · fallback · fan-out (best-of-N / first-of-N) ·
sanitize · **tool/MCP governance** · **audit** · **rate-limit** · **guard** · **tags** · **quotas**.
*(Multi-provider usage is no longer a standalone chapter — it folded into usage/pricing, where the
adapter seam belongs.)* The core is frozen (4 guards). Recent core/architecture work: **CallId**
(logical + per-attempt), **`RoutingStrategy`** contract (the one deliberate post-freeze core
addition), **generic plugin dependency resolution**, and the generic **`Meter`** state service that
the rate-limit family rides.

**The control model is now the spine** ([`CONTROL-MODEL.md`](CONTROL-MODEL.md)): routing / fallback /
fan-out / timeout / rate-limit / budgets / managed-agent are all *(control point × signal × predicate
× action)* + **budget as a 3-point control**. The generic **dispatch kernel** (`run_attempt`) +
executor prove sequential fallback and concurrent fan-out ride one engine; the conceptual dispatch
model is [`design/abstractions-v3/dispatch.md`](../design/abstractions-v3/dispatch.md), the fan-out
thread's next steps [`BOUNDARY-CHAPTERS.md`](BOUNDARY-CHAPTERS.md).

**The rate-limit family** (CONTROL-MODEL.md §3a — *subject × dimension × point × coordination*, all
on the generic `Meter`): ✅ `ratelimit` (per-provider, ch15, migrated onto `Meter`), ✅ **quotas**
(per-tenant + overrides + fairness, ch19). In progress → **budgets** (Meter accumulator, reserve/
settle), **admission** (IP/DDoS blocklist + concurrency gauge — the serve-level request-spanning slot
is a flagged core-seam + needs a concurrent-request harness), **provider capacity** (per-provider
gauge + honor upstream `429/Retry-After`). Then the **managed-agent** in-flight observe→Cancel chapter.

**Chapters 14–15 cash in the central claim.** **Audit** (Ch14) wires the dormant `AUDIT_EMIT` seam:
one replayable `audit.record/v1` per call carrying BOTH chains (authorship + RFC 8693 delegation) +
bounded dimensions, emitted to an `AuditSink` port via the open `Custom` effect — just another
post-effect middleware. **Rate-limit** (Ch15) runs the literal falsification test: the *same*
pre-dispatch middleware limits an LLM provider and an MCP tool server, reading one uniform field
(`ctx.upstream`) with no traffic-shape branch (429 before dispatch). It introduced `execute_sequence`
— a hermetic multi-call harness driver for state that accumulates across requests. A mid-2026
competitive scan (→ [tool-governance.md](../design/abstractions-v3/tool-governance.md#competitive-landscape-mid-2026))
confirmed the moat is the intersection **argument-level policy + structurally-unified engine +
replayable audit** — none of which a single competitor combines; replayable/tamper-evident audit is
open whitespace.

**The easy siblings of the early chapters** (each a small additive plugin or adapter method): a
pre-dispatch **guard** (body-size cap → 413, the `timeout` sibling), advisory **tags** (client
cost-attribution labels on the open seam, distinct from bounded audit dimensions), and the
**second-provider** proof (OpenAI's `extract_usage` on the adapter alone — folded into usage/pricing,
since it's the adapter seam doing what Ch5/6 promised, not a new capability).

**The central claim is now proven (Chapter 13).** A tool call (`tools/call`) resolves to
`Target::McpTool` + a canonical `UnifiedCall`, then the *same* `AuthzEngine`/CEL governs it —
including **argument-level** policy (`target.args.repo`), the moat an LLM-only gateway can't
express — and dispatch rides the *same* `Forward`/`Forwarder` seam. Authentication precedence
(401-when-anonymous) and default-allow-when-unruled hold for tool traffic exactly as for LLM
traffic, and the generic `Target::key()` (`mcp:github:create_issue`) feeds cross-cutting concerns
with no traffic-shape branch. The falsification test failed to falsify: `core_is_frozen.rs` stayed
green — the core gained **nothing**. (The vestigial `wire/mcp_tool.rs` mock was deleted: MCP rides
the byte-blind forwarder, so there is no MCP wire adapter.)

---

## DONE — Tool / MCP governance (the central claim) ✓ Chapter 13

**The moat, proven.** The architecture claim was *"the same policy / identity / audit / rate-limit
machinery governs non-LLM traffic without becoming LLM-handler spaghetti."* It held:
- `plugins/mcp.rs` (INGRESS) parses a `tools/call` and emits `ContextUpdate::Target(McpTool)` +
  `ContextUpdate::UnifiedCall` — riding the **existing** context seams, no new `ContextUpdate`.
- `plugins/authorize.rs` builds the `AuthzTarget` from the call's **traffic shape** (`McpTool` vs
  `Llm`) and runs the *same* `decide`/CEL/`Deny→Reject` — `AuthzEngine` gained an `McpTool` scope
  + an args→CEL projection (`target.args.repo`), but `evaluate` is shared.
- Dispatch rides the *same* `Forward` terminal + `Forwarder` (an MCP client is just a transport).
- `tests/chapter_13_mcp.rs` (7): allowed→served, **argument-level** deny (403) + allow on the same
  rule, anonymous→401, unruled→public, malformed→400, and the uniform `Target::key()`.

**The falsification test failed to falsify:** `core_is_frozen.rs` stayed green — the core gained
**nothing** (no new Stage/enum/handler branch). The only non-core touch was `active_plugins`
enabling `authorize` on a `server`-scoped rule (a config-derivation, not a core edit).

Pairs with **Audit emission** (next) — tool calls are where audit value concentrates.

---

## Must be in the spike (thin chapters — each could force a new plane/stage/service/test)

- **Audit emission** — ✓ **DONE (Ch14).** `audit` plugin at `AUDIT_EMIT` assembles one record per
  call (both chains + bounded dimensions) → `AuditSink` port via the open `Custom` effect; asserted
  via the generic `extension:` matcher. *Open follow-ups:* the full per-Action `policies_fired`
  trace; a **durable / tamper-evident sink** (the competitive whitespace — see below + Durable
  effects). The `authorization` field is populated only when `authorize` records a decision (it does
  not today — wiring that means emitting a `ContextUpdate::AuthorizationDecision` and updating the
  ~26 exact-sequence `actions:` assertions; deferred as a deliberate, separate change).
- **Rate-limit** — ✓ **DONE (Ch15).** The behavioral falsification proof: the *same* pre-dispatch
  middleware limits an LLM provider and an MCP tool server, reading one uniform field with no
  traffic-shape branch. Added `execute_sequence` (multi-call harness). *Open follow-ups:* sliding
  window + shared store (Redis); richer scopes (identity/tenant/`target.key()` per-tool); pairs with
  **Budgets** (the cost twin: reserve pre-effect / settle post-effect).
- **Durable effects** — *the biggest reliability gap.* Post-effect is a detached `tokio::spawn`
  today (latency separation proven; durability not). Usage / recording / audit / billing / OTEL
  cannot be fire-and-forget forever. Thin slice: **graceful drain** on shutdown/reload, an
  **idempotency key** per effect, and an explicit **failure policy** (retry / drop / dead-letter).
  *Stress-tests:* whether the post-effect plane can become a durable *effect delivery service*
  behind its seam without core surgery. (`TODO(graceful-drain)` already marks the spot.)
- **Streaming in-flight control plane** — *a DIFFERENT plane from post-effect; the in-flight point of
  [CONTROL-MODEL.md](CONTROL-MODEL.md).* The general loop: **observe an accumulating signal → CEL
  predicate → `Cancel`** (or `Continue`). **Ch7 (timeout) is the seed instance** — a *duration
  budget* metered in-flight → `Cancel`; this chapter generalizes it to **cost/token budgets** (the
  three-point budget: reserve→meter→settle) and a reusable cancel token (Deadline's sibling), also
  usable for client-disconnect. Build the loop *general* (signal → predicate → `Cancel`) so the
  managed agent below rides it by adding *signals*, not a new mechanism. NB there is **no mid-stream
  re-route**: a follow-up "different call" is a fresh governed dispatch, not an in-flight verb.
  *Frontier honesty:* quantitative budgets (time/bytes/tokens) need no content parsing; acting on
  stream **content** is the `Stream→Stream` open problem — to be made first-class **on `Unified`**
  (canonical streaming deltas), not a bespoke stream plane (today the response plane buffers).
- **Store / service boundary** — *typed plugin stores behind injected services* (NOT real Postgres).
  Rate-limit and session need shared state; prove it rides the `Services` DI bag as a typed port.
  *Stress-tests:* the stateful-plugin service boundary.
- **Failure semantics** — *explicit fail-open / fail-closed per plugin/service.* Fake-backend-down
  cases: auth store down, rate-limit store down, pricing store down, OTEL exporter down, credential
  resolver down, cancel API down. *Stress-tests:* a uniform degradation-policy seam — enterprise
  users buy *predictable* failure.
- **Control-plane snapshots / hot reload as first-class** — the spike has hot reload, but model
  config as a **versioned snapshot**: validation, diff, rollback, staged rollout. *Stress-tests:*
  control/data-plane separation + config-source independence (and it catches the plugin-route
  hot-reload edge already seen).
- **Managed agents (observe / control split)** — *the real Indirect architecture test; the richest
  in-flight point of [CONTROL-MODEL.md](CONTROL-MODEL.md).* Grounded in Anthropic's real **Managed
  Agents API**: a session emits an SSE **event stream** (`GET /v1/sessions/{id}/events/stream` —
  `agent.message`/`tool_use`/`tool_result`/`status`) that the gateway OBSERVES, and a **separate
  control plane** stops it (`DELETE /v1/sessions/{id}` / `POST …/archive` / `StopWork` for
  self-hosted) — there is **NO mid-stream cancel endpoint**, which validates the model at the vendor
  level: observability and action are *different endpoints*. So: observe the stream's data
  (duration, price, content) → CEL predicate → **`Cancel` = call the session control API** (a
  distinct call, never a splice). Same in-flight loop as the quantitative budgets above, just richer
  signals. This is the **Direct/Indirect observe-vs-control split** (observability network-bound,
  action API-bound) made concrete — the real Indirect architecture test. The **LLM judge**
  (best-of-N's resolution; see BOUNDARY-CHAPTERS) is the first, smallest instance.
  *Stress-tests:* the Indirect half of the model. The **LLM judge** (best-of-N's resolution — a
  managed sub-call through the kernel; see BOUNDARY-CHAPTERS) is the first, smallest instance.

## Should be in the spike — minimal slice

- **Rate limiting** — shared store/service injection + **fail-closed** semantics.
- **Cost policy** — a decision that depends on usage / pricing / session state.
- **Session aggregation** — multi-call context + plugin-owned state.
- **Traffic policy: retry / circuit-breaker** — fallback is done; add retry + breaker as
  plugins/services that don't infect the handler.
- **Tenant isolation** — hard cases: store keys scoped by tenant/workspace, NO cross-tenant
  cassette/session/pricing leakage, delegated-actor limits, admin-route authorization.
- **Redaction / sampling policy** — for request bodies, responses, traces, cassettes, audit events,
  provider errors. *"Can this tenant safely record this?"* must be testable (secrets are handled;
  *content* is the open problem).
- **Plugin governance** — manifests, capability names, dependency constraints, versioning, ordering
  conflicts, first-wins/last-wins, compatibility tests.
- **Capability negotiation (extend)** — translation verdicts beyond today's `tools`/`response_format`:
  reasoning controls, multimodal, JSON mode, cache hints, streaming usage, provider-specific fields
  → `exact` / `lossy` / `unsupported`.
- **`cost.total/v1` aggregation** — sum the per-candidate fan-out costs (each candidate already runs
  post-effect).
- **Compatibility / parity harness** — old behavior fixtures become spike cassettes/scenarios: a
  concrete migration argument instead of "trust the rewrite."

## Earlier roadmap items (still valid — see `tour/README.md`)

- **Composition-time totality checks** — make `behavior.md`'s claim TRUE: a build-time pass for
  delivery-coverage (every terminal has an effector) + reads-coverage (move from runtime to build).
- **Spawn-authority** — `Stage::SPAWN_AUTHORITY = -100` exists, empty; gate agent-identity creation
  so every chain roots at a human.
- **Budgets** — reserve-before / settle-after; the one concern spanning both planes (block + observe).

## Can stay OUT of the spike (production backend details behind proven seams)

Real queues · real Postgres schema · real Redis/Valkey internals · full provider coverage · full
admin UI/API · complete OTEL exporter behavior · polished customer CLI.

---

## The 10 blind spots → where they land

| Blind spot | Lands as | Tier |
| --- | --- | --- |
| 1. Durable effects | thin chapter (drain / idempotency / failure policy) | must |
| 2. Control plane (snapshots/rollback) | thin chapter | must |
| 3. Traffic management (retry/breaker/load-shed) | minimal chapters (fallback done) | should |
| 4. Failure semantics (fail-open/closed) | thin chapter (fake-backend-down) | must |
| 5. Capability negotiation | extend translation verdicts | should |
| 6. Streaming control plane | thin chapter (in-flight stream guard) | must |
| 7. Plugin governance | minimal chapter (manifests/precedence) | should |
| 8. Enterprise audit/redaction | minimal chapter (content redaction policy) | should |
| 9. Multi-tenant boundaries | minimal chapter (isolation cases) | should |
| 10. Compatibility/parity harness | test-primitive (old fixtures → scenarios) | should |

**Top three to add soon (where gateway products become painful if the architecture is wrong):**
durable effects, control-plane snapshots/hot-reload, traffic management — alongside the moat
(Tool/MCP) and its audit.
