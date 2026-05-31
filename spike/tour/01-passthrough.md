# Chapter 1 — Passthrough

← [Back to tour](README.md) · Next: [Auth](02-auth.md)

> The honest minimum: front your LLM provider with one line of config, change
> nothing in your app — and get something no other gateway gives you: a way to
> **validate the gateway's decision before you ship it.**

## One line to adopt

You have an app calling Claude with the Anthropic SDK and your own key. Point it
at the gateway — change **one line**:

```python
client = anthropic.Anthropic(
    api_key="sk-ant-…",                                          # your own key, unchanged
    base_url="https://tensorzero.acme.com/v1/proxy/anthropic",   # ← the only change
)
client.messages.create(model="claude-haiku-4-5", max_tokens=100,
                       messages=[{"role": "user", "content": "hi"}])
```

The SDK does exactly what it always did; it just aims at a different host. Your
code, your tests, your retries — untouched.

## What you get: a faithful relay

The gateway fronts the provider — your app addresses it *as if it were
Anthropic*. It reads the provider from the path (`/v1/proxy/**anthropic**/…`),
forwards the request to `api.anthropic.com` with the body and headers exactly as
received, and streams the answer straight back — a single JSON body, or SSE
chunks if you asked to stream. It passes your headers and body through unchanged —
it doesn't rewrite the call.

