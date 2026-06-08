# Spike — what it achieves, what it tests, *how* it tests it

A faithful reading of the spike against the v3 design docs. For every load-bearing
commitment: **what** is demonstrated, **the code** that demonstrates it, and **how
it's tested**. Honest about what's stubbed.

The spike is built chapter by chapter (see the **[tour](tour/README.md)**). Each
chapter adds **one plugin** to the *same* engine — and the headline claim is that the
engine (and the test harness) never change to absorb it. **Eighteen chapters are green:**
passthrough (`relay`), auth, delegation, credentials, usage, pricing, timeout, translation,
OTEL, fallback, fan-out (best-of-N / first-of-N), sanitize, **tool/MCP governance**, **audit**,
**rate-limit**, **multi-provider usage**, **guard**, and **tags** — the mid-stack ones ride a
generic **dispatch kernel** (`run_attempt`) the engine grew to own re-dispatch + fan-out, *without*
`serve` learning a single product name (see `BOUNDARY-CHAPTERS.md`). Chapter 13 is the
architecture's central wager — a tool call governed by the **same** authz engine, CEL, and
`Forward`/`Forwarder` seam as an LLM call — and Chapters 14–15 cash it in: **audit** assembles one
replayable record per call (both chains) on the dormant `AUDIT_EMIT` seam, and **rate-limit** runs
the literal falsification test (the *same* pre-dispatch middleware limits an LLM provider and an MCP
tool server, no traffic-shape branch). Chapters 16–18 are the easy siblings of the early chapters —
multi-provider usage (a second provider's accounting is one adapter method), a request guard, and
advisory cost-attribution tags. Every one is proven additive by `tests/core_is_frozen.rs` staying
green (the core gained **nothing**).

## Hardening pass (post-review)

A correctness/safety review (R1–R15, see `HARDENING-PLAN.md`) and two follow-on refactors landed
without reopening the core:

- **Delivery/safety:** ingress over-cap body → clean **413** (never a truncated forward); the
  admission slot is held to **body-EOF**, not headers (a long SSE still counts as in-flight); three
  explicit response **views** (raw / delivered / **safe**) so redaction reaches export even with a
  format-changing transform in the chain; fan-out losers' post-effects run **detached** (never delay
  the winner); a retarget rewrites the body's **model** so the wire body matches what was
  authorized/priced; upstream errors return a **generic 502** (no internal detail leaked).
- **Contracts:** `[[refine]]` can **never** drop a security keystone (`authorize`/`credentials` are
  `droppable() == false`) and an unknown drop-name fails the build; `catch_all` requires an explicit
  ungoverned-acknowledgement or the build fails; routing precedence is deterministic with
  overlapping-strategy **shadow detection**; `RoutingState` is an **open type-map** (a future
  health/cost capability is an inserted type, not a core edit).
- **Two DRY refactors the review surfaced:** a generic **CEL vocabulary** (`CelEnv::from_context` —
  one definition of `request`/`target`/`identity`, was hand-rolled in three plugins) and a shared
  **`Attribution`** value on every accounting/audit row (adding a provenance field is one edit, not
  an every-plugin change).

Still stubbed (honest): **Meter v2** (true reservation + injectable clock + async store) and a
scoped **after-auth lease plane** for per-tenant/model concurrency — both ride the provider-capacity
chapter, not the core.

## The verification surface

`cargo test` is the pass/fail signal. The default suite is hermetic, live provider tests are
`#[ignore]`, and they run the *real* gateway, not a simulator:

