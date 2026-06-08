# The core boundary — what must never change

**The promise of this architecture:** adding a plugin or a provider **never edits
core logic.** That's the whole bet (see `design/notes/foundation-vs-feature`) —
the 50th feature costs like the 5th because the foundation doesn't move.

So we have to be precise about what "the core" is, and what "touching it" means
— because one thing *looks* like touching core but isn't.

## What IS the core (frozen — the plugin-architecture framework)

It is the **`src/core/`** folder, organized into frozen concerns:

- **`core/runtime/`** — the Behavior runtime: the engine (`composer` DAG +
  priority, `executor` Live/Recording, `pipeline`, `context` + `Extensions`,
  `services`, `route_table`) + the plugin contract a plugin *implements*
  (`capability`, `middleware`, `action` = `Reactive`/`Imperative`/`ContextUpdate`,
  `stage`).
- **`core/transport/`** — the wire IO: `forward` (the `Forwarder` seam + the
  real `HttpForwarder`). The inbound axum server lands here too.

Just outside the folder but equally frozen: **`config/manager.rs`** (the
`ConfigManager` trait + `ConfigSnapshot`), **`domain/`** (the shared typed
vocabulary), and the **registries** (`PluginRegistry`, `ProviderRegistry`).

**Two guards, two distinct properties** (`tests/core_is_frozen.rs`):

1. **Encapsulation** — the core *names* no plugin/provider. A grep over `src/core/`
   fails if it contains `rate-limit`, `recorder`, `anthropic`, …. The core knows
   `Stage`/`Capability`/`Action`; never a concrete name.
2. **Additivity** — the core does not *grow*. The closed core enums (`ContextUpdate`,
   `ReactiveAction`, `ImperativeAction`, `SourceKind`, `Surface`, `Category`) are pinned
   by exhaustive matches in `frozen_enums`: **adding a variant is a compile error.** So a
   feature literally cannot extend the core's shape.

These were once conflated — early chapters had encapsulation but quietly *grew* the
core (the post-effect plane edited `stage.rs`/`pipeline.rs`; `usage` added a
`ContextUpdate` variant). The fix made the core **complete**, then froze it, and opened
the seams a feature is *meant* to use instead of growing core:

- **A new lifecycle position** → a **`Stage` integer** (`Stage(750)`, or a named const).
  `Stage` is an OPEN integer axis, not an enum — picking a position is never a core edit.
- **New context state** → `ContextUpdate::Extension(Arc<dyn ContextValue>)` (type-keyed),
  read by `ctx.extensions.get::<T>()`. (`Usage` rides this, like `Cost`.)
- **A new ordering dependency** → a named **`Capability`** string.

`core/mod.rs` carries the FROZEN banner so it's visible on sight. The core is complete;
the bet is that it never changes again.

### The contracts a plugin implements (the extension axes)

The core defines a SMALL set of distinct contracts — NOT one `Plugin` trait. A "plugin" is a
`register` fn returning `PluginParts`; each field is a different axis, with a different input and a
different plane:

- **`Middleware`** (`fn(&ActionContext) -> Vec<Action>`) — *may this proceed, and how is it shaped?*
  Sees the whole context; runs on the pre/post-effect chain.
- **`Effector` / `ResponseTransformer` / `Selector`** — the execution, delivery, and reconciliation
  planes (record/replay; rewrite the answer bytes; pick a winner among N).
- **`RoutingStrategy`** (`async fn(&RoutingView) -> Option<RoutePlan>`) — *where does this call go?*
  Gets a SCOPED `RoutingView` (resolved primary + request/identity + a live-state seam), NOT the
  full `ActionContext` — so live routing state (health/cost/load) never has to be parked on the
  shared context where every other middleware would see it. The view's `state` is an **open
  type-map** (`RoutingState`, the `Services` pattern — `get::<T>()`), NOT a marker trait: a future
  health-/cost-aware strategy fetches a capability by type and a new one is an *inserted type*, so it
  lands without editing the core contract or breaking existing strategies (R11). Produces a
  `RoutePlan` (a fallback `DispatchPlan` or a `FanOutPlan`); the kernel still owns the bounded loop /
  concurrent fan-out and consumes those values exactly as before. `fallback`/`fanout` are
  `RoutingStrategy`s.
- **`AdmissionController`** (`async fn(&Request) -> Admit`) — *is this request accepted AT ALL?* Runs
  in `serve` *before the pipeline and before identity*, and an `Accepted` controller may hand back a
  **slot** `serve` holds for the request's lifetime (released on `Drop` — RAII). `concurrency` (a
  global in-flight cap) is one. This is the one thing a `Middleware` structurally CANNOT do: a
  middleware is fire-once and cannot hold a request-spanning resource (a slot, a connection).