It does *read* a little — the **path** (which provider) and, from the body, the
requested **model** (a cheap extraction, not a translation: the body is relayed
untouched). What it does **not** do is *translate* — no format conversion, no
materialized `UnifiedCall` — and it counts no tokens (that needs the response).
See [Part 2](#what-the-gateway-reads--extract-vs-translate).

That's table stakes, and it's the floor: a gateway that can't relay *cleanly* —
every header, your key, the SSE framing — has no business doing anything fancier.
Chapter 1 clears the bar.

## Config that grows with you

Going live is **one table**:

```toml
# config.toml
[providers.anthropic]      # public Anthropic, all defaults
```

You name the provider; the code already knows its host, transport, and SDK
paths. Naming it is what makes `/v1/proxy/anthropic/…` exist — no provider, no
route.

Need to re-host it — a corporate proxy, a PrivateLink endpoint, a self-hosted
Anthropic-compatible backend, a CI mock? Add **one key**. Same syntax, and your
app's `base_url` doesn't change — the swap is transparent:

```toml
[providers.anthropic]
base_url = "https://vllm.internal/v1"    # re-host in place; the SDK never knows
```

**Code ships the defaults; config overrides only when you need to.** That's the
pattern for everything in this system — each later chapter adds one more line to
this same file.

And that file is **live**: change it and the gateway re-composes — swapping only
the plugins that changed and applying it atomically, no restart, with requests
already in flight finishing on the version they started under. That isn't a
bolt-on; it's the day-one shape of the gateway, and it's *why* a static config is
just the boring case of the same machinery
([Part 2](#hot-reload--layer-granular-day-one)).

---

## ⭐ The differentiator — validate your gateway *before* you ship

Here's the part nobody else has. The gateway's core is one function:

> **`evaluate(request)`** → the **Action** the plugin chain produces — today just
> two, `Reject` or `Forward` — plus the **chain**: the request's evaluated path
> through the plugin DAG.

That is **the exact code the running gateway executes** — there is no test
double. The HTTP server is just `evaluate` + *execute that Action*, behind a
socket. So a test doesn't simulate anything: it **calls the same `evaluate`** and
asserts what comes back — no server, no network, identical code path.

**Two Actions today — an open set by design.** `Reject` and `Forward` are the
*entire* vocabulary a baseline reverse-proxy gateway needs, and a large class of
production traffic never needs more than that. But the set is open: later surfaces
add Actions that aren't "answer this request" at all — e.g. a managed-agent
runtime can *cancel an in-flight agent session* at the vendor, an out-of-band
action the gateway issues rather than a reply it returns. What stays constant is
the *shape* — **a decision is a value the chain returns, never a side effect it
performs.** That's exactly what makes it trivial to mock and test: you assert the
returned Action, and the executor that performs it is the only thing that ever
touches the network.

```yaml
# scenarios/chapter-1/passthrough.yaml — { request } → expected decision
scenarios:
  - name: wrong provider → 404
    request: { method: POST, path: /v1/proxy/nope/v1/messages }
    expect:  { reject: 404 }
  - name: valid → forward to the real upstream
    request: { method: POST, path: /v1/proxy/anthropic/v1/messages }
    expect:  { forward: { host: api.anthropic.com, path: /v1/messages } }
```

> ## **No other gateway ships this.**
> Envoy's route-check tests **routes**. OPA/Cedar test **policy decisions**.
> KrakenD has integration specs. **None** lets a customer write a scenario suite
> that validates the **entire gateway decision — routing *and* governance —** on
> a config change, by running the *real gateway code* with no server stood up.

You test at **the level you need** — and it's the *same* code underneath, so the
levels stack: a pass low down means something higher up.

**1 · No server — `evaluate`.** The most precise level — it hands back the full
**decision trace**: every stage's **Action**, in order, not just *which* middleware
ran but *what each one decided*. In Chapter 1 the chain is two steps — it begins by
**resolving** the target and ends by **forwarding** it:

```
resolve → Resolve{ provider: anthropic }   // ingress: what is this call for?
relay   → Forward { api.anthropic.com }     // dispatch: the terminal Action
```

Here's the split that matters. **A client** only cares about the last line —
*did it forward, or reject?* — and asserts that. **We** assert the *whole trace*:
that the chain began by resolving the right provider, that nothing slipped in
between, that it ended in `Forward`. A far deeper test than a client needs — and
it's the same `evaluate`, no server, no network. (It's also the gateway's
per-request work, so it's what the overhead bench measures.)

```rust
let d = gw.evaluate(request).await;
// d.steps  == [ resolve → Resolve{anthropic}, relay → Forward{…} ]  ← the full chain (WE assert)
// d.action == Forward{…}                                            ← the terminal (clients assert)
// d.chain  == [ resolve, relay ]                                    ← just the middleware names
```

In the scenario suite (YAML), that's the same split — `forward:` is the client's
check, `actions:` is ours:

```yaml
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }    # what a CLIENT asserts
  actions:                                                     # what WE assert — the full chain
    - resolve: { provider: anthropic }
    - forward: { host: api.anthropic.com, path: /v1/messages }
```

**2 · Real HTTP server, mocked execution.** Boot the actual axum server and drive
it over a socket (or call `serve` directly) — but hand it a **mock forwarder** so
Actions don't really execute: it returns a canned response and records what was
dialed (a rejected request dials nothing). You exercise the *whole* path — parse,
route, evaluate, execute — and probe the system's behaviour and limits **without
ever touching the network**.

```rust
let response = gw.serve(request, &RecordingForwarder::…).await;   // full path, no network
```

**3 · Full path — a real upstream, or a cassette.** Swap in the real
`HttpForwarder` against a mock upstream (an httprecorder), or — via the `recorder`
plugin — a **cassette**: record real model calls once, replay them
deterministically forever (next section). This is where the actual `Forward` is
exercised.

**4 · The transport on its own.** The forwarder lives behind a seam (the
`Forwarder` trait), so the network component — pooling, TLS, retries, timeouts —
*can be* its own unit, tested in isolation with no chain stood up at all. (The
spike doesn't ship such a test yet — and those controls aren't built; the seam is
what makes them a self-contained job, not a core change.)

(The scenario suite just loops levels 1–2 over the YAML above — it adds no code
path of its own.)

**Record & replay real model calls — now a *feature*, not a side-car.** There's no
`enable` list anywhere: `resolve` + `relay` are the automatic floor, and a plugin
is **on because its config block exists**. So you turn the recorder on by adding
its block — which also picks the cassette **backend** (`memory` | `filesystem`):

```toml
# config.toml — passthrough + record/replay
[providers.anthropic]

[plugins.recorder.backend]   # this block IS the on-switch — no `enable = [...]`
kind = "filesystem"          # the cassette backend (an interface; S3/DB slot in here)
dir  = "./cassettes"
```

Then send a request with a `tensorzero-vcr: <id>` header and the `recorder` plugin
joins the chain: the first time it forwards to the real model and **tees the raw
response** into a cassette (keyed by the id + a hash of the request); the next time
it serves that recording as a Shortcut and **never dials the upstream** — the
chain's terminal Action flips from `Forward` to `FetchRecording`, provably (the
dial count stays at one). No header → the recorder is a no-op; the call is a plain
passthrough.

This is a big deal, and it's the plugin architecture paying off. Testing LLM apps
against recorded provider calls is something today's nanogateway (and TensorZero)
do with a **separate proxy binary** — an internal tool, awkward to run, a source
of recurring pain. Here record/replay is *just another plugin on the same chain*,
so it ships as a **product feature of the gateway you already run**: record once
against the model, replay deterministically in CI, on the same binary your traffic
flows through — no second stack, no separate harness (raw bytes, no parsing —
unary *or* SSE, replayed chunk-for-chunk). The plugin model is what turns an internal testing hack into something
you can hand to customers.

**Hot reload — validate the *new* config.** A config change re-composes the chain
(swapping only what changed) and applies atomically. "Ship a new config" → re-run
the suite against the updated gateway: flip `base_url` and the same request
forwards somewhere new — proven inside and out, before it reaches production. (The
mechanism — Layer-granular, state-preserving, and why it must be day-one — is
[in Part 2](#hot-reload--layer-granular-day-one).)

---

## What you can build right now

- ✅ Call any Anthropic model through the gateway with your own key — a working
  drop-in proxy, integration cost: one line.
- ✅ Re-host transparently — corporate proxy, PrivateLink, self-hosted backend,
  CI mock — without touching the app.
- ✅ Stream the response straight through — unary JSON or SSE, relayed chunk-by-chunk
  without buffering the body.
- ✅ Ship config changes with confidence — the scenario suite gates every one.
- ✅ Change config **live** — flip a provider, re-host, add a plugin — with no
  restart and no dropped in-flight requests.
- ✅ Record real model calls and replay them deterministically in CI — built into
  the gateway (a `tensorzero-vcr` header), no separate test harness.

*(Curious how it works? `src/gateway.rs` is the gateway — `evaluate` (the chain)
and `serve` (chain + execute); `src/server.rs` is the axum server that `main`
boots (just `serve` behind a socket); `src/core/transport/forward.rs` relays. But
you don't need to read them to use it — that's the point.)*

---

## Part 2 — Under the hood: what happens when a request arrives

*Everything above was the **what** — what passthrough gives you and why the
validation story is unique. This part is the **how**: the one mechanism every
request flows through, and a map back to the [design docs](../../design/abstractions-v3/README.md)
where each piece is specified. If you only want to **use** the gateway, stop at
Part 1. If you want to **extend** it — every later chapter does — read on.*

### The one mechanism: a chain the gateway *builds* per request

The gateway has exactly one structural invariant: **it is a Pipeline of
Middlewares.** Each runs at a named **Stage**, reads typed inputs, and produces
**Actions** — no special-case code paths (auth, routing, rate-limiting,
translation, even the dispatch are all just Middlewares at Stages; see
[Behavior → the single invariant](../../design/abstractions-v3/behavior.md#the-single-invariant-the-middleware-chain)).

But the word that carries the weight isn't *Pipeline* — every proxy has one. It's
***which***. Config isn't a list of steps; it's a **Capability DAG of plugins**,
and **the gateway evaluates that DAG against each request** — resolving *which*
Middlewares it needs into a concrete path and the Action sequence they produce,
then runs them. The chain is *constructed per request*, not a fixed filter list
every call walks and short-circuits through. In Chapter 1 the only input that
shapes it is the **path**, so the composition is `[resolve, relay]`. So every
request is two steps: **compose, then run.**

```
POST /v1/proxy/anthropic/v1/messages
  │
  ▼  COMPOSE              which middlewares does THIS request need?  → [resolve, relay]   (later: [resolve, auth, …, relay])
  │
  ▼  RUN · Ingress    `resolve` → Action: Resolve { provider: anthropic, model: None }  (ctx.upstream set)
  ▼  RUN · Dispatch   `relay`   reads ctx.upstream →
  │                     ├─ resolved → Action: Forward { api.anthropic.com }   ← terminal
  │                     └─ none     → Action: Reject  { 404 }                 ← terminal
  ▼  serve            executes the terminal Action against the network
```

Match the words to the design vocabulary: **Stage**, **Middleware**, **Action**,
**Pipeline** are the [Behavior](../../design/abstractions-v3/behavior.md) concepts;
`Resolve` / `Forward` / `Reject` / `FetchRecording` are **Actions**
(`core/runtime/action.rs`). Resolution lives in ONE place: `resolve` (Ingress)
decides *where*, `relay` (Dispatch) only dials — a DAG-enforced dependency
(`relay` requires the `upstream-resolved` Capability `resolve` provides).
The composition is [resolved per call](../../design/abstractions-v3/behavior.md#pipeline-composition-is-per-call-resolved-not-universal),
not universal — the recorder, for one, joins as `[resolve, recorder, relay]` and at
`Stage::PreDispatch` produces a terminal `FetchRecording` on a cassette hit, so
`serve` never reaches `relay` and never dials.

**This dynamic construction is the whole game.** A classic proxy has a *static*
filter chain; ours **computes** the chain from the request. Chapter 1 varies it
only by path, so the payoff looks small here — but the inputs widen fast.
[Chapter 2 — Auth](02-auth.md) already lets the chain depend on config and
credentials (one rule vs two, `any` vs `all`, global vs per-provider). The deepest
form — the chain depending on **who is calling**, so the *same* request takes a
shorter or longer path once identity and roles resolve (a super-admin skipping a
rate limit, say) — is what **Chapter 3** is about. Proving the construction is
genuinely dynamic — that the resolved chain really changes with the request — is
exactly what those chapters test.

### What the gateway reads — extract vs. translate

`resolve` reads two things off the request: the **provider** (from the path) and
the **model** (from the body — the top-level `model` field the LLM wire formats
share). Both land in the `Resolve{provider, model}` action and in context, so the
rest of the chain can use the model (Chapter 2's auth keys on it; later, routing
and pricing). Crucially this is an **extraction, not a translation**: `resolve`
*reads* the model; it never converts formats or materializes a `UnifiedCall`, and
**`relay` forwards the body byte-for-byte.** "Byte-blind" means *no translation
layer* — not *no reading*.

The line we don't cross in Chapter 1 is **translation** (cross-format / cross-model
rewriting, the `UnifiedCall` boundary — its own chapter,
[Targets & translation](../../design/abstractions-v3/targets.md)) and **token
usage**, which lives in the *output*: an `Enrichment` Middleware at the
`ResponseStream` Stage (`extract-usage`) reads the reply as it streams back — a
response-side read, so it comes later. Request-side (model) now; response-side
(usage) when the response chapter lands.

### Why the differentiators aren't features — they're consequences

The two things [Part 1 called out](#-the-differentiator--validate-your-gateway-before-you-ship)
— validate-before-ship and record/replay — we did **not** build as features. They
*fall out* of the mechanism, which is why no proxy-shaped gateway has them:

- **`evaluate` is the gateway's decision with no side effects.** A Middleware
  reads typed inputs and returns Actions; a Reactive Action doesn't touch the
  world until `serve` executes it. So a test runs the *real* chain and asserts the
  terminal Action + the path — no server, no network. The whole runtime is shaped
  as `fn(state) → Action` precisely so this holds ([Behavior, testability](../../design/abstractions-v3/behavior.md#open-questions)).
  The scenario suite is that call in a loop — it is the production code path, not a
  simulator.
- **Record/replay is just a Middleware that can end the chain early.** Because any
  Middleware may produce a *terminal* Action, the recorder produces `FetchRecording`
  and the chain stops there — the core has no "replay mode," record/replay is a
  Layer like any other. That's why **LLM CI testing is a capability of the gateway
  you ship** (F35 in [FINDINGS](../FINDINGS.md)), not a separate binary bolted
  alongside it.

**When new differentiators get introduced** follows from this: Chapter 1 ships the
engine + one Layer (`relay`) + the two capabilities the engine makes *free*. Every
later chapter adds **Layers** — auth, credentials, rate-limit, routing,
translation — and each new differentiator (honest cross-model translation, fidelity
accounting, auto-routing) arrives the same way: a Layer that reads typed inputs and
produces Actions. The engine never moves.

### Why the engine never moves: the frozen core

That last claim is load-bearing, so it's enforced, not promised. The Pipeline
runtime and transport live in **`src/core/`** — it knows `Stage` / `Action` /
`Capability` and **never names** `anthropic` or `recorder`. Adding a plugin is one
new file that self-registers (`inventory`); the core doesn't change. A guard test
greps `src/core/` and fails if it ever names a concrete plugin or provider
([CORE.md](../CORE.md)). This is the structural answer to the **"god crate"** — the
failure mode where every feature must edit the same core files
([what's narrow](../../design/abstractions-v3/whats-narrow.md)).

It also maps onto the product's central reframing — [mission control, gateway is
*one component*](../../design/abstractions-v3/product.md#the-product-is-mission-control-the-gateway-is-one-component).
**Config is the Control plane's expression; the gateway is the Data plane that
*reads* it.** A gateway is built *from* config via a factory and hot-swapped on
change — `main` does exactly this (`src/server.rs`). And because every Action
carries its [delegation source](../../design/abstractions-v3/behavior.md#action),
nothing the gateway does is silent — the audit trail is structural, not a log line.
Chapter 1 only exercises the implicit "relay" delegation; the chain that records it
is already the real one.

### Hot reload — Layer-granular, day-one

Config isn't a list of steps — it's a **Capability DAG of plugins** (`provides` /
`requires`). Two things evaluate that DAG: **per request**, the gateway resolves it
(against the route, then the identity) into a concrete middleware path and the
Action sequence it produces; **on a config change**, an event *re-resolves* it into
a new composition **version**. Config arrives as an **event stream** from a
`ConfigManager` — and a static config is just *a stream of length one* (a file
emits one event at boot; a watched file or control plane emits more). No separate
"static" code path.

The **committed model is Layer-granular**: a config change re-resolves the DAG into
a new composition *version*; only the plugins that *changed* are re-instantiated,
the rest keep running *with their state* (rate-limit counters, breakers, pools, the
recorder's store); versions coexist (MVCC, like a database) so an in-flight call
finishes on the version it entered; removing a Layer **drains** its calls before
release; and a config that fails to resolve **fails the swap** — the old version
stays serving, never half-loaded.
([properties.md → hot reload, Layer-granular](../../design/abstractions-v3/properties.md#hot-reload--layer-granular-no-restart).)

That is *why it has to be day-one*: bolt reload on later and you retrofit the whole
config plane **and** the call lifecycle — versioned compositions, in-flight
snapshots, drain, GC, *and* per-plugin state preservation — across every feature
already shipped. Build it in first and "static" is the degenerate case; defer it
and it's a rewrite. **Doing hot reload late is the nightmare.**

> **What the spike does today (honest).** It gets the load-bearing properties
> right and is explicit about the rest:
> - ✅ **Plugin state survives a reload.** Stateful plugins hold their state in
>   shared Services; `Gateway::reload` carries those into the next generation, so
>   re-composing the chain doesn't wipe them. `hot_reload_preserves_plugin_state`
>   (`tests/chapter_1.rs`) records a cassette, reloads to a *different* config, and
>   replays with **no re-dial**.
> - ✅ **MVCC + fail-fast.** A request snapshots its generation via `ArcSwap::load`;
>   a bad config is rejected and the previous generation keeps serving
>   (`live.load().reload(..)` swaps only on `Ok`). Also covered:
>   `hot_reload_moves_the_upstream` (new config → same request decides differently,
>   inside *and* out) and the live swap over a socket in `level_3_end_to_end_over_http`.
> - ⏳ **Not yet Layer-granular.** It rebuilds *all* layer instances on reload
>   (harmless — plugin state lives in shared Services), rather than re-instantiating
>   only the *changed* ones, and there's **no explicit drain** on Layer removal
>   (just `Arc` refcount drop). Those remaining pieces are tracked in
>   [FINDINGS F39](../FINDINGS.md).

### The map — where each piece is specified

| Piece | Spec | In the spike |
| --- | --- | --- |
| The chain (Stage / Middleware / Action / Pipeline) | [behavior.md](../../design/abstractions-v3/behavior.md) | `src/core/runtime/`, [GLOSSARY §H](../GLOSSARY.md) |
| Mission control · Control/Data plane · delegation source | [product.md](../../design/abstractions-v3/product.md) | `src/config/`, `src/server.rs` |
| The frozen core / no god-crate | [whats-narrow.md](../../design/abstractions-v3/whats-narrow.md) | [CORE.md](../CORE.md), `tests/core_is_frozen.rs` |
| Hot reload (Layer-granular, MVCC; static = 1 event) | [properties.md → hot reload](../../design/abstractions-v3/properties.md#hot-reload--layer-granular-no-restart) | `src/config/`, `src/server.rs`, `tests/chapter_1.rs` |
| Record/replay as a capability of the gateway | F35 in [FINDINGS.md](../FINDINGS.md) | `src/layers/recorder.rs`, `src/cassette.rs` |

## The floor is solid — now we build

That's the whole foundation: a clean relay, a frozen engine, a decision you can
assert before you ship, and record/replay built in. Everything from here is
**additive** — each capability is one more plugin on the *same* chain, and the
engine never moves. We're not patching gaps; we're stacking features on a base
that holds.

First up: the gateway still forwards your app's **own provider key**, and it
doesn't yet know *who* is calling. So the first plugin we add is **auth** — name
who may call, and (next) let the gateway hold the upstream credential itself so
the caller never sends the provider key at all.

That's **[Chapter 2 — Auth](02-auth.md).**
