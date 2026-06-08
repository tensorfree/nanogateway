# Chapter 5 — Usage

[← Tour home](README.md) · Prev: [Credentials](04-credentials.md) · Next: [Pricing](06-pricing.md) · **Tests:** [`tests/chapter_5_usage.rs`](../tests/chapter_5_usage.rs)

> Chapters 1–4 all act on the way *in* — and decide everything **before** the upstream is dialed.
> Chapter 5 is the first concern that lives in the **answer**: read token usage off the response.
> That needs a new place to stand — the **post-effect plane**, the response-side twin of the chain.

## Intro

**What we look at.** Reading `Usage` (tokens) off the response stream and attributing it to who/what
made the call — the gateway's first **post-Effect** plugin.

**Concepts introduced:**
- **The post-effect plane** — the segment of the *one* chain that runs *after* the Effect, on the answer.
- **`Extension`** — the open, typed slot where a plugin keeps **per-request state** for downstream plugins to read.
- **Block vs cancel** — authority *shrinks* across the Effect: before it you can block; after, only observe (and, in-flight, cancel).
- **Per-WireFormat extraction** — each vendor counts tokens differently; the adapter owns the difference.

**Why it matters (architecture + product).** Usage is the foundation **cost, budgets, rate-limiting,
and audit** all build on — and it's where the engine grows a *post-effect plane* it never had. The
architectural bet: that plane is just "more of the same chain," so every later observability concern
(cost, OTEL, sanitize) rides it without new machinery.

---

## Part 1 — what it does

### Start from the scenarios (this is the product)

**① Read usage off a streamed answer.** Input tokens ride `message_start`, the cumulative output the
final `message_delta`; the gateway accumulates the stream and reads once at EOF. The proof asserts the
**value the plugin produced**, by its own type — not which middleware ran:

```yaml
request: { method: POST, path: /v1/proxy/anthropic/v1/messages, body: '{"model":"claude-haiku-4-5",…}' }
upstream:
  status: 200
  headers: { content-type: text/event-stream }
  body: |
    event: message_start
    data: {"type":"message_start","message":{"usage":{"input_tokens":17,"output_tokens":1}}}

    event: message_delta
    data: {"type":"message_delta","usage":{"output_tokens":5}}
expect:
  forward:   { host: api.anthropic.com, path: /v1/messages }
  extension: { kind: "usage.value/v1", value: { tokens_in: 17, tokens_out: 5 } }   # the post-effect value
```

**② A unary answer takes the same path** — `usage` arrives in one shot; same plane, same extension
(`unary_usage_is_extracted`).

**③ A non-2xx answer records no usage** — an error page or a 429 is never attributed as spend
(`non_2xx_answer_records_no_usage`).

**④ Frozen replay** — usage read off a *recorded* real answer, unary and streamed
(`cassette_usage_from_a_real_replayed_answer`, `…_streamed_answer`).

Each is a real test in [`tests/chapter_5_usage.rs`](../tests/chapter_5_usage.rs). `extension: { kind,
value }` is the **post-effect twin of an `actions:` assertion** — generic, frozen like the core:
`cost` and any future value use the *same* matcher (`kind` + the plugin's `to_json()` is the only
contract).

### The new concept: `Extension` — per-request plugin state

`usage` doesn't return its result up a call stack — it puts a **`UsageValue`** on the context's open
**`Extensions`** map, and the *next* plugin reads it by type. This is the first appearance of the
mechanism every later feature uses to share state **within one request**:

```mermaid
flowchart LR
  usage["usage @ post-effect"] -- "put UsageValue (typed)" --> ext["ctx.Extensions<br/>(open, type-keyed per-request state)"]
  ext -- "read by type" --> pricing["pricing → cost"]
  ext -- "read by type" --> rl["rate-limit / budgets"]
```

> **`Extension` = how a plugin holds state inside a request.** Typed, keyed by the value's type, on
> `ctx`. The core never names the type (it's `Arc<dyn ContextValue>`), so a new plugin adds new
> per-request state with **zero core change** — the same reason the engine stays frozen.

So **usage is really a small service**: a fact produced once, read by many. The capability edge
`pricing requires usage.extracted` *is* that read-dependency, enforced at build. Persisting a row to a
`UsageSink` (a port; log by default, a warehouse the same seam) is one *secondary* consumer — the
value-on-context is the load-bearing thing.

### Per-WireFormat — and a config-defined extractor for the long tail

Each vendor reports usage differently, so extraction is the **wire format's** job (the read-twin of
model extraction), not the plugin's: Anthropic combines `message_start` + final `message_delta`;
OpenAI needs the request to opt in (`stream_options:{include_usage:true}` — a *pre*-effect transform
enabling a *post*-effect read); Gemini/Bedrock differ again. `usage` is vendor-agnostic; a new
provider implements `extract_usage` on its adapter (proven for OpenAI below —
`openai_usage_is_extracted_by_the_adapter`).

> **⭐ Use case — a token-extractor by config.** For a provider the gateway doesn't model, the
> extractor could be **declared in config** (a JSON path to the usage fields) instead of compiled —
> so a customer onboards an unsupported provider's usage without a code change. (Flagged for the
> roadmap; the seam is `extract_usage`.)

### What you can build right now