| Suite | What it drives |
| --- | --- |
| `src/**` unit tests | type invariants + leaf components (`domain/auth`, `domain/secret`, `domain/provider`, `domain/request`, `cassette`, `core/runtime/{services,route_table,composer}`, `wire`) — plus reload and open-Stage-axis ordering tests |
| `tests/chapter_1.rs` | passthrough across the test grid — decision, mock-executed, real-transport, record/replay, hot reload, negatives, and client-style cassette replay |
| `tests/chapter_2.rs` | auth — CEL policy over resolved Identity, management routes, paired negatives, cassette auth gating, empty-secret build failure |
| `tests/chapter_3_delegation.rs` | N-hop delegation chain — authority-on-Principal, privilege firewall, forged/malformed chains, delegated cassette |
| `tests/chapter_4_credentials.rs` | gateway-owned upstream key injection, caller credential stripping, scoped credentials, secret redaction |
| `tests/chapter_5_usage.rs` | post-effect usage extraction for unary/stream/cassette paths, async completion, mid-stream error behavior |
| `tests/chapter_6_pricing.rs` | `cost = usage x rates`, capability edge, missing-rate behavior, cassette pricing |
| `tests/chapter_7_timeout.rs` | CEL-selected deadline over target, whole-stream enforcement, paused-clock determinism, build negatives |
| `tests/chapter_8_translation.rs` | universal OpenAI API, translation verdicts, response transform, real-answer cassette |
| `tests/chapter_9_otel.rs` | Unified call/response to OpenInference-style span on the open extension seam |
| `tests/chapter_10_fallback.rs` | whole-pipeline re-dispatch, per-attempt credentials/authz/timeout, fidelity reject, no fallback after bytes |
| `tests/chapter_11_fanout.rs` | governed concurrent candidates, collect-all selection, first-success cancellation, failure trace |
| `tests/chapter_12_sanitize.rs` | response redaction before delivery, raw answer preserved for billing, sanitize trace |
| `tests/chapter_13_mcp.rs` | tool/MCP governance with same authz/CEL/forwarder as LLM traffic, including argument-level policy |
| `tests/chapter_14_audit.rs` | replayable audit record with both chains and uniform target dimensions |
| `tests/chapter_15_ratelimit.rs` | one limiter over LLM and MCP traffic; sequence harness for accumulated state |
| `tests/chapter_16_multiprovider_usage.rs` | OpenAI usage extraction added at the adapter while usage/pricing plugins stay unchanged |
| `tests/chapter_17_guard.rs` | pre-dispatch request guard and 413 behavior |
| `tests/chapter_18_tags.rs` | advisory client tags carried as `tags.value/v1` |
| `tests/wire_roundtrip.rs` | same-provider wire-to-Unified round trips |
| `tests/core_is_frozen.rs` | encapsulation grep, frozen closed enums, capability namespace guard, context-value namespace guard |

The chapter tests call the **same two functions the HTTP server runs**:
`Gateway::evaluate` (resolve the chain → terminal Action, no side effects) and
`Gateway::serve` (`evaluate`, then execute the Action against a `Forwarder`). The
forwarder is a `RecordingForwarder` mock, so no network is touched; swap in the
real `HttpForwarder` and the same test hits a live upstream. The `examples/` do
exactly that as manual smoke tests.

## Headline properties — what the spike proves at a glance

| Property | Demonstrated by | Tested by |
| --- | --- | --- |
| **The gateway is one mechanism: a Pipeline of Middlewares, composed *per request*** | `gateway.rs::evaluate`, `core/runtime/{composer,pipeline}.rs` | every chapter scenario asserts the resolved `chain` + terminal Action |
| **Decision ≠ execution — validate before you ship** | `evaluate` returns an Action value; `serve` executes it; `RecordingExecutor` vs `LiveExecutor` | `decide(config, scenario)` asserts the full Action trace with no server (`tests/chapter_1.rs`) |
| **The core is frozen — it names no plugin** | `src/core/` knows `Stage`/`Action`/`Capability`, never `anthropic`/`recorder` | `tests/core_is_frozen.rs` (greps + fails on a forbidden name) |
| **A string is not a type** | 15 string newtypes + `StatusCode`/`MaxTokens` (`domain/names.rs`); zero naked primitives | compile-time |
| **Presence enables — no `enable` list; `resolve`+`relay` are the floor** | `Gateway::from_config` + `with_floor`; `ConfigSnapshot::active_plugins` | `tests/chapter_1.rs` — a passthrough config has no `[plugins.*]` block |
| **Subtree routing — a provider owns `/v1/proxy/<name>/**`** | `domain/provider.rs::RouteMount::serves`, `providers::ProviderResolver` | `unknown_provider_is_the_only_gateway_404`, `unmodeled_subpath_still_forwards` |
| **`resolve` EXTRACTS the model (read, not translation)** | `plugins/resolve.rs` delegates to the provider's `WireFormat` via the registry | `decide_resolves_and_forwards` (+ `wire::tests`) |
| **A faithful relay — headers verbatim, body, query preserved** | `core/transport/forward.rs::Response`, `server.rs::to_axum`, the real `HttpForwarder` | `real_transport_in_process`, `real_transport_over_http`, `real_transport_preserves_method_and_query` |
| **Record/replay is a chain plugin, not a side-car (F35)** | `plugins/recorder.rs` + `cassette.rs`; terminal `FetchRecording` served by an effector; cassettes are committed text fixtures | `recorder_replays_a_committed_real_cassette` (a real Anthropic call, replayed hermetically) |
| **Hot reload — plugin-granular: rebuild only what changed, MVCC, fail-fast** | `Gateway::reload` diffs per-plugin config fingerprints, reuses unchanged instances (state and all) | `gateway::tests::reload_rebuilds_only_what_changed`, `gateway::tests::reload_moves_the_upstream` |
| **A plugin is one file (additivity) — no `Layer` trait** | `plugins/mod.rs::PluginParts`; `inventory` self-registration | structural — `recorder` landed as one file, zero core edits |

