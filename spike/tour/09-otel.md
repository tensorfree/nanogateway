# Chapter 9 — OTEL export

[← Tour home](README.md) · Prev: [Translation](08-translation.md) · Next: [Fallback](10-fallback.md) · **Tests:** [`tests/chapter_9_otel.rs`](../tests/chapter_9_otel.rs)

> Chapter 8 built the converter (wire ↔ `Unified`). Chapter 9 rides that intermediate the **other
> direction** — `Unified → an OpenInference span → an OTEL Service` — to show its *observability*
> value: normalize any provider once, export once.

## Intro

**What we look at.** A dedicated **`unified` plugin** parses the call + answer into the canonical
shape **once**; **`otel` consumes that canonical state** (never re-parsing the wire), maps it onto an
[OpenInference](https://github.com/Arize-ai/openinference) LLM span, and hands it to the **OTEL
Service**. A second post-effect observer, the `usage` twin.

**Concepts introduced:** **producer/consumer split** over canonical state (so usage/tokens are
computed once, not re-derived per consumer), **plugin dependency resolution** (configuring `otel`
auto-enables `unified`), and the **OTEL Service** as a backend-pluggable port — plus the payoff of a
vendor-neutral intermediate: **one** mapping serves *every* provider.

**Why it matters (architecture + product).** **Product:** agent/LLM observability (Phoenix, Arize,
any OTLP backend) with no per-provider mapping. Architecturally it's the proof the Ch8 intermediate
pays off in *both* directions (translate *and* observe) — one canonical shape, reused.

---

## Part 1 — what it does

### Start from the scenario (this is the product)

```yaml
[plugins.otel]   # auto-enables `unified` (its canonical-data producer) — no manual wiring
upstream: { body: '{"content":[{"text":"Tokyo"}],"usage":{"input_tokens":31,"output_tokens":8}}' }
expect:
  extension:                          # the span, on the open Extensions seam (asserted like usage)
    kind: "otel.span/v1"
    value:
      "openinference.span.kind": "LLM"
      "llm.model_name": "claude-opus-4-8"
      "output.value": "Tokyo"
      "llm.token_count.total": 39
```

`otel_exports_the_call_as_an_openinference_span` is the real test
([`tests/chapter_9_otel.rs`](../tests/chapter_9_otel.rs)). At end-of-stream the `unified` plugin
parses **both** the request and the answer through the *same* provider adapter into the canonical
shape (once), and publishes them as the core `ContextUpdate::UnifiedCall`/`UnifiedResponse`. `otel`
then **reads that canonical state** (no re-parse), maps canonical → OpenInference (the
semantic-convention attribute names), and hands the span to the **OTEL Service**. `serve` names
nothing about OTEL. (We don't pull in the OpenTelemetry SDK — the point is the **wiring**: a real
OTLP exporter would `set_attribute` each key verbatim.)

> **⭐ Feature — one mapping, every provider; tokens on streams too.** Because the canonical shape is
> vendor-neutral *and complete* (the `unified` plugin reassembles streaming usage into it), a single
> `Unified → span` mapping covers OpenAI, Anthropic, unary and streamed — token counts included — with
> no per-vendor exporter and no second parsing path.

### What you can build right now

✅ Export every LLM call as an OpenInference span (model, indexed role-tagged prompt, answer, token
counts — unary *and* streamed) · ✅ one mapping for all providers · ✅ a console backend now, an OTLP
exporter behind the same OTEL Service port · ✅ post-effect, non-blocking (never taxes the answer) ·
✅ configure `otel`, get `unified` for free (dependency resolution).

---

## Part 2 — under the hood

### The producer/consumer split — `unified` produces, `otel` consumes

The Ch8 adapters *produce* `Unified` from the wire. Chapter 9 adds two plugins on top:

- **`unified`** (`src/plugins/unified.rs`) — a post-effect enricher that parses the request + answer
  through the shared adapter **once** and publishes the core `ContextUpdate::UnifiedCall`/
  `UnifiedResponse`. It reassembles streaming usage into the canonical response, so the canonical
  shape is *complete* (tokens and all) regardless of wire shape. It `provides` the
  `core.unified-call-ready` capability.
- **`otel`** (`src/plugins/otel.rs`) — `requires` that capability, **reads** `ctx.unified_call` /
  `ctx.unified_response` (no re-parse), maps via `OpenInferenceSpan::from_unified`, and emits **two**
  actions exactly like `usage`: the span on the open `Extensions` map (so the post-effect trace shows
  it generically, by `kind`) **and** a hand-off to the **OTEL Service** (the export). It's
  `Surface::Observability` at `ResponseStream`: reads, never blocks.

Configuring `[plugins.otel]` **auto-enables `unified`** — `otel` declares the dependency
(`declare_dependencies("otel", &["unified"])`) and the registry resolves the transitive closure
(`resolve_active`). No hand-wiring; the same mechanism scales to any producer/consumer chain.

```mermaid
flowchart LR
  req["request + collected answer"] --> uni["unified plugin<br/>parse ONCE (incl. streaming usage)"]
  uni --> cu["ctx.unified_call / unified_response (canonical, complete)"]
  cu --> otel["otel plugin (consumes — no re-parse)"]
  otel --> map["OpenInferenceSpan::from_unified"]
  map --> ext["ctx.Extensions: otel.span/v1 (assertable)"]
  map --> svc["OTEL Service"]
  svc -.-> console["ConsoleOtelService (default backend)"]
  svc -.-> mem["InMemoryOtelService (tests / local)"]
  svc -.-> otlp["OTLP exporter → Phoenix / Arize (prod backend)"]
```

> **Note on the OTEL Service.** It's a **port** (`OtelService`); *what happens to the span* is a
> property of the **backend** — `ConsoleOtelService` (default), `InMemoryOtelService` (the
> Service-convention in-memory backend, with span readback + state ingestion), or a real OTLP
> exporter. Tests assert the span via the generic `extension:` matcher (no backend reading needed).

### The map

| Piece | In the spike |
| --- | --- |
| Canonical producer (parse once, publish canonical state) | `src/plugins/unified.rs` |
| OpenInference span + the Unified→span mapping | `src/otel/mod.rs` (`OpenInferenceSpan::from_unified`) |
| The OTEL Service port + backends | `OtelService` / `ConsoleOtelService` / `InMemoryOtelService` (`src/otel/mod.rs`) |
| The post-effect consumer plugin | `src/plugins/otel.rs` (`ResponseStream`, `Observability`, requires `unified`) |
| Plugin dependency resolution | `PluginRegistry::declare_dependencies` / `resolve_active` (`src/plugins/mod.rs`) |
| The canonical intermediate (now token-complete on streams) | `domain/unified.rs` |

## From spike to production

| Stubbed / open | Production build | Behind the seam |
| --- | --- | --- |
| `ConsoleOtelService` (console) | a real **OTLP exporter** — **forward, non-blocking**, batched, with backpressure/drop policy | the `OtelService` port (swap the backend) |
| one service | an OTEL Service that **fans out** to several destinations (traces to Phoenix, metrics elsewhere) | the service owns its destinations behind the port |
| no runnable demo | the **prod-like local script** — boots the *whole* gateway with in-memory backends, a couple real providers, **no auth**, every request key-injected, and **OTEL wired to a local Phoenix the script starts**. The "see it all work together" artifact + a living integration test | composition root + an OTEL Service backend config |

**The architecture consequence.** OTEL is the `usage` pattern reused — a post-effect observer + a
backend-pluggable Service — but the deeper move is the **producer/consumer split over canonical
state**: `unified` parses once, every consumer (otel today, audit next) reads the same complete
canonical shape, so usage/tokens are never re-derived per consumer. Dependency resolution makes that
free to wire. The production OTLP exporter is *backend work behind a port*, with zero engine change;
the Phoenix local script turns all the chapters into one runnable, prod-shaped gateway — tracked as a
deliverable.

## Next

The same Unified intermediate powers **resilience** — on a failed (or `reject-and-fall-back`) target,
re-dispatch through the whole pipeline to a fallback in a different format:
**[Chapter 10 — Fallback →](10-fallback.md)**.
