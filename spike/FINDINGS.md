# Findings — what building the spike forced us to fix in the docs

The spike is a **falsification engine for the v3 design docs**. Building it forces concepts to bend; every bend is a doc bug found by construction. This file is the running changelist: each finding records *what the doc says now → what the spike revealed → what the doc should say*.

The loop: read doc → build it in the spike → hit a wall → the wall is a concept error → fix doc + spike together. This file is the audit trail of that loop, and the source list for the eventual v3 doc revisions.

Status legend: 🔴 doc not yet updated · 🟡 doc update drafted · 🟢 doc updated.

---

## F1 — `UnifiedCall` is the *translation intermediate*, not the universal call object 🔴

**What `targets.md` implies.** The doc centers the four nouns (Model/Provider/WireFormat/Deployment) and treats "what the caller asked for" as if it's always a structured, parsed thing. The spike's first cut made `UnifiedCall` the object every middleware operates on.

**What the spike revealed.** A passthrough gateway never needs a parsed call — it forwards bytes. Forcing every call into `UnifiedCall` made the passthrough *fabricate* one (`model: None`, raw bytes stuffed into `messages[0].content`) — a lie shaped like data. `UnifiedCall` only earns existence at a *translation boundary* (format A→B or model A→B).

**What the doc should say.** `UnifiedCall` is the **translation intermediate** — the canonical pivot that exists only when the gateway crosses the wire-format/model bridge. The default path is **native bytes + enrichment**, not transformation-to-unified. Add this framing to `targets.md` → Translation, and stop implying the pipeline operates on a universal parsed call.

---

## F2 — Wire Format conflates THREE orthogonal axes 🔴

**What `targets.md` says.** *"Wire Format is the bridge between network primitives (what the gateway sees on the wire) and business-domain concepts (Model, Session, Tool, etc.)."* And it gives Wire Format a `kind` (`LLM-call | Tool-call | Agent-API | A2A-message`).

**What the spike revealed.** "Wire Format" is doing *three* jobs that vary independently:

| Axis | Question | Examples | Who needs it |
|---|---|---|---|
| **Transport** | how do bytes physically move? | HTTP unary, HTTP+SSE, gRPC unary/server-stream/bidi, stdio | the proxy — **always** |
| **Wire Format (encoding)** | how is the call encoded in the body? | Anthropic Messages, OpenAI Chat Completions, Bedrock Converse, MCP JSON-RPC | only to decode/translate — opt-in |
| **Domain** | what *is* the call? | LLM inference, tool call, MCP, A2A | the governance axis (→ `Target`) |

The doc's `WireFormatKind` is really **Domain**; "Anthropic Messages" is really **encoding**; and **Transport is missing entirely** (the doc smuggles streaming-vs-unary into the encoding). A passthrough needs only **Transport + Provider** — it never touches encoding or domain. Streaming is a *Transport* fact, not a property of the response type.

**What the doc should say.** Split Wire Format into three named axes in `targets.md`. Transport is first-class (and owns the streaming question). Encoding is the bridge (opt-in). Domain rides on the encoding adapter and surfaces into `Target`. The forcing case is gRPC bidi: it proves Transport must be `(client_side, server_side)` shape, not "optional response stream."

---

## F3 — Provider is a *kind*, not LLM-specific 🔴

**What `targets.md` says.** *"A Provider is a hosted upstream service that exposes some Models over some Wire Formats. Has a hostname, credential mechanism, region…"* — entirely LLM-framed.

**What the spike revealed.** MCP servers, toolboxes, A2A peers, vendor agent runtimes are all *backends the gateway attaches to*. They're **kinds of Provider**. Each advertises a different unit (LLM advertises Deployments; MCP advertises Tools; A2A advertises Skills) but the mechanism — *advertise what you serve → mount routes* — is uniform. This is the dual of the `Target` enum (which unified the *addressing* side); `Provider` unifies the *backend* side.

**What the doc should say.** `targets.md` should define Provider as a **kind-polymorphic concept**: `LlmProvider | McpServer | Toolbox | A2aPeer | VendorAgentRuntime`. Note that "MCP as a Layer not a parallel runtime" (from `behavior.md` / `tool-governance.md`) falls out automatically — an MCP server is a Provider kind that mounts tool routes through the same pipeline.

---

## F4 — Routes are a *projection of Providers*; no Provider → no route 🔴

**What `targets.md` says.** *"Ingress is not a concept… how a call reaches the gateway is transport-layer, deliberately outside the model."* The spike's first cut had a standalone `routes:` config list.

**What the spike revealed.** A gateway with no Providers does nothing — there's nowhere to send bytes. The route surface is *derived from* the configured Providers: configure a Provider → it advertises Deployments/Tools → each mounts a route. Remove the Provider → its routes vanish. Routes are a projection, not an independent config axis.

Further: **Layers (plugins) can also mount routes** — a control-plane REST API is a Layer that mounts `/admin/...` routes whose middleware emits config events. So *route-mounting* (`MountsRoutes`) is the universal extension seam, shared by Providers (data-plane routes) and Layers (control-plane routes).

**What the doc should say.** `targets.md` (or `behavior.md`) should state: the gateway's route surface = projection of (Providers ∪ route-mounting Layers). "Ingress is not a concept" is *almost* right but understates it — ingress routes aren't just transport-layer, they're *generated* by what's attached. Add `MountsRoutes` as the seam.

---

## F5 — `Deployment.model` should be `Option` 🟢 (doc already supports)

**What `targets.md` says.** Model Deployment is the named `(Model, Provider, Wire Format)` triple — reads as if Model is always present. BUT the doc also says (Model Deployment, "Open"): *"the inner Model may be hidden… the Model is a visibility property, possibly resolved later."*

**What the spike revealed.** The passthrough Deployment has no known model. The spike's `Deployment.model: ModelId` (required) couldn't represent it. Needs `model: Option<ModelId>`.

**What the doc should say.** Already supported by the "visibility property" language — but the *type-level* consequence (`Option`) should be stated explicitly so implementations don't make Model mandatory. Minor clarification, not a concept change.

---

## F6 — Within-Stage middleware ordering is DAG-driven, not name-sorted 🔴

**What `behavior.md` says.** *"Within a Stage, Middleware ordering is strictly determined by the topological sort of Capability dependencies. (Any remaining tie-breaks use a deterministic hash of the Middleware name)."*

**What the spike revealed.** The spike's first composer *sorted within-stage by name*, which destroyed DAG order — `extract-usage` ran before `pricing` only by alphabetical luck. The real dependency (`pricing requires USAGE_EXTRACTED`, provided by `extract-usage`) must drive ordering even within a single Stage. Fixed in the spike.

**What the doc should say.** The doc is *correct* — this is a spike implementation bug, not a doc bug. BUT it's worth a stronger statement: a middleware that consumes another's output must declare a Capability dependency on it; the framework should *verify the data-flow is satisfiable at compose time* (see F7), not rely on Stage + name.

---

## F7 — Middlewares should advertise `produces()`, not just `reads()` (compose-time data-flow check) 🔴

**What `behavior.md` says.** Middlewares declare what Information Sources they *read*; the framework verifies a source is populated *before invocation* (per-call, runtime).

**What the spike revealed.** Declaring only `reads()` leaves the producer side to hand-maintained Capability strings (`USAGE_EXTRACTED`) loosely coupled to the actual `SourceKind` produced. Consistency between "I require USAGE_EXTRACTED" and "I read SourceKind::Usage" is convention, not checked. If a middleware advertises **`produces() -> [SourceKind]`** too, the Composer can do a **compose-time data-flow consistency pass**: every `reads()` must be satisfied by an upstream `produces()` (or ingress-seeded). A route that wires `pricing` without `extract-usage` fails *at boot*, not per-call.

**What the doc should say.** Add `produces()` to the Middleware contract in `behavior.md`. Strengthen the runtime `verify_reads` (per-call) into a *compose-time* data-flow validation (per-route, at boot). This is strictly stronger and matches the "fail-fast at boot" determinism property.

---

## F8 — Direct vs Indirect control = customizable Action *delivery*, not two Action types 🟡

**What the docs say.** `behavior.md` has Reactive vs Imperative Actions (transport split). `product.md` / `indirect-landscape.md` have direct vs indirect *control mechanisms* (in-path vs vendor-API). These are described separately.

**What the spike is revealing (in progress).** The same control *decision* ("stop this work") should be deliverable through different *mechanisms* depending on what the surface admits: direct (in-path: return 429 — Reactive) or indirect (vendor cancel-session API — Imperative). The Action is the decision; the *delivery mechanism* is a property of the surface, chosen by the Executor. This is "Control plane expresses control; Actions deliver it" made concrete — and it means Reactive/Imperative isn't a fixed property of the Action, it's the *mechanism selected for delivery*.