## Achievement-by-achievement map

### A — The single mechanism: compose, then run

**Achievement.** The gateway has exactly one structural invariant: it is a Pipeline
of Middlewares, and the chain is **constructed per request**, not a fixed filter
list. `Gateway::evaluate` (`src/gateway.rs`) builds an `ActionContext`, asks the
`Composer` for the route's composition, runs it through the `Pipeline`, and returns
the terminal Action + the resolved chain + the full Action trace. `serve` does the
same, then executes the terminal Action.

**Tested by.** Every chapter scenario. At the decision level the scenario pins the
terminal Action (`forward`/`reject`) *and*, when we want the deep view, the whole
chain (`actions: [resolve{…}, forward{…}]`). In Chapter 1 the only input that
shapes the chain is the path → `[resolve, relay]`; Chapter 2 makes it depend on
config and credentials (`any` vs `all` resolve to *different* chains).

### B — Decision separated from execution (validate before ship)

**Achievement.** A Middleware reads typed inputs and returns Actions as *values*; a
Reactive Action doesn't touch the world until an Executor runs it. `RecordingExecutor`
applies `ContextUpdate`s (so the chain proceeds) but records would-be Reactive/Imperative
Actions instead of performing them; `LiveExecutor` performs them. Same Middlewares
either way (`src/core/runtime/executor.rs`).

**Tested by.** The `decide` mode helper (`src/scenarios/mod.rs`) runs the
real chain and asserts the Action trace with no server and no network. This is the
differentiator: a scenario is the production code path, not a simulator.

### C — The frozen core

**Achievement.** The engine + transport live in `src/core/` and name no concrete
plugin or provider. Adding a plugin is one new file that self-registers via
`inventory`; the core doesn't change. (See **[CORE.md](CORE.md)**.)

**Tested by.** `tests/core_is_frozen.rs` walks `src/core/` and fails if any file
contains a forbidden token (a provider name like `anthropic`, or a quoted plugin
name like `"recorder"`). This is the structural answer to the god-crate.

### D — Domain model & no naked primitives

**Achievement.** Every leaf identifier is a newtype (`src/domain/names.rs`: 15
string newtypes via the `newtype_string!` macro, plus `StatusCode(u16)` and
`MaxTokens(u32)`). `Headers` is a typed multimap (`domain/request.rs`). The concept
layer never leaks implementation ([[separate-concepts-from-implementation]]).

**Tested by.** Compile-time, plus unit tests in `domain/request.rs` (header
multimap round-trips, scalar-or-array serde) and `domain/provider.rs` (route
projection, subtree matching).

### E — Config: presence enables, code ships the defaults

**Achievement.** There is no `enable` list. A plugin is on because its config block
exists — `[plugins.<name>]` (global) or `[providers.<p>.plugins.<name>]` (scoped),
collected by `ConfigSnapshot::active_plugins`. On top, `resolve` + `relay` are the
automatic floor (`Gateway::build` applies `with_floor`). A provider table with an
empty body means "all vendor defaults"; one key (`base_url`) re-hosts it. Provider
identity (host, transport, wire format, routes) is **code**, selected by the table
key — config says only *which* provider and *where* (F13/F14).

**Tested by.** Chapter 1's passthrough config is two empty provider tables and
nothing else; the re-hosting case is `gateway::tests::reload_moves_the_upstream` (flip `base_url`, same
request now forwards to the new host). Unknown provider key → a 404 naming the
known providers (`providers/mod.rs::ProviderResolver`).

### F — Subtree routing, and what counts as "modeled"

**Achievement.** A provider **owns its whole `/v1/proxy/<name>/**` subtree**: the
gateway forwards every path under it and **never validates one** — an unknown route
is the *provider's* 404, exactly like a bad key. Separately, a provider **models** a
few routes (where the gateway knows the wire format and can read the model). Modeling
is "where we can read," not an allowlist of what's served (`domain/provider.rs`,
`providers/mod.rs::strip_proxy_prefix`).

