# Chapter 8 — Translation

[← Tour home](README.md) · Prev: [Timeout](07-timeout.md) · Next: [OTEL](09-otel.md) · **Tests:** [`tests/chapter_8_translation.rs`](../tests/chapter_8_translation.rs)

> Chapters 1–7 relayed each call in its own wire format. Chapter 8 is the first to **change the
> format**: speak OpenAI to the customer, Anthropic to the upstream, translate both ways — the
> "universal API," and the foundation OTEL (Ch9) and fallback (Ch10) reuse. The concept is easy;
> **streaming is where it gets genuinely hard.**

## Intro

**What we look at.** Parse a call into a canonical form, re-serialize it to the target's format, and
do the reverse for the answer — with an honest **verdict** when a target can't express the call.

**Concepts introduced:**
- **`UnifiedCall`/`UnifiedResponse`** — the translation *intermediate* (a pivot, **not** a universal
  object the pipeline operates on): N parsers + M serializers, never an N² matrix.
- **`TranslationVerdict`** — proceed / degrade-and-audit / **reject-before-dial**.
- **The response-transform plane** — a generic seam to rewrite the answer (translation is one user; sanitize, Ch12, is another).

**Why it matters (architecture + product).** **Product:** one client format across every provider
(OpenRouter-style) — *plus* the honesty those routers lack (it tells you when a cross-model
translation loses something). Architecturally, `translate` is a **true plugin** — the core holds
*zero* wire knowledge; conversion rides two generic planes.

---

## Part 1 — what it does

### Start from the scenarios (this is the product)

**① The universal OpenAI API.** Customer speaks OpenAI to the Anthropic mount; upstream answers
Anthropic shape; the **client gets OpenAI shape**. The response shapes differ, so the translation is
observable on the answer:

```yaml
[[plugins.translate.rules]]  # provider="anthropic" inbound="openai-chat-completions"
upstream: { body: '{"role":"assistant","content":[{"type":"text","text":"Tokyo"}], …}' }   # Anthropic out
expect:   { body: '"choices"' }   # client sees choices[0].message.content = "Tokyo" (OpenAI)
```

**② No rule → byte-faithful passthrough** — translation is opt-in (`no_rule_is_a_byte_faithful_passthrough`).

**③ A verdict, before dialing.** Cross-provider isn't magically lossless — the target adapter
**assesses** the call first, and the gaps become a verdict (asserted via the `translate.verdict/v1`
extension — the same generic matcher as usage):

| Verdict | When | What happens |
| --- | --- | --- |
| `Proceed` | exact fit | translate + forward |
| `ProceedWithDegradation { gaps }` | soft gap (emulable) | forward, loss **audited** |
| `RejectAndFallBack { reason }` | hard gap (inexpressible) | **reject 422 BEFORE the dial** |