**What the doc should say.** Unify the two framings: an `Action` carries a control *intent*; the *mechanism* (direct/indirect) is selected at delivery based on surface affordances. Pending spike confirmation.

---

## F9 — `WireFormatKind` and `TrafficShape` are the same axis (Domain), duplicated 🟡

**What the spike had.** Two enums with identical variants: `WireFormatKind { LlmCall, ToolCall, AgentApi, A2aMessage }` (on Wire Format, 2 uses) and `TrafficShape { LlmCall, ToolCall, AgentApi, A2aMessage }` (on routes, 15 uses). Same concept, two names — drift waiting to happen.

**What the spike revealed.** Both are the **Domain** axis from F2 (*what is the call?*). One rode on Wire Format (the doc's `WireFormatKind`), the other on routing config (`TrafficShape`). Consolidating them into a single `Domain` removed the dup and made F2's third axis concrete.

**What the doc should say.** `targets.md` names this `WireFormatKind`; `behavior.md`/routing discussion implies a traffic-shape axis. They're one concept: **Domain**. Name it once, in one place.

## F10 — the spike's `Provider` was vestigial; the gateway never modeled its backends 🟡

**What the spike had.** A `Provider` struct (hostname, region, speaks) that was **defined and never used** — zero constructions, zero field reads. The pipeline addressed deployments by bare `DeploymentId` strings; the backend serving them was never a real object.

**What the spike revealed.** Because Provider was vestigial, the load-bearing insight *"the gateway's route surface is a projection of its configured Providers"* (F4) was structurally invisible — there was nothing to project from. Making Provider real (a kind-polymorphic trait that mounts routes) is what makes "no Provider, no route" expressible and the route surface derivable.

**What the doc should say.** Reinforces F3 + F4: Provider isn't a passive descriptor, it's the **construction unit** of the gateway — it actively mounts routes. A gateway with no Providers has no routes. `targets.md` should frame Provider as load-bearing, not a lookup record.

## F11 — route *existence* (Provider) is separate from route *policy* (config) 🔴

**What the spike had.** `RouteConfig { path, domain, vcr_mode }` — a single config object mixing the route's *existence* with its *policy* (which VCR mode applies).

**What the spike revealed (building F4).** If routes are *projected* from Providers (F4), then a Provider mounts route *existence* (`RouteMount { path, domain }`) — but it has no business deciding the route's VCR mode, which Layers apply, etc. That's *policy*, and it's the operator's call, keyed by path. So the two must split: Providers project existence; a separate `route_policy: { <path>: {...} }` config carries per-route policy overlaid at compose time.

**What the doc should say.** `targets.md`/`behavior.md` should distinguish **route existence** (a projection of Providers, F4) from **route policy** (operator config keyed by path). The spike currently still carries `vcr_mode` on the route config; full split is the next slow step (the Composer rewire to derive routes from Providers). Flagged, not yet resolved in code.

## F12 — route mounts need conflict detection at config time (not silent clobber) 🟡

**What the spike had.** The Composer projected routes with `providers.flat_map(routes).collect::<HashMap>()` — **silent last-write-wins**. Two providers mounting the same path (or a provider and a control-plane Layer colliding) would silently clobber, and the gateway would boot with one of them mysteriously missing.

**What the spike revealed.** Route projection (F4) + route-mounting Layers (F4/control-plane) means *multiple independent sources mount onto one surface*. Collisions are inevitable (misconfig, two providers claiming `/v1/llm`). A gateway must **detect mount conflicts at config-processing time and fail-fast** — same discipline as the Capability DAG (F6). This needs a dedicated **`RouteTable` resolver**: a pure struct that takes `Vec<RouteMount>` (with their source), resolves them, and returns either a conflict-free table or a precise conflict error — *testable independently of the real HTTP router*.

**What the doc should say.** `behavior.md`/`targets.md`: route resolution is a distinct, fail-fast compose-time step. Mounting is many-to-one onto the surface; conflicts are config errors caught at boot, with the conflicting sources named. The resolver is separable from the router (you can unit-test "these providers conflict" without standing up HTTP).

## VCR-as-baseline (process note, not a finding)

VCR is a *plugin* (a Layer) and must be completely separate from Provider/route definitions — and it must NOT appear in the foundational/baseline config. Baseline gateway = passthrough + core governance + enrichment. VCR is turned on per-scenario when CI recording is wanted. Reorganizing so each scenario declares its own extra layers (rather than one kitchen-sink `config.yaml`) is the fix.

## F13 — vendor identity is CODE, not config (a customer must not know how Anthropic works) 🟢

**What the spike had.** Config defined each provider from scratch: `kind: llm, id: anthropic, transport: http-sse, hostname: api.anthropic.com, deployments: [{id, model, wire_format}]`. The operator had to *re-state the vendor's protocol* — transport, host, per-deployment wire format — in every gateway config.

**What the spike revealed.** A Provider's transport, hostname, wire format, and model catalog are **facts about the vendor**, fixed and known. Forcing the operator to type them is both error-prone and an encapsulation break: config should not encode "how Anthropic speaks." Config's job is **selection + placement**, nothing more: `use = "anthropic", at = "/v1/llm"`. The vendor facts live in code, owned by the provider unit (`providers/anthropic.rs`), built by a `ProviderRegistry`.

**What the doc should say.** `targets.md`/`product.md`: a Provider is a *code-defined capability* the operator *references*, not *defines*. Config carries a `ProviderMount` (`use` + `at`); the provider's protocol/catalog is intrinsic. "No vendor knowledge in config" becomes an explicit property.

## F14 — a provider is an orthogonal, additive unit (a crate) 🟢

**What the spike revealed (building F13).** Once vendor facts are code, the natural unit is **one crate per provider** (`nanogateway-provider-anthropic`, `-openai`, `-github-mcp`). Adding OpenAI = adding a crate that *registers itself*; the core, the pipeline, `main.rs`, and existing providers are untouched. This is "orthogonal feature → orthogonal code change" made literal. The spike models it as a module per vendor under `providers/` with a `register(&mut ProviderRegistry)` hook and a single composition root `registry()` that lists them — the one seam that, across real crates, is `inventory`-style self-registration.

**What the doc should say.** `properties.md` (Additivity/Pluggability) + `product.md`: providers are a plugin surface, parallel to Layers. The provider registry (or `inventory`) is the extension point; the vendor crate is the unit of distribution. Document the registry seam alongside the Layer-plugin seam.

## F15 — the core must not name a plugin: per-route policy is OPAQUE 🔴

**What the spike has (the break).** `RoutePolicy { vcr_mode: VcrMode }` (core config) and `RouteContext { vcr_mode }` (core pipeline type) **hardcode a specific plugin's concept (VCR)** into framework structs. Worse, `dispatch-llm`/`dispatch-mcp` — baseline layers — read `route.vcr_mode != Replay` to decide whether to skip themselves. A core dispatch layer *knows VCR exists and defers to it*. That's an abomination: the framework names a plugin.

**What the spike revealed.** Per-route policy must be **opaque per-plugin**, exactly like the top-level `plugins:` block: `route_policy[path]` is a map `LayerName → opaque value`, and each Layer reads *its own* slice in `applies_to_route`. The core knows only "this route has some per-plugin policy"; it never spells `vcr_mode`. No baseline layer references VCR.

**What the doc should say.** `behavior.md`/`properties.md`: route policy is opaque/per-plugin; the framework provides the *mechanism* (per-route plugin config + composition), never a plugin's *vocabulary*. The "no core knowledge of any specific plugin" property should be stated and testable (grep the core for plugin names → none).

## F16 — VCR is a Cache: the right primitive is a generic "serve-and-halt" short-circuit 🔴

**What the spike has.** Replay is wired by *exclusion*: the Composer drops `dispatch-llm` from a `replay`-mode route so `vcr-replay` can stand in. This is why dispatch must know about replay (F15) — the two are coupled by the compose-time swap.

**What the spike revealed.** **VCR replay ≈ a cache hit.** Record ≈ cache write (dispatch runs, response is stored). Replay ≈ cache hit (a stored response is served, dispatch is skipped). Today's short-circuit is *deny-only* (`ShortCircuit { status, reason }` → `Halt`) — there's no "serve **this response** and halt." The correct primitive is a **generic fulfilled-response short-circuit**: a pre-dispatch Layer (cache, vcr-replay, canned-mock) that, on a hit, produces the response and halts the pipeline before dispatch. Then dispatch needs *no* knowledge of replay — it simply never runs on a hit — and VCR, cache, and mock all share one mechanism.

**What the doc should say.** `behavior.md`: the pipeline's short-circuit has *two* shapes — **deny** (status+reason) and **fulfill** (serve a response). Cache/replay/mock are pre-dispatch fulfillers. `cost-and-usage.md`/`product.md`: VCR and response-cache are the same architectural shape (record/replay = write/hit). This unifies F15's fix: opaque route policy + fulfilled-short-circuit removes all VCR knowledge from the core.

## F17 — the integration contract is "change base_url, nothing else"; ingress paths are SDK-native and owned by the provider 🔴

**What the spike has (the break).** `ProviderMount { use, at }` lets the operator pick an arbitrary path (`at = "/v1/llm"`) and bind a provider to it. To use this gateway, a customer would have to point their SDK at a bespoke path — which defeats the entire purpose.

**What the REAL nanogateway does (the ground truth, `crates/nanogateway/src/proxy.rs`).** The provider is identified by the **URL path prefix**, not the model field. Public namespace `/v1/proxy/`; the **first segment after it is the provider name**:
`parse_provider_from_path("/v1/proxy/openai/v1/chat/completions") → ("openai", "/v1/chat/completions")` (`proxy.rs:248`). That name keys `config.providers` (`proxy.rs:288`); the remainder is the **SDK-native path**, matched against the provider's allowed routes / `special_routes` (`proxy.rs:313`). Docs (`docs/reference/configuration/index.mdx:266`) state the contract: *"the first path segment after `/v1/proxy/` selects the provider."*

So the customer's one change is **`base_url = https://gateway/v1/proxy/openai`** — the SDK then appends `/v1/chat/completions` unchanged. **The base_url encodes the provider** (a prefix segment); the SDK path is preserved after it.

**What this corrects in the spike (two errors).**
1. `ProviderMount.at = "/v1/llm"` (operator-chosen arbitrary path) is wrong. The provider's surface is `/v1/proxy/{name}/…`; the **prefix is the provider name** and the suffix is the SDK-native path the provider permits.
2. "Select the provider per-request from the `model` field" (my earlier theory) is **also wrong** for current nanogateway — the provider is explicit in the URL prefix. (Model-based routing among *deployments of one provider* is a separate, later concern.)

**What IS "part of the provider config" (the requirement).** The provider's **allowed SDK paths** (`special_routes` / path allowlist) — e.g. anthropic permits `/v1/messages`, openai permits `/v1/chat/completions`. These live with the provider definition, not as an operator `at`. The route surface is then `/v1/proxy/{provider}` × {that provider's allowed SDK paths}.