**Tested by.** `unknown_provider_is_404` (the only 404 the gateway itself makes) and
`unmodeled_subpath_still_forwards` (`/v1/messages/batches/abc` relays untouched).

### G — `resolve` extracts; `relay` relays

**Achievement.** `resolve` (`src/plugins/resolve.rs`, Stage `Ingress`) reads the
provider from the path and the model from the body — and the model read **delegates
to the provider's `WireFormat`** (a different interface than transport/routing): it
takes the resolved upstream's `WireFormatId`, looks the adapter up in the injected
`WireFormatRegistry`, and calls `extract_model`. A light read, never a full
`parse_request` into a `UnifiedCall`; the byte-blind `Passthrough` format returns
`None`. `relay` (`src/plugins/relay.rs`, Stage `Dispatch`) reads the resolved
`Upstream` from context and emits the terminal `Forward` (or `Reject`). The
dependency is DAG-enforced: `relay` requires the `UPSTREAM_RESOLVED` Capability that
`resolve` provides, so dispatch can never run without ingress resolution.

**Tested by.** `resolve_extracts_the_model` (Anthropic Messages),
`openai_embeddings_a_different_endpoint` (a non-chat endpoint, model read through
the embeddings format). The handoff is real: both executors apply
`ReactiveAction::Resolve` to `ctx.upstream`/`ctx.model` before `relay` runs.

### H — A faithful relay (the floor)