In the spike, `response_format` is the divergence: an OpenAI→Anthropic call asking for `json-object`
*degrades* (emulable by prompting); one asking for a strict `json-schema` is *rejected* (a schema
can't be enforced) — and the reject test proves **no forward happens**.

**④ Frozen replay** — the whole plane over a *real recorded* Anthropic answer
(`cassette_translation_over_a_real_anthropic_answer`).

Each is a real test in [`tests/chapter_8_translation.rs`](../tests/chapter_8_translation.rs); the
same-provider lossless suite is [`tests/wire_roundtrip.rs`](../tests/wire_roundtrip.rs).

> **⭐ Feature — universal API *with fidelity accounting*.** Routers translate lossily and silently;
> this one emits a verdict (and rejects before wasting an upstream call on something it can't express).

### The concepts behind it

**N adapters, not N².** Each format converts only to/from the canonical shape, never pairwise. The
rule that keeps it honest: **same-provider roundtrip is lossless** (`wire → Unified → wire` identical).
So adding a provider is "make its roundtrip suite pass," not "thread branches through the gateway."
`UnifiedCall` is a *semantic core* (messages, max_tokens, tools, response_format — real, not an LCD
toy), not a universal object — the default path stays native passthrough; the intermediate is
materialized **only** at the format boundary.

**`translate` is a true plugin** — two halves over two *generic* core planes, coordinating through a
plugin-local `TranslateDirective{from,to}` the core never sees:

```mermaid
flowchart LR
  inb["inbound body<br/>(OpenAI)"] --> tp["translate: parse → UnifiedCall → serialize(target)"]
  tp -- "RewriteRequest{set_body}<br/>(same action credentials uses for headers)" --> eff["⚡ EFFECT forwards the rewritten body"]
  eff --> ans["upstream answer<br/>(Anthropic)"]
  ans --> rt["ResponseTransformer (generic plane)<br/>parse(target) → UnifiedResponse → serialize(client)"]
  rt --> cli["client gets OpenAI shape"]
```

### What you can build right now

✅ One client format → many providers (OpenAI ⇄ Anthropic here) ·
✅ a verdict that rejects an inexpressible call *before* the dial ·
✅ degradations audited, not silent ·
✅ add a provider by passing its roundtrip suite (N, not N²) ·
✅ no rule = untouched passthrough.

---

## Part 2 — under the hood

### Both halves ride generic seams — the core names no format

- **Request side** (`src/plugins/translate.rs`): `from_adapter.parse_request` → `to_adapter.serialize_request`
  → emit `RewriteRequest { set_body }` — the *same* generic outbound-rewrite `credentials` uses for
  headers. `serve` forwards `ctx.request` byte-for-byte; it serializes nothing. (Adding
  `RewriteRequest{set_body}` was a *conscious* core change the `frozen_enums` guard forced — a
  mechanism, not a feature leak.)
- **Response side** (`core/runtime/effector.rs`): the plugin contributes a `ResponseTransformer`
  (`applies` + `transform`); `serve` buffers the answer, runs whatever applies, delivers the result —
  *without naming translation*. Post-effect still observes the **raw** upstream answer, so
  usage/recording stay faithful.

Both use the **same `WireFormatAdapter` registry** that `resolve`/`usage` already use, fetched from
services and held by the plugin — never by `serve`.

> **Honest scope — streaming is the hard part.** A transform currently **buffers** the answer
> (unary-first); `TODO(streaming-transform)` is converting SSE events on the fly (OpenAI ⇄ Anthropic
> chunk-by-chunk, no buffer). When no transformer applies, the path stays fully streaming. This is
> the chapter where the *concept* is simple and the *implementation* is genuinely hard — and the
> place the spike is most honest about what's stubbed.

### The map

| Piece | In the spike |
| --- | --- |
| `UnifiedCall`/`UnifiedResponse` (intermediate) | `domain/unified.rs` |
| Per-format parse/serialize + `assess` | `wire/{anthropic,openai}.rs`, `wire/format.rs` |
| Generic outbound body rewrite | `RewriteRequest{set_body}` (`core/runtime/action.rs`) |
| Generic response-transform plane | `ResponseTransformer` (`core/runtime/effector.rs`) |
| Conversion + directive/verdict (plugin-local) | `src/plugins/translate.rs` |
| Same-provider roundtrip suite | `tests/wire_roundtrip.rs` |

## From spike to production

| Stubbed / open | Production build / decision | Behind the seam |
| --- | --- | --- |
| transform **buffers** (unary-first) | **streaming transform** — SSE event-by-event re-serialization, no buffer (the hard part) | the `ResponseTransformer` plane |
| `translate` declared by config | **design Q: auto-materialize translation** — when `fallback`/`otel` need a format converted, the converter is created *by dependency*, not hand-declared (like a capability the composer fills). NOT yet decided — it changes the plugin model | the plugin/composer seam |
| a few fields, two adapters | the full capability matrix + more providers (Gemini, Bedrock) | each adapter's `assess` + roundtrip suite |
| — | a **config-defined** partial translation for an unmodeled provider | the adapter registry |

**The architecture consequence.** Translation lives entirely in a plugin over two generic planes —
the core gained one generic field (`set_body`) and one trait (`ResponseTransformer`), both reused by
other features (credentials, sanitize). A wire team adds providers by passing roundtrip suites; the
genuinely hard streaming work is contained to the transform plane, touching nothing else. The open
question — auto-materializing converters by dependency — is flagged, not silently decided.

## Next

The same Unified intermediate powers **observability** — map a canonical call onto an OpenInference
span and export it, one mapping for every provider: **[Chapter 9 — OTEL →](09-otel.md)**.
