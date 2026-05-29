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
  (`layer`, `middleware`, `action` = `Reactive`/`Imperative`/`ContextUpdate`,
  `stage`, `Capability`).
- **`core/transport/`** — the wire IO: `forward` (the `Forwarder` seam + the
  real `HttpForwarder`). The inbound axum server lands here too.

Just outside the folder but equally frozen: **`config/provider.rs`** (the
`ConfigProvider` trait + `ConfigSnapshot`), **`domain/`** (the shared typed
vocabulary), and the **registries** (`LayerRegistry`, `ProviderRegistry`).

The test (FINDING F15) is now **mechanical**: `tests/core_is_frozen.rs` greps
`src/core/` and fails if it names any concrete plugin or provider. The core
knows `Stage`/`Capability`/`Action`; it never knows `rate-limit`, `recorder`,
`anthropic`. `core/mod.rs` carries the FROZEN banner so it's visible on sight.

## What is NOT core

- **Plugins** — `layers/*` (each a Layer: auth, rate-limit, pricing, recorder…).
- **Providers** — `providers/*` (anthropic, openai, github…).
- The **binary** (`main.rs`) and the **scenarios**.

## "Touching the core" = editing core *logic* — NOT packaging

This is the part that's easy to misread. When you add a plugin you write **one
new file** and it self-registers (`inventory::submit!`). In a single crate, Rust
*also* requires a one-line **module declaration** — `pub mod recorder;` in
`layers/mod.rs` — so the compiler sees the file.

**That `pub mod` line is a single-crate *packaging* requirement, not a core-logic
edit.** It adds no behavior, names nothing in the framework, and changes no
control flow. The registry is **not** edited — assembly is via `inventory` at
link time. Same category as adding a line to `Cargo.toml`.

So when reviewing a plugin PR, the rule is:

> A new plugin may add **its own file** + **one `pub mod` / dependency line**.
> If it edits any *framework* type, registry body, executor match, or `mod.rs`
> *logic* — **the design is wrong.**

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