✅ Read per-call token usage (streamed or unary) and attribute it to the caller ·
✅ feed it to pricing / budgets / rate-limit via a typed Extension ·
✅ never attribute a failed call as spend ·
✅ persist rows to a sink (log now; warehouse same seam) ·
✅ add a provider's usage support with one adapter method.

---

## Part 2 — under the hood

### `EFFECT` is one special stage in one chain

There's **one** chain and **one** frozen composition. `EFFECT` is a single special stage in it — the
point where the request *becomes* a response (the dial; or a cassette/cache hit). Stages before shape
the request; stages after observe the answer. It is **not** the chain run twice — each plugin runs
once, in whichever segment its `Stage` falls.

```mermaid
flowchart LR
  pre["resolve · auth · credentials<br/><i>shape the request — can BLOCK</i>"] --> eff["⚡ EFFECT<br/>request → answer"]
  eff --> post["usage · audit<br/><i>observe the answer — can CANCEL, never block</i>"]
```

Two things change crossing `EFFECT`, nothing else: the middleware API **widens** (post-effect also
gets `ctx.response`, in both shapes — streamed and one-shot), and **authority shrinks**:

| Position | Power | Why |
| --- | --- | --- |
| before `EFFECT` | **block** (`Reject`) | nothing happened yet |
| in-flight (per-event) | **cancel** | it's happening — stop it |
| at EOF (where usage runs) | **record** only | it already finished |

This is **structurally enforced**: a middleware scheduled after Effect *must* declare
`Surface::Observability` — a blocking surface there is a **build error**. (Per-middleware, so a
plugin can have an Action pre-half and an Observability post-half — the recorder does.)

### One tee, fired at EOF

`serve` wraps the body in a single tee: each chunk flows to the client first-byte-fast while a copy
accumulates; at end-of-stream the collected answer is set on `ctx.response` and post-effect runs as a
**detached background callback** — the response returns to the client *first* (post-effect never taxes
latency; a test awaits a completion signal, see Chapter 7). Honest consequence: post-effect fires only
on a **fully-consumed** response — a mid-stream client disconnect records nothing.

**The recorder rides this same plane** — its record-half is a post-effect middleware reading
`ctx.response`. So there's *one* tee, and the recorder proves a single plugin can span both planes
(a pre-Effect HIT/MISS half + a post-Effect store half), coordinating through `ctx`.

### The map

| Piece | Spec | In the spike |
| --- | --- | --- |
| Post-effect Stages | [behavior.md → Stage](../../design/abstractions-v3/behavior.md#stage) | `core/runtime/{stage,pipeline}.rs` |
| `Usage` + the `Extensions` seam | [cost-and-usage.md](../../design/abstractions-v3/cost-and-usage.md) | `domain/cost.rs`; `usage::UsageValue` on `ContextUpdate::Extension` |
| Per-vendor extraction | [targets.md → Wire Format](../../design/abstractions-v3/targets.md) | `WireFormatAdapter::extract_usage` |
| The sink (where rows go) | observability port | `usage/` (`UsageSink`, `UsageRecord`) |
| Block-only-pre-effect | [behavior.md → Surface](../../design/abstractions-v3/behavior.md) | composer build-time check |

## From spike to production

| Stubbed here | Production build | Behind the seam |
| --- | --- | --- |
| usage = a value-on-context + a log sink | a **first-class Usage Service**: aggregates per (identity, tenant, model, session), queryable, the source budgets / rate-limit / session-totals read | the `UsageValue` + a service API (today: only the value + `UsageSink`) — *this is a real gap, not yet built* |
| `LogUsageSink` | a **durable warehouse** sink (ClickHouse / metrics pipeline) | the `UsageSink` port |
| compiled `extract_usage` per vendor | a **config-declared extractor** for unmodeled providers | the `extract_usage` seam |
| Direct only (we see the answer) | the **Indirect** plane — derive usage from a vendor event stream | `ResponseStream` carries the stream; only its source differs |

**The architecture consequence.** The post-effect *plane* is built and proven once here; cost, OTEL,
and sanitize all ride it with no new machinery. The one honest gap — a **first-class Usage Service**
(aggregation + query, vs. today's value + sink) — is additive behind the value plugins already
produce: a data team builds it without touching the engine, and pricing/budgets/rate-limit consume it
through the same typed read they already use.

> **⭐ A second provider just slots in.** Per-provider usage extraction lives in the **wire adapter**,
> not the plugin — so OpenAI (`prompt_tokens`/`completion_tokens`, vs Anthropic's
> `input_tokens`/`output_tokens`) is one `extract_usage` method on its own adapter, and the
> vendor-agnostic `usage` plugin emits the *same* `usage.value/v1` unchanged. Proven in
> `openai_usage_is_extracted_by_the_adapter` (+ streaming) — the additivity claim cashed in for a
> second vendor, no plugin or core change. (The only genuinely-new knob a non-standard provider would
> want is a config override for an oddly-placed usage field — a small `usage` config addition, not a
> new plugin.)

## Next

Usage is read; the obvious next step is **pricing** — `cost = usage × rates`, a second post-effect
enrichment reading the `usage.value/v1` extension through the `usage.extracted` capability edge:
**[Chapter 6 — Pricing →](06-pricing.md)**.