Most of these collapse into one `fn(ctx)->Actions` middleware — but **two genuinely cannot**, and
splitting them out are the **two deliberate core additions** after the freeze:

1. **`RoutingStrategy`** — routing once *was* a middleware (`fallback`/`fanout` emitted their plan as
   a `ContextUpdate::Extension`), but a state-aware router would force live state onto `ActionContext`
   where every middleware sees it. Scoped input fixes that; the value boundary (kernel-consumed
   `DispatchPlan`/`FanOutPlan`) did NOT change — only the producer moved.
2. **`AdmissionController`** — a global concurrency cap must gate *before a request is accepted* and
   **hold a slot across the whole request**; a fire-once middleware can reject but cannot hold. So
   `serve` gained an admission step at the top + RAII slot-holding.

Both were made NOW, while cheap (two routing plugins; one concurrency plugin), because the boundary
calcifies the moment real plugins depend on it — exactly the kind of seam the spike exists to find
*before* a rebuild. Neither changed a closed core enum or named a plugin (the 4 guards stay green);
each made the core *complete* for a new extension axis. A new routing strategy or admission
controller is now additive (a file + one `register`) — the core does not change again for either.

## What is NOT core

- **Plugins** — `plugins/*` (each a plugin = a `register` fn → Middlewares + Effectors: resolve, relay, recorder).
- **Providers** — `providers/*` (anthropic, openai, github…).
- The **binary** (`main.rs`) and the **scenarios**.

## "Touching the core" = editing core *logic* — NOT packaging

This is the part that's easy to misread. When you add a plugin you write **one
new file** and it self-registers (`inventory::submit!`). In a single crate, Rust
*also* requires a one-line **module declaration** — `pub mod recorder;` in
`plugins/mod.rs` — so the compiler sees the file.

**That `pub mod` line is a single-crate *packaging* requirement, not a core-logic
edit.** It adds no behavior, names nothing in the framework, and changes no
control flow. The registry is **not** edited — assembly is via `inventory` at
link time. Same category as adding a line to `Cargo.toml`.

So when reviewing a plugin PR, the rule is:

> A new plugin may add **its own file** + **one `pub mod` / dependency line**.
> If it edits any *framework* type, registry body, executor match, or `mod.rs`
> *logic* — **the design is wrong.**

## The test harness is frozen too

The same bet applies to **`src/scenarios/`**: adding *or testing* a new plugin must not
edit the harness. If proving a new plugin meant teaching the harness a new field, the
harness would grow per feature exactly like a non-frozen core — so it names no plugin and
re-declares no plugin shape.

- A plugin's contribution to context is asserted **generically**, through the plugin's own
  `ContextValue`: `extension: { kind: "usage.value/v1", value: {…} }` (a JSON-subset match
  against `to_json()`), with `no_extension: "<kind>"` for the absence case. The plugin's
  `to_json()` is the only contract — there is no `ExpectedUsage`, no `matches_usage`, no
  injected sink. (`usage` and `pricing` are both asserted this exact way; the harness can't
  tell them apart, which is the point.)
- The full pipeline (pre **and** post-effect) is recorded into a shared step log the
  harness hands the gateway via `Gateway::observe_steps` — the same shared-`Arc` seam
  `RecordingForwarder` uses, so the steps read back **as the call is served**, even across
  a socket, from the *one* run that produced them — never a second pass over the chain.
- `Expect` is `#[serde(deny_unknown_fields)]`: a stray or mistyped expectation field fails
  loud instead of silently passing a vacuous test.
- That the matchers have teeth is proven once in the harness's own `matcher_teeth` module,
  not re-litigated per chapter.

## How the boundary is enforced

The spike stays **one crate** — we deliberately do *not* split `core` into a
separate `nanogateway-core` crate. The boundary is enforced three ways, all
visible in-tree:

1. **The folder.** Everything frozen lives under `src/core/` (`runtime/` +
   `transport/`). The split is physical and obvious on `ls`.
2. **The banner.** `core/mod.rs` opens with a FROZEN banner, so the rule is
   stated where you'd edit.
3. **The guard test.** `tests/core_is_frozen.rs` greps `src/core/` on every test
   run and fails if it names any concrete plugin or provider — the mechanical
   form of F15.

The only single-crate artifact is the one-line `pub mod x;` a new plugin file
needs (above) — packaging, not logic. If a real multi-crate packaging is ever
wanted later, the folder boundary already maps 1:1 to a crate; nothing about the
*design* would change. But that's not a goal — the folder + guard are enough.