**Achievement.** `Response { status, headers, body }` carries the upstream's response
headers; `server.rs::to_axum` relays them verbatim (append, preserving repeats;
skipping any the wire can't represent rather than panicking). The body streams
through chunk-by-chunk (no buffering); the query string is preserved
(`server.rs::to_domain`).

**Tested by.** `real_transport_in_process` / `real_transport_over_http` — the real
`HttpForwarder` to a localhost mock asserts the upstream received the request
faithfully and the response (body + headers) was relayed back; and
`real_transport_preserves_method_and_query` (the verb + `?query` survive verbatim).

### I — Record/replay as a chain plugin (F35)

**Achievement.** Because any Middleware may produce a *terminal* Action, the
`recorder` (`src/plugins/recorder.rs`) produces `FetchRecording` on a cassette hit
and the chain ends there — the core has no "replay mode." The cassette key is a
SHA-256 over `(method, path, query, body)`; the store backend (`memory` |
`filesystem`) is chosen by the config block, which is also the on-switch
(`cassette.rs`). On a miss it tees the raw upstream response into the cassette
(success only); errors are never cached. This is LLM CI testing as a *capability of
the gateway you ship*, not a separate binary.

**Tested by.** `recorder_replays_a_committed_real_cassette` — a cassette of a REAL
Anthropic call (the model answered "Tokyo"), recorded once with a key and committed
under `tests/fixtures/cassettes/` as reviewable JSON text, is replayed HERMETICALLY:
the gateway serves the recorded response and dials nothing (no key, no network).
Two `should_panic` negatives prove the matcher bites (a cassette hit must not dial;
the replayed body must match).

### J — Hot reload, day-one

**Achievement.** Config arrives as an **event stream** from a `ConfigManager`
(`src/config/`); a static file is a stream of length one. `GatewayServer`
(`src/server.rs`) holds the live gateway in an `ArcSwap` and, on each event, rebuilds
from the *previous* generation via `Gateway::reload` — which is **plugin-granular**:
each plugin declares a config **fingerprint**, and reload reuses every instance whose
fingerprint is unchanged, rebuilding only what changed. State survives because the
*instance* survives (a plugin owns its own state — no side-bag). A request snapshots
its generation via `ArcSwap::load` (MVCC); a config that fails to build is rejected
and the previous generation keeps serving (fail-fast).

**Tested by** (Rust unit tests in `gateway::tests` — reload is inherently
multi-state, which the single-request grid can't model):
`reload_rebuilds_only_what_changed` (change the recorder's config → only the recorder
gets a new instance; change a provider → only `resolve` does — asserted via
`Gateway::plugin_instances`) and `reload_moves_the_upstream` (push a re-hosting
config; the same request now resolves to the new upstream — no restart).

### L — A plugin is one file (additivity); the `Layer` trait is gone

**Achievement.** There is no `Layer` runtime trait. A plugin is a `register` fn that
contributes `PluginParts { middlewares, effectors }` (`src/plugins/mod.rs`); a
Middleware carries its own `provides`/`requires` Capabilities, `stage`, and route
applicability. The Composer does a middleware-level Capability-DAG topo-sort. Adding a
plugin = a new file with an `inventory::submit!` — one `pub mod`, zero core edits.
(See **[ADDING.md](ADDING.md)**.)

**Tested by.** Structural: `recorder` is a single file (`src/plugins/recorder.rs`)
that adds a middleware + an effector without touching the engine, and
`tests/core_is_frozen.rs` guarantees the core stayed frozen while it did.

**The honest lesson (and the fix).** Early chapters grew the engine *incrementally* —
the post-effect plane (usage/pricing) was added by **editing** `stage.rs` / `pipeline.rs`
/ `context.rs`, and `usage`/`delegation` added dedicated `ContextUpdate` variants. That
is *encapsulation* (the core named no plugin) but **not additivity** (features touched
core), and only encapsulation was guarded. So the core was **completed and frozen**:
the **Stage** enum became an **open integer axis** (named constants — a new lifecycle
position is an integer, never a variant); feature *state* now rides
`ContextUpdate::Extension` + named Capabilities (`usage` was migrated off its variant);
and `tests/core_is_frozen.rs` gained `frozen_enums` — exhaustive matches that make
growing any closed core enum a **compile error**. Additivity is now *enforced*, a
separate guard from encapsulation. The core is complete; it does not change again.

### M — Structural audit: every Action carries its source

**Achievement.** Every `Action` carries a `DelegationSource` (`core/runtime/action.rs`)
— a gateway default or a customer policy — so nothing the gateway decides is silent;
the audit trail is structural, not a log line. Two governance surfaces
(`Surface::Observability` vs `Action`) mean an observability Middleware that throws is
logged and the call continues, while an action Middleware halts it
(`executor.rs::handle_error`). Chapter 1 only exercises the implicit `relay` delegation;
the chain that records it is already the real one.

## What this spike does NOT prove (honest gaps)

Called out inline as `TODO` and tracked in **[FINDINGS.md](FINDINGS.md)**:

- **`Fulfill` delivery.** Translation IS built (Chapter 8 — the `UnifiedCall` boundary,
  `TranslationVerdict`, the response-transform plane). What's still stubbed is the
  `ReactiveAction::Fulfill` terminal (serving a chain-produced typed response, e.g. a cache
  hit): it answers `501` because delivering it needs the same outbound serialization the
  transform plane already does for translation — wired when a cache plugin needs it.
- **The judge / managed sub-calls.** Best-of-N's selector is deterministic
  (`LongestBodySelector`); an LLM judge (and LLM sanitizer) — a model call configured as a
  target and run as a *managed sub-call through the kernel* — is the next boundary step.
- **`cost.total/v1` aggregation.** Fan-out bills each candidate (post-effect per candidate);
  summing them into one cost record is not yet wired.
- **Drain on plugin removal.** Reload is plugin-granular (only changed plugins rebuild;
  see §J), but a *removed* plugin's instance drops on `Arc` refcount rather than an
  explicit await-drain of its in-flight calls. The one remaining piece of FINDINGS F39.
- **Header & method fidelity edges.** Non-UTF-8 header *values* are dropped at ingress
  (`to_str().ok()`); an unmappable HTTP verb maps to `POST` rather than 405. Both are
  fine for the documented LLM surface; fixes are scoped, not core changes.
- **Production concerns.** No benchmarks, no real persistence, no backpressure. The
  transport controls (pooling, TLS, retries, timeouts) live behind the `Forwarder`
  seam but aren't built — the seam is what makes them a self-contained job.

## How to read the spike (for reviewers)

**30 minutes:**
1. **[tour/01-passthrough.md](tour/01-passthrough.md)** — the engine, the frozen core, validate-before-ship, record/replay.
2. `tests/chapter_1.rs` — a test is *write config, write a scenario, pick a level* (`decide`/`serve`/`over_http`).
3. `src/gateway.rs` — `evaluate` (the chain) and `serve` (chain + execute).
4. `src/core/runtime/{composer,executor}.rs` — DAG composition + production-vs-execution.
5. **[CORE.md](CORE.md)** + `tests/core_is_frozen.rs` — what's frozen and why.

**10 minutes:** items 1, 2, 5.

**2 minutes:** `cargo test`. All green is the spike's verification surface — the same engine the HTTP server runs.
