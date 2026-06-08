# Chapter 7 — Timeout

[← Tour home](README.md) · Prev: [Pricing](06-pricing.md) · Next: [Translation](08-translation.md) · **Tests:** [`tests/chapter_7_timeout.rs`](../tests/chapter_7_timeout.rs)

> Chapters 1–6 act on the request and the answer. Chapter 7 is the first to control the call **while
> it's in flight**: a per-deployment **deadline**, chosen by the *same CEL* authz uses (here over the
> target) and enforced at the Effect.

## Intro

**What we look at.** A per-call deadline — a fast embedding and a long `opus` completion shouldn't
share one timeout — picked by CEL over `{provider, model}`, and cutting the upstream off past it (504).

**Concepts introduced:**
- **In-flight control** — the *third* plane (after pre-effect and post-effect): governing the call
  *while it runs*. It controls **execution**, like a request **context deadline** (think Go's `ctx`).
- **`Deadline`** — a generic in-flight primitive the core owns; the plugin only sets *policy*.
- **CEL's range** — the same engine as authz, here showing comparisons, string methods, and **regex**.

**Why it matters (architecture + product).** It's the primitive **budgets** (cost cut-off) and
**streaming-cancel** reuse — proving the engine can grow an in-flight plane once and share it.
**Product:** per-model deadlines are table-stakes operational safety; doing it as CEL means the same
policy language everywhere.

---

## Part 1 — what it does

### Start from the scenarios (this is the product)

**① CEL picks the deadline per deployment.** First rule whose CEL matches the call's `{provider,
model}` wins. Asserted by *value* (the generic `extension` matcher — no timeout need fire):

```toml
[plugins.timeout]
[[plugins.timeout.rules]]  # the slow, expensive model gets more room
cel   = 'target.model == "claude-opus-4-8"'
after = "30s"
[[plugins.timeout.rules]]  # everything else on this provider: tighter
cel   = 'target.provider == "anthropic"'
after = "5s"
```

```yaml
request: { method: POST, path: /v1/proxy/anthropic/v1/messages, body: '{"model":"claude-opus-4-8"}' }
expect:
  forward:   { host: api.anthropic.com, path: /v1/messages }
  extension: { kind: "core.deadline", value: { millis: 30000 } }   # opus → the 30s rule
```

**② CEL is a real expression language — including regex.** It's the same engine as authz (Chapter 2),
so a rule can match a model *family* with `matches()`:

```toml
[[plugins.timeout.rules]]  # any opus/sonnet variant, by regex
cel   = 'target.model.matches("^claude-(opus|sonnet)")'
after = "30s"
```

> CEL here spans `==`, `in`, `startsWith`/`contains`, and **regex `matches()`** — all verified
> (`cel_regex_matches_a_model_family`). The same grammar gates authz targets, scopes credentials, and
> picks deadlines: **one policy language, everywhere.**

**③ The deadline *fires* — a hanging upstream → 504, deterministically.** This is the hard thing to
test well, and the chapter's centerpiece (below).

**④ No matching rule → no deadline → the call runs untimed** (`an_unmatched_call_gets_no_deadline`).

**⑤ A bad rule never reaches a request** — invalid CEL or a bad duration **refuses to build**
(`invalid_cel_refuses_to_build`, `bad_duration_refuses_to_build`).

Each is a real test in [`tests/chapter_7_timeout.rs`](../tests/chapter_7_timeout.rs).

### ⭐ Testing time, deterministically (the fake clock)

The deadline firing is the part most test suites get flaky. We don't — we run under a **paused
clock**:

```rust
#[tokio::test(start_paused = true)]   // tokio's virtual clock: time only advances when nothing else can
async fn a_slow_upstream_is_cut_off_at_the_deadline() { … }   // upstream NEVER responds
```

With the clock frozen and the upstream hanging, tokio **auto-advances** time to the deadline (nothing
else can progress), the Effect's timeout fires, and the gateway returns **504** — *instant,
deterministic, no real sleep, no flake.* A second test (`the_deadline_bounds_a_hanging_body_not_just_headers`)
proves it bounds the **whole stream**, not just time-to-headers. This paused-clock pattern is exactly
what the streaming-cancel chapter will reuse.

> **⭐ Feature — a fake-clock you can test against.** Deterministic time isn't just our trick; it's
> the property that lets a *customer* validate "opus gets 30s, the 31st second is a 504" with no real
> wait — the validate-before-ship discipline extended to time.

### What you can build right now

✅ Per-deployment deadlines by CEL (incl. regex) ·
✅ a 504 enforced over the whole stream, not just headers ·
✅ unmatched calls run untimed ·
✅ a build that refuses a bad rule ·
✅ deterministic time-based tests (paused clock).

---

## Part 2 — under the hood

### `Deadline` — a core in-flight primitive (mechanism), set by a plugin (policy)

This is the **third** plane of control: the pre-effect chain shapes the request, the post-effect chain
observes the answer, and **in-flight control** governs the call as it runs.

```mermaid
flowchart LR
  pre["timeout plugin (POLICY)<br/>CEL over target → Deadline"] -- "ContextUpdate::Extension(Deadline)" --> ctx["ctx.Extensions"]
  ctx --> eff["⚡ EFFECT (MECHANISM)<br/>serve wraps the dial in tokio::time::timeout(deadline)<br/>past it → 504"]
