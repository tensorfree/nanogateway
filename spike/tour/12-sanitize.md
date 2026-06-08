# Chapter 12 — Sanitize

[← Tour home](README.md) · Prev: [Fan-out](11-fanout.md) · Next: [Tool / MCP governance](13-mcp.md) · **Tests:** [`tests/chapter_12_sanitize.rs`](../tests/chapter_12_sanitize.rs)

> `usage`/`recorder` *observe* the delivered answer (post-effect). Sanitize must *change* it — so it
> rides the response-**transform** plane (the same seam translation used), running **before** delivery.

## Intro

**What we look at.** Rewriting the answer before the client sees it — redact PII — while preserving the
**raw** answer so billing/usage stay faithful.

**Concepts introduced:** the difference between a **transformer** (changes the delivered bytes) and a
**post-effect observer** (sees them, too late to change) — and that a transform can emit a **trace**
without becoming an observer.

**Why it matters (architecture + product).** **Product:** DLP / PII redaction is table-stakes
enterprise governance. Architecturally it's the proof the Ch8 response-transform plane is *generic* —
a second, unrelated user (redaction) rides it with no new machinery, and the raw-vs-delivered split
keeps cost honest.

---

## Part 1 — what it does

### Start from the scenarios (this is the product)

**① Redact before delivery, and trace it.** An email in the upstream answer is replaced with
`[REDACTED_EMAIL]` before the client sees it; a `sanitize.trace/v1` records the policy + count:

```yaml
[plugins.sanitize]   # policy defaults to "pii-redaction"
upstream: { body: '{"choices":[{"message":{"content":"Alice is at alice@example.com"}}]}' }
expect:
  body: '[REDACTED_EMAIL]'                                       # the client gets the redacted answer
  extension: { kind: "sanitize.trace/v1", value: { policy: "pii-redaction", redactions: 1 } }
```

**② A clean answer passes through, `redactions: 0`** — the sanitizer is honest about doing nothing,
not silently absent (`a_clean_answer_passes_through_with_zero_redactions`).

Each is a real test in [`tests/chapter_12_sanitize.rs`](../tests/chapter_12_sanitize.rs).

> **⭐ Feature — redact the answer, and redaction reaches export too.** The client sees the redacted
> bytes; the post-effect plane (usage / cost / otel / audit) sees the **SAFE view** — redacted, but in
> the provider's wire-format so the parsers still work. PII never reaches export, even when a
> format-changing transform (translate) is in the same chain.

### The concept: transform vs observe (the three views)

```mermaid
flowchart LR
  ans["upstream answer<br/>(contains alice@example.com)"] --> tee{{tee}}
  tee -- "DELIVERED: every transform" --> tr["translate → sanitize redact"]
  tr --> cli["client gets translated + redacted bytes"]
  tee -- "SAFE: only redacting transforms<br/>folded over raw (provider format)" --> post["post-effect: usage / cost / otel / audit<br/>see redacted, parseable bytes"]
```

A post-effect plugin sees the answer *after* delivery — too late to change it. A **transformer**
rewrites the bytes the client receives. `serve` buffers the answer, runs the transform plane, and
produces three views (R2): **delivered** (every transform, for the client), **safe** (only the
*redacting, format-preserving* transforms folded over the raw provider bytes — for post-effect, so PII
is gone but the format the usage/unified parsers expect is intact), and **raw** (used only when
nothing transformed). The old design fell back to raw for post-effect whenever a format-changing
transform was present — leaking PII to export; the safe view closes that. (The first cut is a
deterministic PII redactor, a compiled regex; an LLM sanitizer would run later as a *managed
sub-call*, like the fan-out judge.)

### What you can build right now

✅ Redact PII from answers before delivery · ✅ a per-call trace (policy + count), assertable generically
· ✅ redaction reaches post-effect/export (the safe view), provider format preserved for parsers · ✅
opt-in by config (policy knob).

---

## Part 2 — under the hood

The response-transform trait (in `core/runtime/effector.rs`) gained an optional **trace** return, so a
transform can record what it did on the observe seam without *being* an observer:
`transform(ctx, response) -> (CollectedResponse, Option<Arc<dyn ContextValue>>)`. `serve`'s transform
plane records any returned trace as an Extension (`sanitize.trace/v1`), then spawns post-effect on the
**raw** answer. Translation returns `(translated, None)`; sanitize returns `(redacted, Some(trace))` —
**one** plane, two users.

### The map

| Piece | In the spike |
| --- | --- |
| Response-transform plane (with trace) | `core/runtime/effector.rs` (`ResponseTransformer`) |
| Plane runner + trace recording | `gateway.rs::transform_and_serve` |
| Deterministic PII redactor + `sanitize.trace/v1` | `src/plugins/sanitize.rs` |

## From spike to production

| Stubbed / open | Production build | Behind the seam |
| --- | --- | --- |
| response-side regex (email) | **bidirectional DLP** — inspect/redact request *args* (pre-dispatch) *and* the answer (the field does both; we do answer-only) | a pre-dispatch guard + the transform plane |
| deterministic redactor | an **LLM sanitizer** — a *managed sub-call* that rewrites the answer (governed + billed) | a `Selector`-like managed dispatch |
| email only | phone / secrets / custom patterns, named-entity detectors (Presidio-style) | the policy knob in `sanitize` |
| buffers the answer | **streaming** redaction (shares Ch8's `TODO(streaming-transform)`) | the `ResponseTransformer` plane |

**The architecture consequence.** Sanitize cost a single plugin on a plane that already existed — the
proof the transform seam generalizes. Production DLP (more patterns, an LLM sanitizer, pre-dispatch
arg inspection) is policy/plane work, not engine work; the raw-vs-delivered split that keeps billing
honest is structural, not per-policy.

## Next

The central architectural wager: a **tool call** governed by the *same* engine as an LLM call —
authz, CEL, dispatch, all reused, core unchanged: **[Chapter 13 — Tool / MCP governance →](13-mcp.md)**.
