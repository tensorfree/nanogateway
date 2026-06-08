# Usage, Pricing & Cost — plan

> ⚠️ **SUPERSEDED (historical planning doc).** Usage and pricing shipped as **Chapters 5
> and 6** — see [tour/05-usage.md](tour/05-usage.md), [tour/06-pricing.md](tour/06-pricing.md),
> and [ACHIEVEMENTS.md](ACHIEVEMENTS.md) for the living description. Mechanism names below
> are pre-implementation and drifted: the plugin is `usage` (not `extract-usage`), usage
> rides the open `Extensions` map as `UsageValue` (there is no `ctx.usage` field), and tests
> assert it generically via `extension: { kind: "usage.value/v1", … }` (no injected sink, no
> `expect.usage`). The *budget* spine (request-side estimate → reserve/settle) remains the
> genuine not-yet-built part. Kept for the design rationale, not as current API.

> 📌 **PINNED — resume here.** Slice 1 (the response-side extraction core) is **done +
> green**; the spine (request-side estimate + serve post-dispatch) is **not started**.
> Decisions locked:
> - **Usage is a TWO-PHASE LIFECYCLE, symmetric across dispatch (CORE, day-1).** Cost only
>   exists *after* the call, so a post-dispatch-only design can observe cost but can NEVER
>   block on it. To block on budget you need an *estimate* BEFORE dispatch. So:
>   - **Pre-dispatch `estimate-usage`** — read input tokens off the *request* + `max_tokens`
>     for the output estimate → prospective `Usage` → `price` → **`reserve(scope, est)`**,
>     the only place cost-blocking can happen (over budget → 402).
>   - **Post-dispatch `extract-usage`** (slice-1 read) — actual `Usage` at EOF → `price` →
>     **`settle(scope, est→actual)`** (refund the Δ) → emit records.
>   - `price()` is shared by both phases. The earlier "EOF, not incremental" still holds
>     (no *mid-stream* cutoff); what's new is the pre-dispatch ESTIMATE. Retrofitting this
>     onto a one-way pipeline would re-plumb the spine — hence day-1.
> - **Two sinks, one per chain stage:** **`UsageSink`** (token rows) + **`CostSink`** (priced
>   /attributed rows). usage → cost is a chain; each stage emits to its own sink (in-memory
>   for tests / log·metrics in prod; mirrors the directory/cache ports). The settled CostSink
>   feeds the budget running-balance.
> - **Symmetric pipeline passes** (not serve-level hacks): `estimate-usage` is a pre-dispatch
>   middleware, `extract-usage` a `ResponseStream` (post-dispatch) middleware; pricing/budget
>   /audit are trivial adds on either side via the capability edges.
> - **Budget split:** the reserve/settle **seam** is core now; the enforcement **policy**
>   (limits config, the `budget` plugin that turns reserve into a 402) can be a later
>   increment — but it slots into the seam without re-plumbing.
>
> **Slice 2 steps (next):** (1) make `ctx` survive `evaluate`→post-dispatch (return/keep
> it; today `evaluate` consumes it); (2) add a `ctx.response_body` slot for the collected
> upstream response; (3) `serve` tees the response (`futures::stream::unfold`, the recorder
> pattern) and at EOF sets the body on `ctx`; (4) `Pipeline::run_post_dispatch(ctx,
> executor)` over `ResponseStream`/`AuditEmit` with a `LiveExecutor`; (5) the
> `extract-usage` plugin (reads `ctx.response_body` + `ctx.upstream.wire_format` via the
> `WireFormatRegistry` → `ContextUpdate::Usage`); (6) `UsageSink` port + `UsageRecord` +
> in-memory/log impls + the emit step; (7) harness: build with an in-memory `UsageSink`,
> drain the body, assert the record + an `expect.usage` assertion.
>
> **NON-NEGOTIABLE: the post phase is NOT hardcoded in `serve`.** Symmetric with the
> pre-dispatch side — `serve` runs the *composed* chain and names no plugin. The core
> provides exactly ONE generic affordance: tee the response once, then drive whatever the
> composition produced for the post phase (`Stage::ResponseStream`/`AuditEmit` middlewares).
> A plugin opts in through the EXISTING interface (its middleware `Stage` + `provides`/
> `requires`), never a serve special-case. `serve`/`run_post_dispatch` stay frozen-core-clean
> (grep-enforced: no "usage"/"recorder"/plugin names). `extract-usage` is just the first
> plugin that rides this plane — like every prior chapter added one plugin to prove an
> additive capability. **This forces the recorder fork:** there is ONE generic post-dispatch
> mechanism; the recorder migrates onto it as a plugin (no second hardcoded tee).
>
> **Two subtleties (don't lose these):**
> - **Fires only on full consumption.** Usage is at EOF, so the record emits *after* the
>   client has the whole response, and *only if the stream is fully drained* — a mid-stream
>   client disconnect → no usage. Inherent + honest ("usage recorded on completed calls");
>   the test must drain before reading the sink. Should also gate on 2xx (like the recorder).
> - **Recorder migrates onto the generic plane** (settled above, not an open fork): today it
>   tees via the effector `after_forward`; the generic post-dispatch pass subsumes that, so
>   recorder + `extract-usage` ride one mechanism, not two nested tees.
>
> **STATUS — slice 2 DONE + green (Chapter 4).** The generic post-dispatch plane is built:
> `serve` tees the response ONCE and runs `Pipeline::run_post_dispatch` over the composed
> `ResponseStream`/`AuditEmit` chain — and **names no plugin** (frozen-core check still
> passes). `extract-usage` is the first plugin riding it (sets `ctx.usage`, emits a
> `UsageRecord`); the **recorder migrated** off `after_forward` onto the same plane (one
> tee, not two). The sink is the PLUGIN's concern, defaulting to a log sink — the gateway
> core never names usage (it's an observability add-on, not the gateway's business domain
> like auth); tests inject an in-memory sink via a GENERIC `Services` seed. End-to-end
> tested in `tests/chapter_5_usage.rs` (streaming SSE through `serve` → tee → EOF → row;
> + unary; + non-2xx records nothing; + fires-only-on-full-consumption). The suite stayed green.
>
> Validated against the REAL `nanogateway`: it tees the response (`nanogateway-otel/tee.rs`,
> §7) into a SEPARATE crate with PER-PROVIDER parsers (`anthropic_messages`, `openai_chat`,
> `openai_responses`, `openai_embeddings`, `google_ai_studio`, `aws_bedrock_converse`) + a
> shared SSE module — confirming both (a) the sink/usage is a plugin concern, never core,
> and (b) usage extraction is per-provider. Our `WireFormatAdapter::extract_usage` is that
> seam; **Anthropic done, OpenAI/Gemini/Bedrock need their own (research per vendor)**.
>
> **Next: slice 3** — the pre-dispatch ESTIMATE half (request token read + reserve seam),
> then slice 4 (shared pricing + `CostSink`), slice 5 (reserve/settle).



> The gateway sees every call's **answer**, so it can read **usage** (tokens), price
> it, and attribute the **cost** to the caller. Three steps, all reads + one lookup —
> low-level and mostly mechanical. The two real design knobs: usage lives *in the
> response* (often a stream), and a **pricing service** owns the cost structure. Then
> a decision: *what do we do with the usage/cost.* Companion to `AUTH-SERVICE-PLAN.md`.

## Already scaffolded (this chapter fills it in)

The spike anticipated this — the pieces exist, unused:
- `domain::cost::Usage { tokens_in, tokens_out, tokens_cached }` and `ctx.usage: Option<Usage>`.
- `Capability::USAGE_EXTRACTED` — *provided by `extract-usage`, required by `pricing`* (the ordering edge).
- `ContextUpdate::Usage`, the `ResponseStream` + `AuditEmit` Stages, the wire-adapter
  read-capability pattern (`extract_model`), and the effector `after_forward` hook.

So this is "write the `extract-usage` and `pricing` plugins the scaffolding already names."

## The flow — a two-phase lifecycle, symmetric across dispatch

```
REQUEST (pre-dispatch)                        RESPONSE (post-dispatch, EOF)
─────────────────────────                     ──────────────────────────────
estimate-usage  request →                     extract-usage  response →
  Usage{ in=counted, out=max_tokens }           Usage{ in/out/cache=actual }
      │ USAGE_ESTIMATED                              │ USAGE_EXTRACTED
  price → est Cost                              price → actual Cost
      │ COST_ESTIMATED                               │ COST_COMPUTED
  reserve(scope, est) ── CAN BLOCK ─▶ 402       settle(scope, est→actual) refund Δ
  (budget vs running balance)                   emit → UsageSink + CostSink
                                  │             │
                                  └── dispatch ─┘   (balance fed by settled CostSink)
```

- **Estimate (request).** Read input tokens off the *request* body + `max_tokens` for the
  output estimate → prospective `Usage`. The twin of `extract_usage`, on the request.
- **Extract (response).** Read actual token counts off the **response** (slice-1, done).
  Stream-aware (below). Sets the *actual* `ctx.usage`.
- **Price (shared).** A **`PricingService`** holds per-deployment rates; `cost = usage ×
  rates`, called once on the estimate and once on the actual.
- **Reserve / settle.** Pre-dispatch reserves the estimate against a running balance — the
  **only place cost-blocking can happen**; post-dispatch settles to the actual + refunds Δ.
- **Emit.** Structured records attributed to the Execution Context (identity / tenant /
  workspace / deployment) to **two sinks** — `UsageSink` (tokens) and `CostSink` (priced).

## Knob 1 — usage is in the answer (the low-level part)

LLM responses carry usage at the **end**: Anthropic puts `usage:{input_tokens,
output_tokens}` in the final `message_delta` SSE event (or the unary body); OpenAI in
the response (or a final chunk with `stream_options:{include_usage:true}`). So:

- **Per-wire-format read.** Add `extract_usage(&[u8]) -> Option<Usage>` to the
  `WireFormatAdapter` (the twin of `extract_model`). Anthropic/OpenAI implement it;
  the byte-blind passthrough returns `None`. A provider with no modeled format → no usage.
- **Stream-aware.** `serve` streams the body to the caller; the recorder already
  **tees** the stream via the effector `after_forward`. The `extract-usage` step is the
  same shape: a response observer that lets chunks flow through unchanged, scans for the
  usage-bearing event, and produces `Usage` when the stream completes. No buffering of
  the whole body; no added latency. Unary responses parse the single body.
- This is an **observability** middleware/effector (`Surface::Observability`, never
  blocks) at the `ResponseStream` stage — it reads, never alters the answer.

*Decision:* extract on the stream (realistic) — the observer wraps the response stream.
A simpler v0 could require a buffered body, but streaming is the real path and the tee
pattern already exists.

## Knob 2 — the pricing service (the cost structure)

A **`PricingService`** behind a port (config-seeded mock now, a rates feed later — the
same shape as the directory / credential store):

```toml
# rates are $ per 1M tokens, per deployment (model@provider)
[[pricing]]
deployment      = "claude-opus-4-8@anthropic"
input_per_mtok  = 15.0
output_per_mtok = 75.0
cache_per_mtok  = 1.5            # optional

[[pricing]]
deployment      = "claude-haiku-4-5@anthropic"
input_per_mtok  = 1.0
output_per_mtok = 5.0
```

`price(usage, deployment) -> Cost` = `tokens_in/1e6·input + tokens_out/1e6·output (+
cache)`. Built by the composition root from `[[pricing]]`, shared as a service. A
missing rate → cost unknown (record usage without cost, don't fail the call).

*Decisions:* rates in config `[[pricing]]` (mock, editable, testable) vs a provider
catalog (code) vs a live rates feed (later). Recommend **config** now. Granularity:
per-deployment flat input/output(/cache) rates now; tiered / context-window / batch
pricing later. `Cost` is a new `domain::cost` type (cents or a `Decimal`-ish — avoid
`f64` drift; store integer micro-dollars or a fixed-point).

## Knob 3 — what we do with usage/cost (the decision)

Options (not exclusive):

| Output | What | When |
| --- | --- | --- |
| **Usage record** *(recommended)* | a structured row — `{call_id, identity, tenant, workspace, deployment, usage, cost, ts}` — emitted as an Imperative `EmitAudit`/usage event. The cost-attribution + observability payoff; cashes in the auth/identity work. | now |
| **Response headers** | return `x-usage-input-tokens` / `x-usage-output-tokens` / `x-cost-usd` to the caller. Cheap, handy for clients. | now (optional) |
| **Metrics** | emit to a metrics sink (counter/histogram by deployment+tenant). | later |
| **Budgets** | accumulate cost per scope and **enforce** (reject when over) — a *control* plane, blocking, the rate-limit/budget chapter. | **separate later chapter** |

*Recommend:* emit the **usage record** (attributed to the Execution Context) + optional
response headers. **Budgets are explicitly out** — accumulation + enforcement is its own
chapter (it blocks calls; this one only observes). Keeping "observe cost" separate from
"enforce budget" mirrors the auth split (resolve vs decide).

## Pieces & where they live

| Piece | Where |
| --- | --- |
| `estimate_usage` on the wire adapter (request tokens + `max_tokens`) | `wire/{anthropic,openai}.rs`, `wire/format.rs` (request-side read-capability, twin of `extract_usage`) |
| `extract_usage` on the wire adapter (response, **done**) | `wire/{anthropic,openai}.rs`, `wire/format.rs` |
| `estimate-usage` plugin (request observer → `ctx.estimated_usage`) | `plugins/estimate_usage.rs`, pre-dispatch, provides `USAGE_ESTIMATED` |
| `extract-usage` plugin (stream observer → `ctx.usage`) | `plugins/extract_usage.rs`, `ResponseStream`, provides `USAGE_EXTRACTED` |
| `PricingService` port + config-seeded store + `Cost` | `pricing/` module, `[[pricing]]` config (shared by both phases) |
| `pricing` plugin (usage + deployment → cost) | `plugins/pricing.rs`, requires `USAGE_ESTIMATED` (pre) / `USAGE_EXTRACTED` (post) |
| `Accounting` port: `reserve` (pre, can block) / `settle` (post) + running balance | `accounting/` module; the budget *seam* (enforcement policy = later `budget` plugin) |
| `UsageSink` + `CostSink` ports + in-memory/log impls + the emit steps | `usage/` module; two sinks, one per chain stage |

The capability edge `extract-usage → USAGE_EXTRACTED → pricing` is already declared —
it just needs the two plugins. No frozen-core change for extraction/pricing; emitting
response headers needs a response-mutation (a `RewriteResponse` action, the egress twin
of `RewriteRequest` — one generic core addition, only if we do headers).

## Build slices

1. ✅ **Extract usage (response read).** `extract_usage` on the Anthropic adapter (unary +
   SSE soup + split-across-chunks). Pure, off-gateway. **Done + green.**
2. **Open the generic post-dispatch plane** (the symmetric twin of the pre-dispatch chain).
   Core, names nothing: `ctx` survives `evaluate`→post-dispatch; `serve` tees the body once
   and at EOF runs `Pipeline::run_post_dispatch`, driving whatever `Stage::ResponseStream`/
   `AuditEmit` components the composition produced. Then `extract-usage` is the FIRST plugin
   riding it — sets the *actual* `ctx.usage`, emits to `UsageSink`. Recorder migrates onto
   the same plane. Harness drains, asserts the record. *(The "what's missing" list above.)*
3. **The pre-dispatch estimate (the day-1 symmetric half).** `estimate_usage` on the
   Anthropic adapter (count request input tokens + read `max_tokens`); the `estimate-usage`
   pre-dispatch plugin sets `ctx.estimated_usage`. Tier-1: a request body → estimate.
4. **Price it (shared).** `PricingService` (config `[[pricing]]`, `Cost` type) + the
   `pricing` plugin, run on BOTH the estimate and the actual. Tier-1: `usage × rates → cost`
   (incl. missing-rate). Capability edges proven (pricing without usage → build refuses).
5. **Reserve / settle + the sinks.** `Accounting` port: `reserve(scope, est)` pre-dispatch
   (returns ok/over — the block seam) and `settle(scope, est→actual)` post-dispatch; emit
   `UsageRecord`→`UsageSink` and `CostRecord`→`CostSink`. Scenario asserts both records +
   that reserve can refuse. (Enforcement *policy* — the `budget` plugin turning a refused
   reserve into a 402 — is a later increment slotting into this seam.)
6. **OpenAI usage** (second wire format) — proves per-format `estimate_usage`/`extract_usage`
   generalizes.

## Effort

| Slice | Size | Range |
| --- | --- | --- |
| 1 — extract usage (Anthropic, stream-aware) | M | 2–3 days |
| 2 — pricing service + plugin | S–M | 1–2 days |
| 3 — usage record (+ optional headers) | S–M | 1–2 days |
| 4 — OpenAI usage | S | ~1 day |

**~1 week** for the lot (mock pricing, hermetic + a live usage read via the Chapter-3
`Live`/cassette path). Budgets (enforcement) is a separate later chapter.

## Build status

- ✅ **Slice 1 — the extraction core.** `extract_usage(&[u8]) -> Option<Usage>` on the
  `WireFormatAdapter` (default `None`), implemented for Anthropic Messages: **unary**
  JSON (`usage:{input_tokens,output_tokens,cache_read_input_tokens}`) AND **streaming**
  SSE (input from `message_start`, cumulative output from the final `message_delta`).
  Tier-1 tested (unary / SSE / none). Pure, off-gateway, no serve change.

## Slice 2 — the post-dispatch phase (the serve change, decided: pipeline + streaming)

The spike's chain runs **pre-dispatch** (`evaluate` → the decision); the response comes
back in `serve`. Usage lives in the *answer*, so there must be a **post-dispatch pass**,
and it must not break streaming. Design (mirrors the recorder's tee):

1. `serve`: `evaluate` (keep `ctx` + the composition) → `forward` → **tee** the response
   body with `futures::stream::unfold` (the exact recorder pattern): each chunk flows to
   the client first-byte-fast, a copy accumulates.
2. **At stream EOF** (inside the tee): the full body is in hand → run the **post-dispatch
   pipeline pass** — `Pipeline::run_post_dispatch(ctx, executor)` over the
   `ResponseStream`/`AuditEmit` stages, with `ctx` now carrying the response bytes +
   the resolved wire-format.
3. The **`extract-usage` middleware** (`ResponseStream`, `Surface::Observability`, never
   blocks) reads `ctx`'s response bytes + the wire adapter → `ContextUpdate::Usage`,
   setting `ctx.usage`. `pricing`/`audit` (later) are just more post-dispatch middlewares
   reading `ctx.usage` — the scaffolded capability edge `extract-usage → USAGE_EXTRACTED
   → pricing` finally exercised.

Pieces: `ctx` gains the collected response (bytes + wire-format id) for the post-dispatch
read; `Pipeline::run_post_dispatch`; `serve` tees + runs it at EOF. **Testability** — the
post-dispatch runs *after* the client has the response (usage is known only at EOF), so
it feeds an out-of-band **`UsageSink`** (port; in-memory for tests, readable after the
body drains; log/metrics in prod). The grid asserts the captured `UsageRecord`. (A usage
*response header* can't work — headers are sent before the body, before usage is known.)

Open question for slice 2: the `UsageSink` test seam (in-memory sink the harness reads
after draining) vs a capturing post-dispatch executor the harness exposes. Both make the
emitted usage assertable in `execute`; the sink mirrors the directory/cache ports.

## Decisions to confirm

1. **Pricing source** — config `[[pricing]]` (recommend) vs provider catalog vs live feed.
2. **What we emit** — usage record only, or also response headers? (Headers ⇒ the
   `RewriteResponse` core addition.)
3. **Cost type** — fixed-point micro-dollars vs a decimal crate (avoid `f64`).
4. **Streaming extraction** — tee the stream (recommend) vs buffer the body for v0.
5. **Budgets** — confirm out of scope here (its own enforcement chapter).