**What the doc should say.** `targets.md`/`product.md`: state the integration contract explicitly — "change `base_url` to `…/v1/proxy/{provider}`, nothing else." The route surface is a projection of configured providers (refines F4): each provider contributes `/v1/proxy/{name}/{allowed-sdk-paths}`. Provider identity is the URL prefix; the SDK path is preserved and validated against the provider's allowed-routes config. Config *names* providers; it does not assign arbitrary paths.

**Knock-on for F15/F16 (VCR mode).** Since the SDK path is fixed by the SDK, VCR record/replay can't be a distinct *route*. It must be per-call policy — a header / workspace / key setting — not a path. The opaque-policy mechanism (F15) stays; its *key* moves from path to call-policy. (Deferred until the ingress model is aligned.)

## Purity audit — the three core seams that still enumerate plugins

> Goal (the user's bar): **no core file names a plugin, and adding a plugin never edits a shared file.** The real nanogateway extends by editing a god `proxy_handler` + config structs; the spike already beats that with a Layer/Capability pipeline, but three seams still leak. These are the "10x" targets.

## F18 — `layers::instantiate` is a god-match that names every plugin 🔴

**The break.** `src/layers/mod.rs::instantiate(name, deps)` is a `match name { "auth-resolve" => …, "pricing" => { parse config … }, "vcr-replay" => …, … }`. **Adding any plugin edits this shared function**, and it embeds per-plugin construction/config logic. It is the exact analog of the provider problem already solved by `providers::registry()` — but unsolved for Layers.

**The fix.** A `LayerRegistry` populated by **link-time self-registration** (`inventory`): each layer module owns its `register(&mut LayerRegistry)` (incl. its config-slice parse) and `submit!`s itself; `layers::registry()` folds all submissions together with **no central list**. Adding a layer = a new file with a `submit!` — the `pipeline/` core, `layers/mod.rs`, and every other plugin are untouched. (Initial cut used an explicit `registry()` list "for auditability" — rejected: that list still enumerates every plugin in one shared place, a soft break. The only thing the core fixes is the `Stage` enum, the invariant middleware path; a plugin declares its Stage via `Middleware::stage()`.) The same applies to `providers::registry()`. *(Residual: Rust still needs `pub mod x;` declarations for in-crate modules — a one-crate packaging artifact that vanishes in the real per-crate world, where a provider/layer is a dependency + a `submit!`.)*

## F19 — `LayerDeps` names specific plugins' state 🔴

**The break.** `struct LayerDeps { fixture_store: Arc<dyn FixtureStore>, session_registry: SessionRegistry, plugins: … }`. `fixture_store` is the VCR/cache plugin's service; `session_registry` is cross-session/budget's. **The core dependency struct hardcodes specific plugins' services** — a new plugin needing shared state edits this struct.

**The fix.** A typed **service registry** (a `TypeId`-keyed map): plugins register and fetch shared services by type. `LayerDeps` then carries only generic things (config + the service map). A new plugin's service is registered by the plugin, never added to a core struct. 🟢 (spike) — `LayerDeps { services, plugins }`; the composition root inserts `SessionRegistry` + `FixtureStoreHandle`; plugins fetch via `deps.services.require::<T>()`. Trait-object services ride behind a tiny concrete newtype since `dyn Trait` isn't `Any`.

*Residual → F20:* `LiveExecutor` (core) still names `SessionRegistry` to apply `ImperativeAction::CancelSession`. That's the closed-action-enum + executor-knows-each-variant coupling — addressed under F20.

## F20 — the cross-middleware state types are closed enums naming plugin concepts 🔴 (deepest)

**The break.** `ActionContext` has fields `usage`, `translation_verdict`, `authorization_decision`, `session`, `task` — all plugin-produced. `ContextUpdate` and `SourceKind` *enumerate each one*. A plugin that introduces a new piece of cross-middleware state must edit **three** core types (the context struct, the update enum, the source enum). This is the hardest seam.

**The fix — strong foundation + room to extend (refined with the user).** The line is NOT "move everything into a map." The gateway has a **rich, strongly-typed foundation of core domain primitives** — `Identity`, `Usage`/cost, `Target`, IP, `Latency`, the authz decision, the translation verdict — and those stay **first-class typed fields**: making `Usage` or an IP a loose map entry would be absurd. What the map is for is *non-canonical, plugin-specific* state. So F20 is **additive**: keep every core field, and add an open `Extensions` map (`TypeId`-keyed, values implement a small `ContextValue` trait with a JSON projection for audit). A new plugin carries cross-middleware state via `ContextUpdate::Extension(Arc<dyn ContextValue>)` and reads it with `ctx.extensions.get::<T>()` — **zero edits to any core type.** 🟢 (spike)

Demonstrated for real: `risk-score` (producer) puts a non-core `RiskScore` in the map; `risk-gate` (consumer) reads it by type and denies. Neither value nor handoff touches a core type. (`extension_shared_across_plugins_and_validated`.)

**Config validation (user TODO/observation).** The two plugins are tied by a Capability (`risk-scored`), so the *existing* `requires`/`provides` check does double duty: enabling `risk-gate` without `risk-score` fails fast at boot — "requires capability 'risk-scored' but no layer provides it." That already satisfies "config needs X but nothing produces X." TODO (not a blocker): (a) a *warning* mode in addition to hard-fail; (b) validating per-extension-type deps directly rather than via a backing Capability.

**Residual from F19 (executor ↔ SessionRegistry).** Still open: `LiveExecutor` matches `ImperativeAction` variants and calls `SessionRegistry` directly. The Imperative set is small + arguably core (audit/cancel/persist are gateway primitives), so by the same strong-foundation principle it's defensible — but a fully open imperative-handler registry is a possible future extension. Noted, not done.

## F21 — Capability constants: canonical ones in core, plugin-specific ones with the plugin 🟢 (spike)

`Capability` is a `&'static str` newtype, so a plugin can define its own const. Resolved by the **same strong-foundation principle as F20**: the *canonical pipeline capabilities* (`AUTH_CONTEXT_RESOLVED`, `SCOPE_RESOLVED`, `TARGET_RESOLVED`, `UNIFIED_CALL_READY`, `USAGE_EXTRACTED`, …) describe the invariant pipeline phases — they're core vocabulary and rightly live on the core `Capability` type, exactly as `Usage` is a core field. A *plugin-specific* capability lives **with its plugin** — demonstrated by `risk_score::RISK_SCORED`, defined in the plugin that provides it, imported by the consumer that requires it. So: core capabilities in core; custom capabilities with the plugin. (No churn moving canonical consts out — that would be the inverse mistake of making `Usage` a map entry.)

## F22 — a plugin declares its default Stage; config overrides priority, but the DAG dominates 🟢 (spike)

**The shape.** A plugin declares *where* it runs via `Middleware::stage()` (rate-limit → `PreDispatchPolicy`). The operator may override its effective priority in config (`priority = { "rate-limit" = 450 }`) to reorder it among peers — without a code change, and without config ever spelling a full ordered chain.

**The hard constraint.** The override is **subordinate to the Capability DAG**. Ordering is a *priority-ordered topological sort*: the DAG decides what's even eligible to run next (a consumer never precedes its provider), and effective priority only breaks ties among independent, *ready* plugins. Forcing `pricing` to priority 0 still runs it after `extract-usage`, because pricing requires the `USAGE_EXTRACTED` capability extract-usage provides. (Proven by `priority_override_respects_capability_dag`.) The `Stage` sequence itself stays invariant (behavior.md) — override reorders *within* the freedom the DAG leaves, it doesn't let a plugin jump the skeleton.

**Type discipline.** Position is a newtype `Stage(i64)`, never a bare integer — and every signature is on `Stage`, so the representation can change without rippling. (Priority and Stage turned out to be *the same axis* — what orders middleware — so they were merged: an override just sets a different `Stage`. No naked primitives anywhere in the domain.)

**What the doc should say.** `behavior.md`: ordering authority is (1) the Capability DAG (hard), (2) effective priority = plugin's Stage default, operator-overridable (soft tie-break), (3) the invariant Stage skeleton. Config declares a *set* + optional priority overrides, never a sequence.

## F23 — per-call composition refinement is CONFIG-driven; the bypassed plugin stays ignorant 🟢 (spike)

**The flow.** A call's middleware chain isn't fixed at the route — it's *refined* once auth/scope resolve. The clean separation (which was the whole point):
- **CODE**: the configured `auth` plugin **produces roles** on the Identity (a core auth domain value with a pluggable source — OIDC groups, key tier, SPIFFE). The **refine engine** (core `Composer`) is a mechanism. The `rate-limit` plugin is CODE that knows *nothing* about roles or bypass.
- **CONFIG**: `[[refine]] when_role = "superadmin"  drop = ["rate-limit"]` — pure operator policy. Drops by explicit middleware NAME (never a whole stage — accidentally bypassing `authorize` is how you get owned).
- **FLOW**: request → provider (from URL) → … → `auth-resolve` produces Identity+roles → refine engine reads roles + config rules → drops the named middlewares for *this* call → the rest run.

**The mistake we avoided.** First cut hardcoded `rate_limit::applies_to_call { !is_superadmin }` — rejected: a blockable plugin must not know roles or bypass. That coupling is exactly the kind of single design mistake that makes future development hell. The bypass is operator policy in config, applied by the core composition engine, sourced from a role the auth plugin provides.

**Two mechanisms, kept distinct.** (1) `Middleware::applies_to_call` — a plugin's *own* intrinsic per-call opt-out (rarely used). (2) config `[[refine]]` rules — *operator* policy keyed on roles. `refine()` honors both. Cheap: if nothing is dropped, the original `Arc<Composition>` is returned (no allocation) — refinement is free on the 99% path.

**Low-level testability (user ask).** Scenarios gained a `chain:` assertion — "this {config + request} → I expect THIS resolved chain" — checked with no HTTP, no socket, by composing + refining and flattening in execution order. `08-superadmin-bypass` asserts the chain has no `rate-limit` and that an over-quota request (would 429 a normal user) returns 200.

**What the doc should say.** `behavior.md`: composition is resolved in two phases — base (per route) then refined (per call, post-auth). Refinement is config-driven operator policy over roles the auth plugin provides; the bypassed plugin is unaware. `auth.md`: roles are a core Identity value with a pluggable (auth-plugin) source.

## F24 — middlewares declare a Category (required); category-targeted bypass is a deliberate TODO 🟡

**The pull.** Operator refine rules that `drop = ["rate-limit"]` by NAME are a footgun: add a *second* rate limiter, forget to add it to the list, and the bypass silently misses it. The instinct: target the *type* — "drop all `policy` gates" — so new gates are covered automatically.

**Landed.** Every Middleware declares a `category()` — **required, no default**: `Policy` (accept/deny gate), `Enrichment`, `Transform`, `Dispatch`, `Observability`, `Other`. The compiler forces the author to classify; a new gate can't be silently uncategorized. Small canonical taxonomy, like `Stage`/`Surface`.

**The hard part, deliberately deferred.** "Drop all `policy`" would *also* disable `authorize` — fail-open, catastrophic. The safe shape needs a *bypass contract owned by the plugin* (a critical gate declares itself un-bypassable, so no operator rule can ever drop it, by category or name). But a blanket `bypassable()` on EVERY middleware is awkward — most have no meaningful notion. **This is a genuine design question, not to be rushed** (one wrong call here makes future dev hell). So: `category()` ships now; category-targeted bypass + its safety model is a TODO (noted in `middleware.rs`). For now `[[refine]]` drops by explicit NAME only — conservative and safe.

**What the doc should say.** `behavior.md`: middlewares carry a category (type). Operator bypass should target types, but only with a plugin-owned bypass-safety contract that makes critical gates structurally un-droppable — design TBD.

## F25 — COST architecture (chapter 2/3 plan): usage is wire-format-owned, pricing is deployment-owned, billed vs equivalent 🔵 (planned)

A rich, multi-middleware area — deferred to chapter 2/3 because it threads
usage→pricing→cost across several plugins and is a strong orthogonality test.
Captured here so the design is pinned before building.

**1. Usage extraction is WIRE-FORMAT-owned.** Each response schema reports usage
differently, so extraction belongs to the wire-format adapter:
`WireFormat::extract_usage(&response) -> TokenUsage`. The `extract-usage`
Middleware delegates to the deployment's adapter and normalizes. The spike's
`Usage { tokens_in/out/cached }` is too coarse. The **common shape for every
provider** is a symmetric 2×2 — *input and output, each split into regular +
cached*:

```rust
struct TokenCount { regular: u32, cached: u32 }   // a newtype'd pair (no naked u32s)
struct TokenUsage { input: TokenCount, output: TokenCount }
```

This is the canonical `TokenUsage`, identical across providers. Embeddings →
`output = {0,0}`. Provider nuances map onto it: Anthropic's cache-*creation*
premium (+) vs cache-*read* discount (−) is a **pricing-level** detail (regular
input written-to-cache is still ~regular; cache reads are `input.cached`), not a
new usage field — so we don't pollute the common shape. (Wire-format level is
the right home, per the user — the encoding defines the usage shape.)