```

The primitive is a generic `Deadline(Duration)` in `core/runtime/context.rs` that rides the open
`Extensions` seam (no enum grows). `serve` (in `gateway.rs`) reads it and wraps the upstream dial in
`tokio::time::timeout` — past the deadline, a `504`. The `timeout` *plugin* computes the `Deadline`
from CEL once the model is resolved; the **core enforces** it. Mechanism and policy on opposite sides
of the seam — and the **same `Deadline`** is what `budgets` (cost cut-off) and streaming-cancel set
next.

> **Honest note.** Adding in-flight control *is* a small core addition (the `Deadline` type + the
> Effect wrapping it) — like the post-effect plane before it, it's **foundational infrastructure
> shared by several features**, not a per-feature core edit. The `timeout` plugin itself touches no
> core. (And `Program::compile` can panic on malformed CEL, so the build catches it via one shared
> `cel::compile` helper — a known library quirk handled in one place.)

### The map

| Piece | In the spike |
| --- | --- |
| `Deadline` primitive (rides `Extensions`) | `core/runtime/context.rs` |
| Enforcement at the Effect (`tokio::time::timeout`) | `gateway.rs::serve` |
| CEL-over-target policy (incl. regex) | `src/plugins/timeout.rs`, `src/cel.rs` |
| Deterministic time in tests | `#[tokio::test(start_paused = true)]` |

## From spike to production

| Stubbed / open | Production build / decision | Behind the seam |
| --- | --- | --- |
| time-only cut-off | **streaming-cancel** — abort on tokens/content mid-stream (a `CancellationToken`, the `Deadline` sibling) | same in-flight plane |
| time-only cut-off | **budgets** — reserve cost pre-effect (can block), settle post-effect | sets a `Deadline`-like primitive |
| no retry policy | **retryable / non-retryable classification** — *(design Q: fold this into the timeout chapter, per the roadmap — it pairs with the deadline and feeds fallback in Chapter 10)* | a per-rule policy alongside `after` |

**The architecture consequence.** The in-flight plane is built once here; budgets and streaming-cancel
are *policies that set a primitive the core already enforces* — no new plane, no engine change. The
deliberate open decision (retryable classification) belongs next to the deadline, not in a new
subsystem — exactly the kind of "where does it ride?" call the frozen-core discipline forces you to
make explicitly.

## Next

A deadline is the simplest in-flight control: *time*. Next the gateway speaks **one canonical LLM API
to many providers** — and confronts the genuinely hard part, streaming translation:
**[Chapter 8 — Translation →](08-translation.md)**.
