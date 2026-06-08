# Chapter 1 — Passthrough

[← Tour home](README.md) · Next: [Auth →](02-auth.md) · **Tests:** [`tests/chapter_1.rs`](../tests/chapter_1.rs)

> Front your LLM provider with one line of config — and get the thing that matters most for
> something sitting in front of *all* your AI traffic: a way to **validate the gateway's behaviour
> before you ship it**, and to **test LLM-dependent flows** without the live model.

## Intro

**What we look at.** The gateway as a faithful **passthrough**: front a provider, relay the call
byte-for-byte, stream the answer back. Plus the two things a passthrough alone can't give you and
this one does — **validation before ship** and **record/replay of real model calls**.

**Concepts introduced** (Chapter 1 is foundational — it sets vocabulary every later chapter reuses,
so it's deliberately the most concept-dense):
- the **engine** = a pipeline of **plugins**, and the one act that touches the outside world, the **Effect**;
- **WireFormat** — how the gateway peeks a request body for metadata without translating it;
- **scenarios** + the **testing modes** (`decide` / `execute`) — how you validate the whole gateway;
- **cassettes** — record once, replay forever;
- the **frozen core** — why everything after this is purely additive.

**Why it matters (architecture + product).** A gateway is table-stakes for anyone running AI in
production, and it sits in front of *all* that traffic. That forces the highest bar — and the bar
isn't "well tested", it's **validatable by the customer before deploy**. The payoff of rebuilding
from scratch is that this bar, plus record/replay, plus hot-reload, **fall out of the architecture**
rather than being bolted on — and each later capability is one more plugin on a core that never moves.

---

## Part 1 — what it does

*Product → concept → interface. We start from the scenarios that show exactly what we're doing,
then name the concepts and interfaces behind them.*

### Start from the scenarios (this is the product)

A test here is what a **customer** writes: a `config` (the TOML you'd ship) + a `scenario` (a request
+ the expected outcome). It runs the **real gateway** — no test double. Four scenarios are the spec
for this chapter:

**① Happy path** — front the provider, relay the call (and the caller's own key) verbatim.

```yaml
request: { method: POST, path: /v1/proxy/anthropic/v1/messages, headers: { x-api-key: sk-caller } }
expect:  { forward: { host: api.anthropic.com, path: /v1/messages,
                      received_headers: { x-api-key: sk-caller } } }   # the key reached the upstream untouched
```

**② The gateway's ONE 404** — an unknown *provider* (an unknown *path* under a known provider still forwards).

```yaml
request: { method: POST, path: /v1/proxy/nope/v1/messages }
expect:  { reject: 404 }
```

**③ Catch-all proxy** — opt-in `catch_all`, **no providers needed**: forward *any* unmatched path
verbatim. The whole config is one line: `catch_all = "catchall.local"`.

```yaml
request: { method: POST, path: /anything/at/all }
expect:  { forward: { host: catchall.local, path: /anything/at/all } }   # any path, byte-for-byte
```

**④ Peek the body for the requested model** — a *read*, not a translation. (`decide` asserts the
whole plan, step by step.)

```yaml
request: { method: POST, path: /v1/proxy/anthropic/v1/messages, body: '{"model":"claude-haiku-4-5",…}' }
expect:
  actions:
    - resolve: { provider: anthropic, model: claude-haiku-4-5 }
    - forward: { host: api.anthropic.com, path: /v1/messages }
```

**⑤ Write the upstream's answer, assert the round-trip** — give the scenario an `upstream:` (what the
provider returns) and assert *both* what the upstream **received** (method, path, query — verbatim)
*and* what the client **got back** (the body, relayed intact). This is the `execute` level.

```yaml
request:  { method: GET, path: /v1/proxy/anthropic/v1/models, query: "api-version=2024-01-01&limit=5" }
upstream: { status: 200, body: "ok" }                                  # ← we write the upstream's reply
expect:
  forward: { host: api.anthropic.com, path: /v1/models, method: GET, query: "api-version=2024-01-01&limit=5" }
  body: "ok"                                                           # relayed back to the client intact
```

**⑥ Record once, replay forever (a cassette)** — with the recorder configured
(`[plugins.recorder.backend]`), a `tensorzero-vcr` header replays a committed recording: the real
model's answer, **no key, no network**. The scenario names **no `upstream:`** — the cassette *is* the
upstream.

```yaml
request: { method: POST, path: /v1/proxy/anthropic/v1/messages, headers: { tensorzero-vcr: capital-of-japan },
           body: '{"model":"claude-haiku-4-5",…,"content":"capital of Japan?"}' }
expect:  { body: Tokyo, headers: { content-type: application/json } }   # the real recorded answer, replayed
```

Each is a real test in [`tests/chapter_1.rs`](../tests/chapter_1.rs) — and that's the point:
**everything the gateway does is assertable**, from the decision (resolved model, `Forward`/`Reject`)
to the wire (what the upstream received, the bytes the client got) to a frozen recording. A customer
writes hundreds of these and has them **validated in milliseconds** — the whole rule set, gated on
every config change.

> **⭐ Feature — validate-before-ship.** As far as we know, **no other gateway ships this**. Envoy
> tests routes; OPA/Cedar test policy decisions; KrakenD has integration specs. None lets a customer
> validate the **whole gateway decision** by running the real gateway code with no server stood up.

### The concepts behind the scenarios

**A provider mount → a route surface.** Going live is one table; naming the provider is what makes
its whole `/v1/proxy/anthropic/**` subtree exist (no provider, no route). The vendor's host,
transport and SDK paths are **code**, not config — config names only *which* provider (and, optional,
where to re-host it). Where the config itself *comes from* is also injected:

```mermaid
flowchart LR
  meta["meta-config<br/>(which source?)"] --> mgr["config manager<br/>File · Watched · GitOps"]
  mgr --> snap["ConfigSnapshot<br/>providers + plugins"]
  snap --> comp["compose, per request<br/>→ the plugin chain"]
```

A **File** source is read once (the static case); a **Watched** source re-reads on change →
**hot-reload**; a control-plane source streams config as events. Same seam — "static" is just a
stream of length one (the hot-reload machinery is day-one, [Part 2](#hot-reload-is-day-one)).

**WireFormat — peek, don't translate.** Each provider speaks a **WireFormat** (`anthropic-messages`,
`openai-chat-completions`, …) — the encoding that maps a provider's bytes to model-level facts. In
Chapter 1 the gateway uses it for exactly one cheap thing: **read the requested `model`** off the
body (scenario ④). That's an *extraction* — a field read — **not** a translation: `relay` still
forwards the body byte-for-byte. (Full format conversion is [Chapter 8](08-translation.md); token
usage, which lives in the *answer*, is [Chapter 5](05-usage.md).)

**The Effect — the one act that touches the world.** Every chapter hangs off this line:

```mermaid
flowchart LR
  req[request] --> pre["PRE-EFFECT<br/>resolve · auth · routing<br/><i>pure decision, no I/O</i>"]
  pre --> eff["⚡ EFFECT<br/>dial the upstream<br/><i>the one outside-world act</i>"]
  eff --> post["POST-EFFECT<br/>usage · audit · sanitize<br/><i>observe the answer</i>"]
  post --> resp[response]
```

Chapter 1 has just `resolve` (pre-effect) and `relay` (the effect). Later chapters slot plugins into
the pre- and post-effect bands — the line never changes.

**Testing modes — `decide` is *inside* `execute`.** These aren't two engines. **`execute` is
`decide` plus performing the Effect** — and `execute` is *exactly what the gateway runs in
production*: a live call is `serve` = **decide the plan, then dial**. A `decide` test simply stops
after the decision, before any network. So testing at the `decide` level runs the **real production
decision path** — there is no decision logic that only exists for tests.

```mermaid
flowchart LR
  req[request] --> d["<b>decide</b> — run the chain<br/>→ the DECISION<br/>(Forward / Reject / model)<br/><i>no network</i>"]
  d --> e["⚡ <b>+ Effect</b> — dial the upstream<br/>→ the OUTCOME<br/>(served bytes · dial · headers)"]
  subgraph prod ["execute = what serve() runs in PRODUCTION"]
    d
    e
  end
  d -.->|"a decide test asserts HERE"| da([✓ the plan])
  e -.->|"an execute test asserts HERE"| ea([✓ the outcome])
```

It's right there in the engine (`src/gateway.rs`) — `serve` (the production path) runs the decision, then performs the Effect:

```rust
pub async fn evaluate(&self, req) -> Decision               // `decide`: run the chain → the Action. NO effect.
pub async fn serve(&self, req, &dyn Forwarder) -> Response  // production: evaluate, THEN dial.

// inside serve, one dispatch attempt:
let mut attempt = self.evaluate_attempt(...).await;  // the DECISION  (the same evaluate path `decide` runs)
self.dial(&mut attempt, forwarder).await;            // + the EFFECT  (dial the upstream)
```

**`decide` — the PLAN (the decision phase, run alone).** Asserts the resolved provider/model and the
terminal `Forward`/`Reject`. No network, fully deterministic — the fastest level, the gateway's
brain. (`extracts_the_model_from_the_body`, `unknown_provider_is_the_only_gateway_404`.)

**`execute(Drive × Upstream)` — the WIRE (decide + the Effect).** The same path a production call
takes; asserts the *outcome* — served bytes, the dial, relayed headers. Two orthogonal axes —
Chapter 1 covers the whole grid:

| `execute(` Drive `,` Upstream `)` | What it proves | Chapter-1 test |
| --- | --- | --- |
| `InProcess, Mock` | the **dial** (host+path, once) — recording forwarder, no transport | `catch_all_…`, `unknown_provider_…` |
| `OverHttp, Mock` | same, but through the **real inbound socket** `main` boots | `unmodeled_subpath_still_forwards` |
| `InProcess, LocalHttp` | **real** HTTP forwarder → localhost mock: what the upstream *received* | `passthrough_forwards_…_key` |
| `OverHttp, LocalHttp` | the **full wire path** end to end | `relays_method_and_query_verbatim` |
| `InProcess, Live` | the **real provider** (key-gated, `#[ignore]`) | `passthrough_against_real_anthropic` |

**Positive *and* negative, paired.** Every guarantee gets a happy-path test *and* its behavioural
negative asserting the *specific* status (`reject: 404`, not "an error"). The gateway answers with a
status code — it never panics on a request. That the *matchers themselves* have teeth is proven once
in the harness (`src/scenarios` `matcher_teeth`), not re-litigated per chapter.

> **⭐ This is VALIDATION, not just testing.** Testing is a dev aid; **validation is a product
> stake**. A customer shipping fine-grained rules in front of all their AI traffic won't deploy them
> blind — they need to *prove* a config behaves before it's live. The scenario suite is that proof,
> and it runs the exact code the server runs.

### Record real calls, then replay them frozen

Testing code that depends on a live model is where most teams reinvent the wheel (we did, with a
standalone proxy — awkward, painful). The gateway already sits in the request path, so it solves it
once, for everyone, **as a plugin on the same chain**:

```mermaid
sequenceDiagram
  participant App
  participant GW as Gateway (recorder plugin)
  participant LLM as Real provider
  App->>GW: call + header tensorzero-vcr: my-id
  GW->>LLM: forward (first time only)
  LLM-->>GW: real answer
  GW-->>GW: tee → cassette (reviewable JSON)
  GW-->>App: the answer
  Note over App,GW: every later run with the same id →<br/>served from the cassette: no network, no key
```

```toml
# config.toml — passthrough + record/replay (the block IS the on-switch; no `enable` list)
[providers.anthropic]
[plugins.recorder.backend]
kind = "filesystem"      # the cassette backend is an interface — S3/DB slot into the same seam
dir  = "./cassettes"
```

Replay is raw-bytes faithful (unary or SSE, chunk-for-chunk), and a whole *multi-call* suite replays
deterministically in CI (proven in `cassettes_replay_a_run_the_way_a_customer_drives_it`).

> **⭐ Cassettes are a product, not just our test tool.** Every team in front of an LLM has the
> "test against a model" problem; here it's a config block on the binary you already run — record
> once, replay forever, no separate harness.

### What you can build right now

✅ Drop-in proxy to any Anthropic model with your own key (one line) ·
✅ re-host transparently (corp proxy / PrivateLink / self-hosted / CI mock) ·
✅ stream straight through (unary or SSE, no buffering) ·
✅ run as a pure **catch-all proxy** with one line (`catch_all`, no providers) — or as the governed fallback beside known providers ·
✅ validate every config change with a scenario suite (thousands of cases in ms) ·
✅ hot-reload config live (watched source) ·
✅ record real calls + replay them deterministically in CI.

---

## Part 2 — under the hood

*Part 1 was the **what**. This is the **how**, at the level of interfaces and modularity — not
implementation detail. If you only want to *use* the gateway, stop at Part 1.*

### The one mechanism: compose, then run

The gateway has a single structural invariant: **it is a pipeline of plugins**, and config is a
**capability DAG** the gateway **evaluates against each request** — resolving *which* plugins this
request needs into a concrete chain, then running them. No special-case code paths: `resolve`,
`relay`, and (later) auth/routing/audit are all the same kind of thing.

```mermaid
flowchart TD
  req["POST /v1/proxy/anthropic/v1/messages"] --> compose{"compose:<br/>which plugins does THIS request need?"}
  compose --> chain["chain = [ resolve, relay ]"]
  chain --> ingress["resolve @ pre-effect<br/>→ Resolve{ provider, model }  (sets ctx.upstream)"]
  ingress --> effect["relay @ Effect<br/>→ Forward{ api.anthropic.com }   (or Reject 404)"]
  effect --> serve["serve: execute the terminal Action against the network"]
```

A decision is a **value** (an `Action`), not a side effect — which is *why* `decide` can run the
real chain and assert the outcome with nothing dialed. Resolution lives in ONE place: `resolve`
decides *where*, `relay` only dials — enforced by the DAG (`relay` requires the
`core.upstream-resolved` capability `resolve` provides). The composition is resolved **per call**,
not a fixed filter list — that dynamic construction is the whole game, and it widens fast (Chapter 2
lets the chain depend on *identity*).

### The differentiators are consequences, not features

Validate-before-ship and record/replay weren't *built* — they **fall out** of the shape: `evaluate`
has no side effects (so a test asserts the decision), and the recorder is just a plugin that ends the
chain early with a `FetchRecording` action (so there's no "replay mode" in the core).

### The frozen core *(architecture consideration — the reason to rebuild)*

The pipeline runtime + transport live in **`src/core/`**; it knows `Stage` / `Action` / `Capability`
and **never names** `anthropic` or `recorder`. Adding a plugin is one self-registering file — the
core doesn't change. A guard test (`tests/core_is_frozen.rs`) greps `src/core/` and fails if it ever
names a concrete plugin/provider. **This is the spike's central bet:** everything in Chapters 2–18 is
added *without the engine moving* — the structural answer to the "god crate" that motivates rebuilding.

### Hot reload is day-one {#hot-reload-is-day-one}

Config is a DAG evaluated twice: **per request** (resolve the path) and **on change** (re-resolve
into a new composition *version*). Reload is **plugin-granular** (only changed plugins re-instantiate;
the rest keep running *with their state*), versions coexist (MVCC, in-flight calls finish on their
version), and a config that fails to resolve **fails the swap**. Bolting this on later means
retrofitting the whole config plane across every shipped feature — so it's built in first.

### The map

| Piece | Spec | In the spike |
| --- | --- | --- |
| Chain (Stage / plugin / Action / Pipeline) | [behavior.md](../../design/abstractions-v3/behavior.md) | `src/core/runtime/` |
| Config manager · meta-config · control/data plane | [product.md](../../design/abstractions-v3/product.md) | `src/config/`, `src/server.rs` |
| WireFormat (peek the body) | [targets.md](../../design/abstractions-v3/targets.md) | `src/wire/`, `src/plugins/resolve.rs` |
| Catch-all proxy `catch_all` | — | `src/gateway.rs` (`Evaluated::catch_all_forward`) |
| Frozen core / no god-crate | [whats-narrow.md](../../design/abstractions-v3/whats-narrow.md) | [CORE.md](../CORE.md), `tests/core_is_frozen.rs` |
| Hot reload (plugin-granular, MVCC) | [properties.md](../../design/abstractions-v3/properties.md#hot-reload--plugin-granular-no-restart) | `src/config/`, `src/gateway.rs` |
| Record/replay as a capability | F35 in [FINDINGS.md](../FINDINGS.md) | `src/plugins/recorder.rs`, `src/cassette.rs` |

## From spike to production

What this chapter stubs, and what a production build adds — each behind a **seam the spike already
proves**, so each is an independent, parallel unit of work that never touches the engine:

| Stubbed here | Production build | Behind the seam |
| --- | --- | --- |
| `HttpForwarder` (basic reqwest) | hardened upstream client — connection pooling, retries/backoff, idle-stream timeouts, HTTP/2 tuning (`TODO(prod-client)`) | the `Forwarder` trait — swap the impl, nothing else moves |
| **File** config source | a **watched / GitOps / control-plane** source streaming config events | the `ConfigSource` seam — the manager already re-composes on a new snapshot (MVCC) |
| **Filesystem** cassette backend | an **S3 / object-store / DB** backend | the `Cassettes` store trait — `recorder` names no backend |
| in-memory provider catalog (code) | same — vendor facts stay in the provider crate; a **registry/marketplace** is additive | the `Provider` trait + registry |

**The architecture consequence.** None of these is a gateway change — each is a concrete impl behind
a trait the core already depends on. A networking team can build the production forwarder, a
platform team the GitOps config source, and a storage team the S3 cassette backend **in parallel**,
each shipping independently, none able to break the engine or each other. That parallelism — and the
fact the seams already exist and are tested — is the spike's argument: the rebuild de-risks and
*decomposes* the real work, it doesn't just demo it.

## Next

A clean relay, a frozen engine, a decision you can validate before you ship, record/replay built in.
Everything from here is **additive** — one more plugin on the *same* chain. Next the gateway learns
*who* is calling: **[Chapter 2 — Identity →](02-auth.md)**.