**2. Embeddings = the orthogonality smoke test.** Add `openai-embeddings` as a
new wire format + provider `sdk_path` (`/v1/embeddings`). Usage = input tokens
only (no output; possibly cache). If the architecture is right this is purely
additive — a new wire-format adapter + an sdk_path on the provider, the SAME
`Usage`/pricing path with `output = 0`. "Close enough that it's trivial,
different enough to prove the axes hold." (Also flushes: is embedding a new
`Domain` or just another wire format under LLM? Likely a wire format; decide when
building.)

**3. Pricing is DEPLOYMENT-owned: built-in defaults (provider-shipped) + customer
override.** Public per-model rates are *vendor facts* → ship in the provider
crate alongside the catalog (F13/F14: the `anthropic` crate ships Claude pricing).
A customer overrides per deployment via config. Pricing is a *function/strategy*,
not just a rate table.

**4. Pricing models: API (metered) vs Subscription — billed vs equivalent.** A
subscription deployment's **billed marginal cost ≈ 0**, but the pipeline still
computes the **equivalent API cost** (usage × public rates) for visibility and
comparison. So `Cost { billed, equivalent_api }`; for metered API they're equal.
This keeps cost a *pure function of this call's usage* — no per-call quota-state
tracking needed (the statefulness wrinkle dissolves).

**Open design questions (chapter 2/3, battle them then):**
- **Override surface**: is a customer pricing override a rate *table* (data), a
  *formula* DSL (CEL/expression), or *code*? For a gateway, prefer data/config or
  a sandboxed expression over arbitrary code (security/blast-radius). The spike
  already has per-Tenant multipliers — that's the seed of the data-override path.
- **Pricing inputs**: `fn(Usage, Deployment, Tenant?) -> Cost`. Tenant enters for
  negotiated/volume rates — confirm that's the override dimension, not a separate
  axis.
- **`TokenUsage` stays a core domain primitive** (F20, user's call) — the
  symmetric `{input, output} × {regular, cached}` shape, common to all providers.
- **Pricing defaults in the provider crate** — confirmed: the `anthropic` crate
  ships Claude's public rates beside its catalog; customer overrides in config.

Legend note: 🔵 = planned/captured, not yet built (distinct from 🔴 doc-not-updated).

## F26 — typed plugin KINDS: not all plugins are equal (Pricing as the exemplar) 🔵 (planned)

**The insight (resolves the F25 override-surface battle).** The override surface
— how pricing *config* is loaded (data / DSL / code) — matters far less than the
**type** of pricing. Since `Price` is load-bearing (like `TokenUsage`), **Pricing
is a first-class plugin *kind* with a narrow typed contract**, not a generic
middleware:

```rust
trait PricingModel { fn price(&self, usage: &TokenUsage, ctx: &PricingContext) -> Price; }
// PricingContext = { deployment, tenant, billing_mode: Api | Subscription, … }
```

"Custom pricing" = **an override of this one trait** — the customer implements
`price()`, nothing else; the framework owns the middleware shell (runs at
ResponseStream, emits the `Cost`).

**The narrow type IS the safety boundary.** Earlier worry ("custom code is
dangerous → prefer data/DSL") was wrong-framed: a `PricingModel` can ONLY compute
a price — it can't deny a call, mutate pipeline state, or see other middlewares.
Blast radius = the return type. So "it's code" is fine, *because the kind
constrains it*. (Contrast a generic `Middleware`, which can do anything — hence
F24's bypass-safety concern lives there, not here.)

**It unifies the override surface.** Built-in API-metered pricing, subscription
pricing, a `FormulaPricingModel` evaluating a config expression, and a customer's
crate impl — **all just implement `PricingModel`**. The config formula is one
more impl. So HOW config arrives is irrelevant; WHAT the type is, is everything.
Built-in defaults ship in the provider crate (F25), each a `PricingModel`.

**The general principle — not all plugins are created equal.** The framework
offers **typed plugin kinds** for the common, load-bearing concerns — a small,
ergonomic, *safe* trait per kind (Cost → `PricingModel`; Policy → an accept/deny
verdict; …) — AND a generic `Middleware` as the open escape hatch for the long
tail. This is where we want to be Open: the *easy + impossible-to-get-wrong* path
for known kinds, the unconstrained path for everything else. F24's `Category`
(policy, cost, …) is the *tag*; the kind's trait is its *contract* — complementary
(a pricing plugin has `Category::Cost` AND implements `PricingModel`).

**Open question for chapter 2/3:** which kinds earn a typed trait (Pricing,
Policy, Routing/choice, …) vs stay generic? Each typed kind is ergonomics+safety
bought with a bit of core surface — add them only when load-bearing.

## F27 — `Region` is not a domain primitive; the concept is Data Boundary / Jurisdiction 🟢 (spike)

**The break.** The spike (and an old `targets.md` Provider description) carried a `Region` enum (`UsEast1`, `EuWest1`, …) as a domain type. The v3 docs deprecated this: the load-bearing vocabulary is **Data Boundary** (67 mentions) + **Jurisdiction** (~49) + residency — a *compliance* concept. "region" appears mostly lowercase, as a cloud-infra detail or an example attribute (`region=eu`), never a first-class noun.

**The fix.** A cloud region is an infra detail of *where a Deployment runs*, not a Provider/domain primitive. Removed the (entirely vestigial — defined, never used) `Region` enum from the spike. When location/compliance matters, model **Data Boundary** (the operator-facing constraint), not raw cloud regions. Doc `targets.md` should drop `region` from the Provider description.

## F28 — wire format is a property of the Deployment, not a `speaks` list on the Provider 🟢 (spike)

**The break.** `targets.md`'s Provider has `speaks: Vec<WireFormatId>` (and the old tour Chapter 1 copied it). It reads as if the wire format is a Provider-level fact.

**The fix.** Wire format is fixed by the **(Model × Provider) binding = the Deployment** — Claude is Anthropic-Messages@anthropic *or* Converse@bedrock; a Model alone doesn't fix it, and a Provider (Bedrock) genuinely speaks several. So `wire_format` lives on `ModelDeployment` (the spike already does this); the set a Provider "speaks" is **derivable** from its Deployments, never a stored primary field. Storing `speaks` on the Provider is the smell. (For a *passthrough*, no wire format is needed at all — it never parses.)

## F29 — streaming (SSE vs unary) is a per-REQUEST property, not a provider-level Transport constant 🔴

**The break (surfaced writing Chapter 1).** The spike's `Transport { protocol, client, server }` (F2) bakes `server_streams()` as a **provider-level constant** (e.g. `Transport::HTTP_SSE`). But whether a given call streams is the **caller's per-request choice** (`stream: true` / `Accept: text/event-stream`) — the *same* Anthropic deployment serves both unary and SSE depending on the request. So streaming can't be a fixed property of the Provider/Transport.

**The fix.** Split: a Provider has a **`Protocol`** (HTTP / gRPC / stdio — how we *connect*, genuinely provider-level). The **streaming shape** of a call is detected from the **request** and drives how the relay pipes the response. Whether a deployment *supports* streaming is a separate **capability** (later). The NoOp reverse proxy reads exactly one transport-shape bit — "did the caller ask to stream?" — from the request, never from provider config, and never the call's semantics.

**What the doc should say.** `targets.md`/`behavior.md`: `Protocol` (connect) ≠ streaming shape (per-request) ≠ streaming capability (per-deployment). The F2 `Transport` type conflated them; the protocol is the provider-level part. *(One for tomorrow's critique — touches the F2 axis model.)*

## F30 — a Provider is KIND + INSTANCE: code ships defaults (incl. public host), config overrides 🟢 (spike)

**Surfaced writing Chapter 1.** The doc claimed `anthropic`'s host is fixed in code — "the operator never types it." Too absolute: real customers need a **corporate proxy / PrivateLink**, a **regional endpoint**, a **self-hosted Anthropic-compatible backend** (vLLM, a Claude-API shim), or a **CI mock**. Public-only is rigid and *inconsistent* with the "defaults + override" pattern used for pricing (F25/F26).

**The model.** Separate **kind** from **instance**:
- **Kind** (`anthropic`, in the crate) owns the *vendor facts*: wire format, SDK paths, model catalog, public pricing, **default host**.
- **Instance** (config) = *name + kind + optional overrides* (`base_url`, credentials, region/data-boundary). `providers = ["anthropic"]` is sugar for "an instance of kind `anthropic`, all defaults (public)." Self-hosting/proxying is an explicit named instance with an overridden `base_url`.

**Trade-off noted.** Public-only is simplest + secure-by-default (the name guarantees real Anthropic); defaults+override is consistent + flexible but means the name no longer *guarantees* the real vendor. Mitigation: the default stays public; any override is explicit and visible in config. Defaults+override wins (it's the same rule as code-shipped-pricing-with-override).

**What the doc should say.** `targets.md`: Provider = a code-defined *kind* (vendor facts + defaults) referenced by config *instances* that may override operational bits. 🟢 **Built**: config `providers` is `Vec<ProviderMount>` (`"anthropic"` *or* `{ use, base_url }`); `ProviderRegistry::build_mount` is the **factory** that returns a fully-configured provider, applying a `base_url` override through a transparent `HostOverride` wrapper (the provider crate never knows). The gateway holds no override bookkeeping.

## F31 — the gateway validates its OWN config via a scenario suite (no other gateway ships this) 🟢 (spike) · ⭐ **MUST SHIP — product differentiator**

**The capability.** Because *producing an Action is separate from executing it*, the gateway's decision for a `{config, request}` is a **value you can assert** — so a customer can write a **scenario suite** and run it on every config change. A scenario is `{request} → expected Action`, run against a **gateway passed in**, in two layers over the **same YAML**: `Mode::Internal` (assert the decision, no socket) and `Mode::External` (serve through a `RecordingForwarder`, assert the response + the upstream dialed, no network). Hot reload is just a new gateway from a new config, re-run against the suite — proven by the `base_url`-override test (forward target moves, inside and outside).

**The differentiator.** Surveyed (F-research): **Envoy** `router_check` tests *routes* only; **OPA/Cedar** test *policy decisions* only; **KrakenD** has integration specs. None ships **customer-facing validation of the whole gateway decision** (routing *and* governance) on config change, server-less. This is a product differentiator, enabled directly by the Action-vs-execution split and the typed scenario harness.

**The Forwarder seam.** Execution hides behind a `Forwarder` trait (connection pools / TLS / retries are the impl's business). Production = `HttpForwarder`; tests = `RecordingForwarder`. Same DI discipline as `ConfigProvider` and the service registry.

**What the doc should say.** `properties.md` (Simulation/Testability) + `product.md`: "validate your config before you ship it" is a first-class, server-less capability; the two-layer (decision/execution) harness over one scenario file is the mechanism; it's unique among gateways.


## F32 — the `run` concept: record a call many times, replay deterministically 🟢 (spike)

**The gap.** A single recorded LLM call (one sample) can get lucky or unlucky — testing against it is fragile. A full eval / runtime evaluation is the other extreme. Between them: a **run**. The *same* logical call is recorded multiple times (`run = "a"`, `"b"`, …), capturing a distribution of real, non-deterministic responses; then **any run replays deterministically**. The run is selected per request by `TENSORZERO_CASSETTE_RUN_ID` (+ `TENSORZERO_CASSETTE` for the label).

**The mechanism — at the `Forwarder` seam (F31's outside layer).** Two `Forwarder` wrappers: `Recorder` forwards via an inner forwarder, **times** it (latency, captured for free), and persists the response under `(label, run)`; `Replayer` serves the **baked answer** for `(label, run)` with no inner call, no network — i.e. `Fulfill` at the forward layer (F16). A missing recording is a loud 404, never a silent upstream hit. This completes the testing trilogy: **internal** (decision), **external no-call** (recording forwarder, canned), **external with calls** (record → replay, by run).

**Latency is a forward-layer fact.** The recorder measures the real call's duration — confirming `latency` is captured at the execution boundary (a core domain primitive, alongside Usage; cf. F25/F29), and replay can return it deterministically.

**What the doc should say.** `properties.md` (Simulation): cassettes are keyed by `(call, run)`, not just `(call)`; the run is the unit that makes record/replay span a *distribution* of responses — the rung between one-shot testing and eval. `behavior.md`: replay is `Fulfill`; latency is observed at the Forwarder.

## F33 — "Shortcut" is a plugin capability; recorder = VCR = cache are Shortcuts; the open limit is effects+effectors 🟡

**Decide vs execute (the spine).** The pipeline *decides* — middlewares produce `Action` values (testable, F31). The executor *performs* — routing each Action to an **effector** that does the I/O. `Forward`→Forwarder is just **one effector**; "cancel a session by calling 3 APIs", audit-write, mint-token are equally effects. There is no special "relay plane" — there's an **execution plane of effectors**.

**Shortcut = a first-class plugin capability.** A plugin may be **the terminal action**: produce exactly one of `Reject | Fulfill | Forward` and end the decision. (Side-effect `Imperative`s alongside are unbounded; the invariant is *one terminal action per call*.) `Reject` (deny), `Fulfill` (serve a response), and the **recorder's replay** are Shortcuts. A Shortcut ends the *decision*, not the *accounting*: a served response still flows through enrichment + audit (`Fulfill` skips Dispatch, not the post-stages).

**Corrects F16/earlier:** cache / replay / VCR / mock are **Shortcuts** (one terminal `Fulfill`), NOT opaque decorators — so they're **testable as Action values** (assert `request → Fulfill(recorded)`). The genuine decorators (wrap + **reinvoke**) are **retry / timeout / hedge / load-balance / circuit-break** — those call the downstream effector 0..N times and can't be a single terminal action. That's the only place a *new* composition shape (onion) is needed.

| concern | shape | tested by |
|---|---|---|
| cache / replay / VCR / mock | **Shortcut** (terminal `Fulfill`) | assert the Action (internal) |
| retry / timeout / hedge / LB | effector decorator (reinvoke) | record/replay (external) |
| cancel-via-3-APIs / audit / mint | open **Imperative effect + effector** | `RecordingExecutor` dry-run |

**The real limit:** the **execution plane must be OPEN** — a plugin defines its effect *and* registers its effector — yet today `ImperativeAction` is a closed enum and `LiveExecutor` names `SessionRegistry` (the F19 residual). "Stop a session via 3 APIs" can't be a plugin without editing core. Same closed-core anti-pattern as F18/F20, surviving on the execution side. Fix: open it.

**Both execution planes are now OPEN (2026-05).**
- *Reactive:* `core/runtime/effector.rs` — an `Effector` trait (`fulfill(action) -> Option<Response>` for a terminal Shortcut; `after_forward(annotations, response)` to tee). `Layer::effector()` registers one; the gateway collects them (`Composer::effectors`) and `Gateway::serve` dispatches (`Reject`/`Forward` built-in; other terminals → the effector that fulfills them; `Forward` runs each `after_forward`). The recorder's replay + record-tee live in a `CassetteEffector` — **`serve` names no plugin**.
- *Imperative:* `ImperativeAction::Custom(Arc<dyn ImperativeEffect>)` — an open effect that **performs itself** (holds its own deps), the F20-style open variant. `LiveExecutor` dropped its `SessionRegistry` field and just calls `effect.perform()`; `CancelSession` moved to a shared `CancelSessionEffect` produced by `cross-session` and reused by `budget`. **`LiveExecutor` names no plugin** (verified). Governance tests (`live_executor_applies_cancel_session`, `budget_exhaustion_cancels_all_sessions`) still pass.
- *Also closed (gap 1):* the recorder OWNS its store — it builds and holds the `Cassettes` directly in its instance, and granular reload reuses that instance when the recorder's config is unchanged (F39), so the store survives without the gateway wiring or naming it.

Residual: `PersistSession` is still a built-in no-op stub, and `EmitAudit(AuditRecord)` stays built-in (the universal audit envelope is core domain) — both fine; new effects use `Custom`.

**The recorder, concretely (this is what we build):** ONE plugin, mode-selected — **replay** = a Shortcut (`Fulfill` mapped *from* the cassette, miss = loud); **record** = observe-and-write (pass through, persist the response). Operates on `UnifiedResponse`, so **req/response (`Single`) and SSE (`Stream`)** are the same code. Keyed by **(identity, run)**: identity = `unique_key` override else `hash(normalized request)`; the **`run`** lets the same call be recorded many times and replayed deterministically (F32). Backend is the shared `Store`/cache seam. Collapses `vcr_record` + `vcr_replay` into one. 🟡 building.

## F34 — a passthrough never originates a 401; only the backend (or a configured auth plugin) can 🟢 (spike)

**Invariant.** For a provider with **no auth/credentials plugin configured**, the gateway is a pure relay: it resolves the route (→ `404` if no provider serves the path — that *is* its business, it owns the proxy surface) and forwards. It **does not inspect credentials and does not originate a `401`.** A keyless request is relayed; the **backend** returns the `401`. Re-implementing the upstream's `401` in the gateway is wrong — it duplicates a concern that isn't the passthrough's.

**Corrects the earlier Chapter-1 draft**, which had a `has_api_key()` check emitting `401` — and worse, a *generic* one (`x-api-key` OR `authorization`), baking one vendor's header convention into a vendor-agnostic relay.

**Where the 401 *does* come from (Chapter 2).** The credential header is a **provider fact** (Anthropic needs `x-api-key`, OpenAI needs `Authorization`). Auth + credentials is a **plugin that injects that provider-specific header into the request based on the caller's identity** — a request-mutating `func(req)→Action`. So the caller authenticates to the *gateway* and never sends the provider key; the plugin supplies it. A gateway-originated `401` exists only once that plugin is in the chain (caller failed gateway auth). Until then: not our business.

## F35 — LLM CI testing is a built-in capability of the gateway itself ⭐ (spike, proven) — record/replay is a raw-bytes chain plugin

**The product.** Today's nanogateway tests LLM behavior with a *separate binary* (a harness alongside the gateway) — awful. Here, record/replay is the `recorder` **plugin in the gateway's own chain**, so **you test LLM apps on the exact binary you ship**: record real calls against the model once, replay them deterministically in CI. No second tool, no parallel stack.

**Mechanism (corrected — RAW bytes, not parsed).** The recorder operates on the **raw response** (stream or unary), wire-format-agnostic — *no* `UnifiedResponse`, no translation. Gated by the request (`tensorzero-vcr: <id>` header — the conditional `on:` activation that tests dynamic chain evaluation). Keyed by `(id, hash(raw request))`:
- **HIT** → terminal `FetchRecording { key }` (a Shortcut): `serve` returns the cassette bytes and the upstream is **never dialed** — proven by `dialed().is_empty()`.
- **MISS** → annotate "record under key"; the call `Forward`s for real and `serve` tees the raw response into the cassette.

**Why a chain plugin, not a Forwarder wrapper (corrected earlier mistake):** only a chain Shortcut can express "the request never reached the HTTP client." Wrapping the forwarder can't. So replay = a `FetchRecording` terminal that skips Dispatch; the proof is the dial count (1 on record → still 1 on replay).

**Proven now** (`tests/chapter_1.rs`): the SAME request, twice, through the REAL axum server — first dials + records, second replays with no new dial. The cassette backend (`Cassettes`) is the shared store seam (cache / wire / translation reuse it).

**Faithful for streams too (2026-05, closed).** `Recording.body` is now `Vec<Vec<u8>>` — the response captured **preserving chunk boundaries** (`BodyStream::collect_chunks`), and replay re-streams the same events (`BodyStream::from_chunks`), not one flattened blob. Proven by `recorder_replays_a_stream_chunk_for_chunk` (a 3-event SSE upstream → record → replay yields the same 3 chunks, no re-dial). Unary is just the one-chunk case. (Recording still buffers to capture; true zero-buffer streaming tee is a separate perf concern.) The core action's key is an **opaque `String`** (F40), not `CassetteKey`.

## F36 — auth is a CEL function `request → Identity`; one rule = one middleware = a dynamic chain 🟢 (spike)

**The shape.** Auth is a pure function from the inbound to a claimed `Identity`, and the operator *writes that function in CEL* (`request → (identity-map | null)`). One [`AuthRule`] is one CEL expression; the `auth` plugin (Chapter 2) emits each as one Middleware `auth:<name>` at `Stage::AuthResolve`. Extracting an Identity from a header is a **toy** — its purpose is to introduce CEL as the chain's policy language (routing, limits, budgets are all the same `CEL over typed context` shape later).

**Two rules + a mode make the chain dynamic.** `any` (OR) — first matching rule wins, the rest see an Identity already set and step aside; `all` (AND) — every rule runs and a decline rejects 401, roles unioned. So the *recorded chain* differs by request **and** mode (`[auth:api-key, relay]` vs `[auth:api-key, auth:tenant, relay]` vs `[auth-gate]`→401). This is the testable form of "dynamic evaluation of the chain" — every case is an assertion in `tests/auth.rs`. A trailing `auth-gate` is the 401 net under `any`.

**Is `request → Identity` general enough?** The signature is right; the *input* is what generalizes — auth is really `inbound facts → Identity`. In Direct HTTP the inbound *is* the request (the CEL namespace is `request`); under Indirect traffic the inbound carries claims differently (vendor event, agent-API submission) but the function is the same. We keep `request` as the Chapter-2 instance and don't over-build; the `Identity` produced is already the full two-chain model — the toy only fills the single-principal case.

## F37 — attaching a plugin to one provider = build-time route scoping (`Middleware::applies_to_route`) 🟢 (spike)

**The need.** A plugin must be attachable **globally** or to **one provider** (and, later, one Model / Deployment). Config locality sets the scope: `[plugins.auth]` global vs `[providers.<name>.plugins.auth]` scoped — the *same* config shape, nested. The mount carries a **generic `plugins` map** (`HashMap<LayerName, Value>`, the twin of the top-level `[plugins.*]`) — it **names no plugin**, so attaching a new plugin per-provider never edits `ProviderMount` (the god-struct trap). The gateway injects `ProviderMounts` as a *service*; the `auth` plugin reads its own slice from each mount the same way it reads the global one.

**Why build time, not refine.** Composition refinement (the `[[refine]]` role-bypass mechanism, F23) runs **after** `AuthResolve` — too late to keep a provider-scoped auth Middleware off another provider's chain. So scoping must be decided when the per-route chain is assembled. Added `Middleware::applies_to_route` — the middleware-grained twin of the existing `Layer::applies_to_route` — and the Composer filters on it at build. A scoped rule is simply *absent* from non-matching routes (proven: openai forwards with chain `[relay]` while anthropic 401s). Generic, names no plugin → `core_is_frozen` stays green. **This is the one attach mechanism Models and Deployments reuse.**

## F38 — the read-side enrichment ladder: provider (path) → model (request) → usage (response) 🟢 (spike)

**What the gateway reads, in stages.** A passthrough reads exactly one thing — the **path** → which Provider (Chapter 1). It never opens the body, so it never learns the **model** and counts no tokens. That's deliberate: a relay can't regress on what it doesn't parse, and a `UnifiedCall` (the wire-format-agnostic request view) **earns its place only when something needs it** (`domain/unified.rs` says this explicitly — a passthrough never materializes one).

**Two more reads, two different Stages, each a plugin:**
- **Model** — *request-side* enrichment. Each Provider owns a wire-format parser (`wire/anthropic.rs::parse_request` → `UnifiedCall { model, … }`); an `Enrichment` Middleware materializes it so routing / governance / pricing can read the requested model. Runs before dispatch.
- **Usage** — *response-side* enrichment, necessarily later: token counts live in the **output**, so `extract-usage` is an `Enrichment` Middleware at `Stage::ResponseStream`, reading the reply as it streams back.

The ladder is provider (path) → model (request body) → usage (response body). **Update (2026-05):** rungs 1+2 are now done in `resolve` — it extracts BOTH provider and model (the shared top-level `model` field) into `Resolve{provider, model}` + `ctx`, a *read* not a translation (the relay still forwards the body untouched). "Byte-blind" = **no translation layer** (no `UnifiedCall`, no format conversion), not "no reading." Rung 3 (usage) is response-side and lands with the response chapter; full cross-format/cross-model translation is the targets chapter.

## F39 — hot reload is plugin-granular: diff config, rebuild only what changed; a plugin owns its state 🟢 (spike)

**The principle.** Config is a **Capability DAG of plugins**, evaluated per request into a middleware path. A config change **re-resolves the DAG** into a new composition *version* — but it must swap **only the plugins that changed**. Everything else keeps running *with its state*: rate-limit counters, circuit breakers, connection pools, the recorder's cassette store. Tearing the whole gateway down and rebuilding it **wipes all of that** — so wholesale rebuild is the wrong model. MVCC versioning: in-flight calls keep the version they entered on; new calls get the new one; old versions GC at refcount zero; a config that fails to resolve fails the swap (old stays). Per `design/abstractions-v3/properties.md` → "Hot reload — plugin-granular, no restart".

**Spike status (closed, 2026-06).** Reload is genuinely plugin-granular, and the earlier `Persistent` side-bag is **deleted** — it was a hack that papered over throwing every instance away. The model now:
- Each plugin DECLARES the config it depends on, as a **fingerprint** (`PluginFingerprint = fn(&ConfigSnapshot) -> String`), registered alongside its builder. `relay` reads nothing (constant); `resolve` reads the providers map; `recorder`/`auth` read their own config slice (+ per-provider slices for auth). The core only compares fingerprints for equality — it still names no plugin.
- `Gateway::reload` diffs each active plugin's fingerprint against the prior generation: **unchanged → reuse the existing instance** (its state rides along because it IS the same instance); **changed/new → rebuild**; **removed → absent** (its old instance drops when the last in-flight call on the prior generation releases it — `Arc` refcount, MVCC).
- A plugin owns its own state (the recorder builds and holds its `Cassettes` store directly), so reuse preserves state with no side-bag.
- `Gateway::plugin_instances()` exposes per-plugin instance identity for introspection.

✅ Granular rebuild — `gateway::tests::reload_rebuilds_only_what_changed` (change the recorder's config → only the recorder gets a new instance; change a provider → only `resolve` does; `relay` never rebuilds). ✅ State survives as a consequence — `tests/chapter_1.rs::hot_reload_preserves_plugin_state` (record → reload, recorder block unchanged → replay, no re-dial). ✅ MVCC + fail-fast — `ArcSwap::load`, bad config keeps the previous generation. ⏳ **No explicit drain** on removal yet (relies on `Arc` refcount drop, not an await-drain) — the one remaining piece.

## F40 — the frozen core was importing a plugin type (`CassetteKey`); fixed to an opaque key 🟢 (spike)

**The leak (audit, 2026-05).** `core/runtime/action.rs` had `ReactiveAction::FetchRecording { key: crate::cassette::CassetteKey }` — **core importing the recorder plugin's storage type**, a direct violation of "the core names no concrete plugin." The guard (`tests/core_is_frozen.rs`) didn't catch it because `cassette` wasn't in the FORBIDDEN list.

**The fix.** The action's key is now an **opaque `String`** — core attaches no meaning to it. The plugin that emits the action owns the key's semantics: the recorder produces `FetchRecording { key: cassette_key.as_str().to_string() }`, and `Gateway::serve` (the executor) re-reads it as a `CassetteKey` to hit the store. `cassette` is now in the frozen-guard FORBIDDEN list, so the leak can't regress. (The action name `FetchRecording` stays — a generic "serve a previously-stored response" Shortcut, naming no plugin; only the *key type* was the violation.)

## F41 — config never writes `enable`; presence enables, the floor is automatic; no config → no plugin; plugins pick a backend 🟢 (spike)

**No `enable` list — anywhere.** There is no `enable` field on `ConfigSnapshot` or `GatewayDelta`. A plugin is on because **its config block exists** — `[plugins.<name>]` (global) or `[providers.<p>.plugins.<name>]` (scoped). `ConfigSnapshot::active_layers()` derives the set = `plugins.keys() ∪ per-provider plugins.keys()`, and the `Composer` instantiates exactly that — it never reads an enable list. On top, `resolve` + `relay` are the **automatic floor** (ingress → dispatch): `Gateway::from_config` adds them via `with_floor(&["resolve","relay"])`, which forces those two on by presence so the `Composer` derives them the same way and names nothing. The governance fixtures drive the `Composer` directly *without* the floor — they declare their plugins as empty `[plugins.<name>]` presence blocks too, so even the lowest-level path has no `enable`.

**No config → no plugin (a plugin is never materialized from `Default`).** The rule is just the presence model: with no `[plugins.pricing]` block, `pricing` isn't in `active_layers()`, so it's never even handed to the builder — full stop, no special mechanism. The only thing the plugin adds is refusing to default *itself* into a no-op: a **content-required** plugin (`pricing` needs rates, `budget` needs thresholds) makes its config a **required field** (not `#[serde(default)]`) and its struct is deliberately **not `Default`**, so there is no `unwrap_or_default()` — a present-but-empty `[plugins.pricing]` is a loud parse error, never a silent enrich-nothing shell. Distinct from a **presence-enabled** plugin with *optional settings* (`recorder`: present = on, backend defaults to in-memory) — there a default yields a *working* plugin, which is legitimate. Proven by `config_required_plugin_is_never_built_from_nothing` (no block → absent from `active_layers`; empty block → build error; rates → builds).

**Plugins choose a backend.** A stateful plugin's config block selects its backend behind an interface. The recorder: `[plugins.recorder.backend] kind = "filesystem" \| "memory"` (+ `dir` for filesystem). `Backend::build()` returns an `Arc<dyn Cassettes>`; `FilesystemCassettes` writes one JSON file per recording (the `Cassettes` interface; S3/DB slot in the same way). The recorder builds the store directly in its instance; granular reload reuses that instance when the recorder's config is unchanged (F39), so it survives a reload.

## F42 — a faithful relay returns the upstream's RESPONSE headers (esp. SSE `content-type`) 🟢 (spike)

**Caught in the Chapter-1 review.** The transport `Response` was `{ status, body }` — no headers — so `HttpForwarder` discarded `resp.headers()` and the client never saw the provider's `content-type`, `request-id`, rate-limit headers, etc. That silently broke the chapter's own "faithful relay / SSE stays SSE" promise: without `content-type: text/event-stream`, an SDK can't tell a stream from a body. **Fix:** `Response` now carries `headers: Headers` end-to-end — `HttpForwarder` captures them before `bytes_stream()` consumes the response, `serve` threads them through effectors, `to_axum` re-emits them, and the recorder's `Recording` persists them so **replay is header-faithful too** (`content-type` survives a cassette round-trip). Proven by `relay_returns_upstream_response_headers_over_http` (over the socket) and the extended `recorder_replays_a_stream_chunk_for_chunk` (through a cassette). Header *values* are UTF-8 text (the rare non-text header is skipped on both ingress and egress — documented, not silently implied as "every byte").

## F43 — WireFormat is the format's KNOWLEDGE layer (cheap field reads + translation); `resolve` extracts the model THROUGH it 🟢 (spike: model done; usage/embeddings next)

**The reframe.** `WireFormatAdapter` is not just the *translation* seam (`parse_request → UnifiedCall`, `serialize_*`). It is where **all format-specific reads** live: the requested **model**, **token usage**, finish reason, etc. — each a *cheap extractor* that reads one fact without a full parse. Translation is the heavy path; extraction is the light path; both are the same vendor's knowledge, so both belong on the same per-format adapter. Model extraction (Chapter 1) and usage extraction (the response chapter, `extract-usage`) are the *same shape*: a Middleware delegates to the provider's WireFormat.

**Done (model extraction).** `resolve` no longer hardcodes a `"model"` read. The flow is now: `resolve` resolves the provider → reads the resolved `Upstream`'s `WireFormatId` → gets the adapter from the injected `WireFormatRegistry` → calls `WireFormatAdapter::extract_model(bytes)` (a light read, never `parse_request`). The byte-blind **Passthrough** adapter (and any backend with no modeled format — MCP) returns `None`. Concretely shipped:
- `WireFormatAdapter::extract_model(&self, &[u8]) -> Option<ModelId>` (default `None`); `anthropic-messages` + `openai-chat-completions` implement it; `Passthrough` keeps the default.
- `Provider::wire_format() -> Option<&WireFormatId>` (a *different interface* than transport/routing); `LlmProvider` returns its catalog's format, `McpServer`/`HostOverride` delegate/None.
- `Upstream` carries `wire_format`; the gateway injects `WireFormatRegistry` as a service.
- Proven by `wire::tests::each_format_extracts_its_own_model` (per-format read, passthrough `None`, non-JSON/missing/non-string → `None`) and the existing chapter-1 scenario asserting `model: claude-haiku-4-5` end-to-end.

**Next (same pattern).** `extract_usage(bytes) -> Usage` on the adapter, consumed by an `extract-usage` Middleware on the response (the response chapter).

**Embeddings (in Chapter 1).** Anthropic has **no native embeddings API** (their docs route you to Voyage AI); **OpenAI** does (`POST /v1/embeddings`, body `{"model","input"}`). The OpenAI provider now mounts **both** `/v1/chat/completions` and `/v1/embeddings` as SDK paths, and a chapter-1 scenario relays an embeddings call (`/v1/proxy/openai/v1/embeddings` → `api.openai.com/v1/embeddings`) while `resolve` extracts `text-embedding-3-small` through the OpenAI wire format — proving the passthrough is endpoint-agnostic, not Messages-specific. Still open: a live `examples/openai_embeddings.rs` (real call, needs an OpenAI key) alongside `anthropic_sse.rs`.

## F44 — routing is provider-SUBTREE ownership, not enumerated `sdk_paths`; "modeled routes" is a separate read-capability map 🟢 (spike)

**The reframe (from the Chapter-1 review).** `sdk_paths` as a routing abstraction is wrong: it made the gateway enumerate each vendor path and **404 everything else** — breaking the chapter's own "your SDK works unchanged" promise the moment the SDK hits `/v1/messages/count_tokens`, `/v1/messages/batches/{id}`, `/v1/models`, etc. The clean model the user drove to:
- **Routing = identify the provider, own its whole `/v1/proxy/{id}/**` subtree.** A `RouteMount` now carries a `RouteMatch::{Exact, Subtree}`; a provider mounts ONE `Subtree` at its prefix. `RouteMount::serves(path)` does segment-anchored containment. The resolver/Composer match by `serves`, so **any path under a known provider resolves and forwards** — the gateway **never validates a path** (an unknown route is the *provider's* 404, same as a bad key). The only gateway-issued 404 is an **unknown provider** (no prefix owns it).
- **"Modeled routes" is a separate, smaller concern: read-capability.** A provider declares `modeled: Vec<ModeledRoute{ path, wire_format }>` — the paths where it knows the wire format and can therefore *read* (extract model now, usage later). `Provider::wire_format(stripped_path)` returns the format for a modeled route, `None` otherwise (forward unmodeled). This is NOT an allowlist of what's served — it's "where we can introspect." OpenAI models two formats (Chat, Embeddings); everything else under `/v1/proxy/openai/**` still relays.

`sdk_paths`/`SdkRoute` are gone. Proven by `provider::tests::each_provider_kind_owns_its_subtree`, `models_known_routes_relays_the_rest`, and `subtree_forwards_unmodeled_subpaths` (an unmodeled sub-path forwards with the prefix stripped; an unknown provider 404s). Behavior change vs the old exact-match: a sub-path on a *known* provider now forwards instead of 404 — the intended passthrough semantics.

## How to use this file

- When the spike forces a concept to bend, add a finding here *before* fixing the code, so the doc-side change isn't lost.
- When a v3 doc gets revised to match a finding, flip its status to 🟢 and note the commit/PR.
- This file is the agenda for the next `design/abstractions-v3/` revision pass.
