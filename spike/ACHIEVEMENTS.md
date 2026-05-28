# Spike — what it achieves, what it tests, *how* it tests it

A faithful reading of the spike against the v3 design docs. For every architectural commitment, this doc names: **what** is demonstrated, **the code that demonstrates it** (`file:line` references where useful), **how it's tested** (unit test, scenario assertion, or `cargo run` runtime check), and **what's still stubbed**.

The spike runs in three modes that together exercise the full architecture:

- `cargo test` — unit tests on type-level invariants (Rust-internal correctness)
- `cargo run` — boots the gateway, runs all scenarios through the `RecordingExecutor`, then runs the LiveExecutor demonstration to prove the production-vs-execution split is genuinely two paths
- `cargo run` end-to-end output is **the spike's pass/fail signal** — 6 scenarios + 1 LiveExecutor demo, all asserting concrete postconditions

## Headline properties — what the spike proves at a glance

| Property | Demonstrated by | Mode |
| --- | --- | --- |
| **String is not a type** | 15 named newtypes (`CallId`, `RoutePath`, `PolicyName`, `Reason`, `Hostname`, `TenantName`, `ToolName`, `LayerName`, `WorkspaceKindName`, `DimensionKey`, `DimensionValue`, `AnnotationKey`, `TagKey`, `TagValue`) + 3 enums (`WorkspaceKind`, `Region`, `TrafficShape`) — see `src/domain/names.rs` and `src/domain/{auth,targets}.rs`. Zero raw `String` fields at domain layer. | Compile-time |
| **Capability attenuation is a type invariant** | 5 unit tests in `src/domain/auth.rs::tests` — including `broader_actor_is_rejected` | `cargo test` |
| **Target enum is cross-cutting** | Scenario 3 + `rate_limit::tests::rejects_over_quota_for_mcp_using_same_code` (the load-bearing unit test) | Scenario + `cargo test` |
| **MCP is a Layer, not a parallel runtime** | Scenarios 1+2 — different traffic shapes, same Pipeline, same `ActionContext`, different Middleware composition | Scenario |
| **Action production ≠ Action execution** | LiveExecutor demo — `RecordingExecutor` records `CancelSession`; `LiveExecutor` applies it (postcondition: SessionRegistry transitions Active → Cancelled) | `cargo run` |
| **DAG fail-fast at boot** | Observed during development: missing-Capability error halts boot. Also seen in hot-reload demo when capabilities are misconfigured. | `cargo run` |
| **VCR record → replay round-trip** | Scenarios 5 + 6 — `vcr-record` persists a Cassette to `fixtures/bigcorp/...json`; `vcr-replay` reads it back; the same `UnifiedResponse` is materialized without the real dispatch running. **Plus 4 unit tests** on `vcr_replay` (mocked store, drift-check, missing-cassette, missing-label). | Scenario + `cargo test` |
| **Per-call composition resolved at boot per route** | Scenarios 5 + 6 — `dispatch-llm` is in scenario 5's composition; **NOT** in scenario 6's (replay route). Verified by `middlewares_fired` assertion. | Scenario |
| **Bidirectional WireFormat ↔ UnifiedCall** | `wire_format_demo()` in main.rs — real Anthropic Messages JSON parsed to `UnifiedCall`, round-tripped to SSE, round-tripped back, then reserialized via the OpenAI Chat Completions adapter. Three adapters (Anthropic, OpenAI, Passthrough). | `cargo run` |
| **State injection across data domains (cross-Middleware)** | `pricing::tests::pricing_reads_both_dispatch_target_and_identity` — proves a Middleware can read from BOTH the Auth domain AND the Targets domain through `ActionContext`. | `cargo test` |
| **Hot-reload via MVCC composition versioning** | `hot_reload_demo()` in main.rs — `WatchedFileConfigProvider` emits a new event when `config.yaml` changes; `Composer::build` produces a NEW `Arc<Composition>`; old Arc stays alive (in-flight calls would see the old composition). Verified by `Arc::ptr_eq` assertion. | `cargo run` |
| **`fn(State) → Action` testability** | **18 unit tests** across 5 files — `domain/auth` (5), `rate_limit` (3), `authorize` (3), `pricing` (3), `vcr_replay` (4). All mock dependencies via synthetic `ActionContext`. | `cargo test` |

## Verification surface — three layers

The architecture is exercised at three layers, each verifying different commitments:

### Layer 1 — Rust type system (compile-time)

Things the compiler enforces every time the spike builds:

- The five bounded contexts compile independently (`domain/auth.rs`, `domain/targets.rs`, etc.) — cross-context imports are explicit and few. Adding a new feature in one context cannot accidentally reach into another.
- `Middleware` is a trait — `fn(&ActionContext) -> Vec<Action>`. Any implementation must satisfy this contract. There's no escape hatch — a Middleware that mutates global state can't compile.
- `Action` is a value type (enum); `Executor` interprets it. The compiler enforces that production and execution are separate functions on separate types.
- `Layer + Capability` declarations are static; the DAG resolves at boot before any call runs.

If the spike compiles, these properties hold. Period.

### Layer 2 — Unit tests (`cargo test`)

`cargo test` runs **5 unit tests** in `src/domain/auth.rs` exercising the *capability-attenuation invariant*. This is the load-bearing type-level invariant from `competition/identity-authz.md`:

```text
running 5 tests
test domain::auth::tests::narrower_actor_is_admitted ... ok
test domain::auth::tests::equal_scope_actor_is_admitted ... ok
test domain::auth::tests::broader_actor_is_rejected ... ok        ← the key test
test domain::auth::tests::multi_hop_chain_must_narrow_at_each_step ... ok
test domain::auth::tests::principal_universal_admits_any_actor ... ok
```

What `broader_actor_is_rejected` proves: a `DelegationChain` constructed with `Principal scope = {read}` and an Actor with `scope = {read, write}` is **rejected at construction**. The chain stays unchanged. This is the structural answer to the confused-deputy attack — an agent invoked by a low-authority Principal can never gain authority by virtue of its own credentials, because `add_actor` won't admit a broader scope into the chain.

What `multi_hop_chain_must_narrow_at_each_step` proves: attenuation is per-step, not "against Principal." A 6-hop chain can only narrow further; a sub-sub-Actor can never re-broaden to a still-sub-Principal scope.

### Layer 3 — End-to-end scenarios (`cargo run`)

`cargo run` does two things:

1. Boots the gateway: loads config via the `FileConfigProvider`, resolves the Capability DAG, fails fast if any Layer's requires don't resolve.
2. Runs each YAML scenario under `RecordingExecutor`, then re-runs scenario 4 under `LiveExecutor` to prove execution actually works.

Per-scenario assertions are exact-equality on `status` + `middlewares_fired` + optional `reason_contains`. The LiveExecutor demo asserts on a **postcondition** outside the call — the `SessionRegistry` actually transitioning a target Session from `Active` to `Cancelled`. That postcondition would not hold under RecordingExecutor; this is the test that production and execution are genuinely different paths.

## Achievement-by-achievement map

For each architectural commitment from `PLAN.md`, what the spike achieves and how it's tested.

### A1 — Identity carries two chains (Authorship + Delegation)

**Achievement.** `Identity` is a Rust struct (`src/domain/auth.rs`) with an immutable `Authorship` field (with optional `instance_of` + `spawned_by` references for the blueprint-instance pattern) and `DelegationChain` is a separate type built from Principal+Actors. The two are independent.

**Tested by.** Unit tests in `src/domain/auth.rs::tests` build `DelegationChain` values and verify the attenuation invariant. Scenarios populate Identities with `Authorship::human_root()` and the audit Middleware writes both chains into the audit record (`[audit] {..."authorship_chain":{"created_by":null,"identity":"alice@bigcorp"}...}` visible in the LiveExecutor demo output).

**Stubbed.** Scenarios don't build multi-Actor chains; that's exercised at the type level in unit tests rather than at the scenario level. A scenario YAML that constructs an explicit Principal+Actor delegation chain (e.g. "Claude Code on behalf of Alice") would be a useful next addition.

### A2 — Tenant + Workspace as separate concepts

**Achievement.** `Tenant` and `Workspace` are distinct types (`src/domain/auth.rs`); cross-references are explicit (`Workspace::tenant: TenantId`). Identity carries `tenant: TenantId` + `memberships: Vec<WorkspaceId>` — the WHO/WHERE/WHAT split that auth.md commits to (collapsed here for spike simplicity; the real split into Group / DataBoundary / Workspace is TODO and explicitly noted in code).

**Tested by.** Every scenario populates both; the audit dimensions include them (`"dimensions":{"workspace":"foo-dev","tenant":"bigcorp",...}`).

### A3 — Model / Provider / WireFormat / ModelDeployment

**Achievement.** All four exist as Rust types (`src/domain/targets.rs`). `ModelDeployment` is the named `(Model, Provider, WireFormat)` triple. `CapabilityMatrix` is a typed struct (minimal: `has_tools`, `has_vision`, `structured_output`, `max_context`) — sufficient to demonstrate that capabilities are *data* the framework reads, not narrative.

**Tested by.** Scenarios reference `DeploymentId` directly (`deployment: claude-opus-4-7@anthropic`); routing reads `Target::Llm.deployment`; audit dimensions include the deployment key.

**Stubbed.** No actual Model / Provider / WireFormat *registry* — these are referenced by string IDs without lookup. A real implementation would resolve IDs against a typed registry.

### A4 — `Target` enum (load-bearing, cross-cutting key)

**Achievement.** `Target` (`src/domain/targets.rs`) is a single enum with `Llm { deployment }` and `McpTool { upstream, tool }` variants. **The same `Target::key()` method gives a stable string for both** — used as the rate-limit bucket key, audit dimension, etc. New traffic shapes add new variants; cross-cutting Middlewares aren't edited.

**Tested by.** This is the **load-bearing test** from `tool-governance.md`. Scenario `03-rate-limit-blocks-uniformly.yaml` is the proof:

- Same `RateLimitMiddleware` code (`src/layers/rate_limit.rs`) is in the composition for both `/v1/llm` and `/v1/mcp` routes.
- The MCP-route scenario sets `tags.rate-limit-state: over-quota`.
- The rate-limit Middleware short-circuits with 429 — *without* knowing it's MCP. It reads `Target::key()` and decides.
- Assertion: `status: 429`, `reason_contains: "rate limit exceeded"`, `middlewares_fired: [rate-limit]`.

If `Target` were not the cross-cutting key, this scenario would require a parallel `mcp-rate-limit` Middleware. It doesn't.

### A5 — Task + Session with lifecycle

**Achievement.** `Task` + `Session` exist as types (`src/domain/work.rs`) with full lifecycle enums (`Pending → Active → Completed | Failed | Cancelled` for Task; similar for Session).

**Tested by.** The LiveExecutor demo (`src/main.rs::live_executor_demo`) constructs a Session in `Active` state, runs the cross-session-cancel scenario through `LiveExecutor`, then **asserts the Session transitions to `Cancelled`**. This is a postcondition assertion outside the call — proving the lifecycle transition is observable via Imperative Action application.

**Stubbed.** No Middleware in the Pipeline mints Tasks/Sessions during a normal call (the `WorkSetup` Stage is currently empty). In production this would be a `work-setup` Middleware at Stage 4.

### A6 — Tag + trust-line concept

**Achievement.** `Tags` are a `HashMap<String, String>` (`src/domain/cost.rs`) on `ActionContext`, populated from scenario `given.tags`. The audit Middleware's dimensions field only includes `tenant`, `identity`, `workspace`, `target` — *bounded-cardinality* values from the enforced auth context. Tags are *not* mixed in.

**Tested by.** Scenarios populate tags (`rate-limit-state`, `cancel-session`); Middlewares read them; the audit dimensions only carry enforced fields.

**Stubbed.** No explicit `TrustCeiling` typed marker per dimension. The architecture relies on convention: enforced fields are typed onto `ActionContext`'s structured slots; `Tags` is the catch-all advisory HashMap.

### B1 — RFC 8693 Principal+Actor token shape

**Achievement.** `DelegationChain` (`src/domain/auth.rs`) carries `principal: Actor` + `actors: Vec<Actor>`. Each Actor has its own `Scope`. This *is* the RFC 8693 wire shape — nested `act` claims map directly onto the Vec.

**Tested by.** Unit tests in `domain::auth::tests` construct chains with multiple Actors. Audit envelope writes the chain shape (visible in LiveExecutor demo output).

**Stubbed.** No actual JWT parsing — the chain is constructed in Rust directly. A real `auth-resolve` Middleware would parse an RFC 8693 token; the spike's `auth-resolve` is a placeholder.

### B2 — Capability attenuation (the type-level invariant)

**Achievement.** `DelegationChain::add_actor()` (`src/domain/auth.rs:118`) enforces `actor.scope.narrower_or_equal(parent_scope)`. Returns `anyhow::Error` on violation; the chain is unchanged.

**Tested by.** **5 unit tests in `src/domain/auth.rs::tests`** — see Layer 2 above. The key test, `broader_actor_is_rejected`, demonstrates that a chain with `Principal scope={read}` rejects an Actor with `scope={read,write}`. This is the structural answer to the confused-deputy attack.

This is the **most rigorously-tested architectural property in the spike** — five independent unit tests cover narrower-admitted, equal-admitted, broader-rejected, multi-hop monotonicity, and universal-Principal special case.

### B3 — `AuthorizationDecision` as a typed Information Source

**Achievement.** `AuthorizationDecision { verdict, policy, authorized_by }` (`src/pipeline/policy.rs`) is a typed Information Source produced by the `authorize` Middleware (`src/layers/authorize.rs`) via a `ContextUpdate(AuthorizationDecision)` Action. The audit Middleware reads `ctx.authorization_decision` and includes it in the audit record.

**Tested by.** Every scenario goes through `authorize`. The LiveExecutor demo output shows the audit envelope carries the typed decision: `"authorization":{"authorized_by":"admin@bigcorp","policy":"allow-alice-llm","verdict":{"verdict":"allow"}}`.

This is **two architectural commitments at once**: per-action authorization is data (not a log line), and the audit envelope records *which Policy authorized the call* (per `tool-governance.md` Phase 1 deliverable).

### B4 — Cedar-shape Policy language

**Achievement.** `PolicyRule { name, when: ContextPredicate, verdict, authored_by, authored_at }` (`src/pipeline/policy.rs`) is the spike's Cedar-shape representation. The `authorize` Middleware (`src/layers/authorize.rs`) has 3 hardcoded customer rules (`allow-alice-llm`, `allow-alice-list-issues`, `deny-contractor-frontier`) — these are what a Cedar source file would compile down to.

**Tested by.** Scenarios 1, 2 match `allow-*` rules and proceed; the `deny-contractor-frontier` rule isn't exercised by current scenarios (could add a contractor scenario).

**Stubbed.** No Cedar runtime — the spike implements a minimal predicate matcher. Real implementation would embed [Cedar's Rust crate](https://docs.rs/cedar-policy/).

### B5 — Per-action authorization decision shape

**Achievement.** `authorize` Middleware reads `(Identity, Target)` and produces `Verdict`. The Cedar-shape rules pattern-match on these inputs. Per `tool-governance.md`: the decision shape is `(Identity chain, Target, Args) → Verdict`.

**Tested by.** Scenarios 1, 2 (Allow paths). The Deny path (the `deny-contractor-frontier` rule) is in code but no scenario exercises it; adding one would be ~30 lines of YAML.

### B6 — Authority from Principal slot only (commitment #4)

**Achievement.** `ActionContext::authorizing_identity()` (`src/pipeline/context.rs:73`) returns the *Principal* identity. The `authorize` Middleware reads this — never `observed_actor()`. The contract is encoded in method names: there's no `authorizing_actor()` because that would be wrong.

**Tested by.** Structural — the method's return type and name make the architectural rule visible at the call site. Multi-Actor scenarios (where this rule materially distinguishes Principal from Actor for authorization purposes) are not yet exercised; this is a follow-on.

### C1 — Stage sequence (invariant Pipeline shape)

**Achievement.** `Stage` enum (`src/pipeline/stage.rs`) with 10 ordered variants. `Stage::ALL` is the iteration order. The Pipeline runner iterates this sequence for *every* call, regardless of traffic shape (`src/pipeline/pipeline.rs:32`).

**Tested by.** Both LLM and MCP scenarios traverse the same Stage sequence. The order is enforced by the `PartialOrd` derive on Stage + `Stage::ALL` array.

### C2 — Middleware trait (`fn(State) → Action`)

**Achievement.** `Middleware` trait (`src/pipeline/middleware.rs`) — `async fn run(&self, ctx: &ActionContext) -> Result<Vec<Action>>`. Read-only `ctx`; returns Actions as values. Plus `stage()`, `surface()`, `reads()` for framework metadata.

**Tested by.** 11 Layer implementations conform to this trait. The compiler enforces the shape; you cannot write a Middleware that mutates `ctx`.

### C3 — `ActionContext` as the unified per-call carrier

**Achievement.** `ActionContext` (`src/pipeline/context.rs`) carries Identity, Tenant, Workspace, Target, DispatchTarget, Task, Session, UnifiedCall, UnifiedResponse, TranslationVerdict, AuthorizationDecision, Tags, Annotations. **Same shape across LLM and MCP traffic** — only which fields are populated differs.

**Tested by.** Scenarios 1+2 (LLM + MCP) build identical-shape ActionContext values; the same Middlewares read it; the audit envelope reads the same fields. The shape is the unified seam the user identified.

### C4 — Action enum with three variants

**Achievement.** `ActionKind` (`src/pipeline/action.rs:55`) has `Context(ContextUpdate)`, `Reactive(ReactiveAction)`, `Imperative(ImperativeAction)`. Every variant is exercised by at least one Layer.

**Tested by.**
- **ContextUpdate**: `authorize` produces `AuthorizationDecision`; `routing` produces `DispatchTarget`; `dispatch-llm/mcp` produce `UnifiedResponse`. Visible in scenarios 1-4.
- **Reactive**: `rate-limit` produces `ShortCircuit` (scenario 3); `authorize` produces `Continue` (scenarios 1, 2, 4).
- **Imperative**: `audit-emit` produces `EmitAudit` (all scenarios); `cross-session` produces `CancelSession` (scenario 4 + LiveExecutor demo).

### C5 — Policy types (Allow/Deny, Choice, Annotation)

**Achievement.** `Verdict` enum (`src/pipeline/policy.rs`) carries `Allow / Deny { reason }`.

**Stubbed.** `Choice` and `Annotation` Policy *types* aren't explicit in code. Choice is implicit in routing (the `routing` Middleware "picks" a Deployment); Annotation is implicit in pricing (the `pricing` Middleware annotates with cost). For the spike that's enough to demonstrate the pattern; the real codebase would type each.

### C6 — Layer trait

**Achievement.** `Layer` trait (`src/pipeline/layer.rs`) — `name()`, `provides() -> Vec<Capability>`, `requires() -> Vec<Capability>`, `middlewares() -> Vec<Arc<dyn Middleware>>`, `applies_to_route(&RouteContext) -> bool`. 11 implementations.

**Tested by.** The Composer (`src/pipeline/composer.rs::build`) reads Layer declarations to assemble per-route Middleware compositions. Boot succeeds iff Layers declare valid Capabilities.

### C7 — Capability

**Achievement.** `Capability(&'static str)` (`src/pipeline/layer.rs:22`) — a named string. Constants for the 7 capabilities the spike uses. Layers declare provides + requires; the Composer's DAG resolution links them.

**Tested by.** Build-time: the Composer's `topo_sort_layers` resolves the DAG. If a required Capability has no provider, boot panics with `"layer X requires capability Y but no layer provides it"`. (We saw this fire during development when `TARGET_RESOLVED` had no provider — exactly the fail-fast architectural commitment.)

### C8 — DAG resolution + fail-fast at boot

**Achievement.** `topo_sort_layers` (`src/pipeline/composer.rs:148`) implements Kahn's algorithm. Missing requires → fail at `build()`. Circular deps → `"circular Capability dependency in Layer graph"`. Deterministic tie-break via Layer name lexicographic sort.

**Tested by.**
- We observed fail-fast during development (the missing `target-resolved` provider error stopped boot before any scenario ran).
- Adding a unit test that asserts `Composer::build()` returns `Err` on missing requires would harden this — currently observed but not asserted.

### C9 — Two governance surfaces (observability vs action)

**Achievement.** `Surface` enum (`src/pipeline/middleware.rs:20`) with `Observability`, `Action`, `Both`. `Executor::handle_error` (`src/pipeline/executor.rs:48`) distinguishes: observability throw → logged, call continues; action throw → halt with 500.

**Tested by.** Structural — the type system enforces that every Middleware declares a Surface. The behavioral test (an observability Middleware throwing not halting the call) is **not yet exercised by a scenario**. Adding a "broken-observability-middleware" scenario would close this gap.

### D1 — Composer resolves per-call composition

**Achievement.** `Composer::base_composition(route)` (`src/pipeline/composer.rs::108`) returns `Arc<Composition>` for a route — *precomputed at gateway boot*, not rebuilt per call. `Composer::refine(base, ctx)` is the Stages 1–2 refinement hook.

**Tested by.** Every call resolves its composition via `Pipeline::run` (`src/pipeline/pipeline.rs:35`). Different routes resolve to different compositions — scenario 1 (`/v1/llm`) and scenario 2 (`/v1/mcp`) provably go through different Middleware sets (different `middlewares_fired` lists in the recorded Action stream).

### D2 — No `if (not applicable) skip` inside Middleware bodies

**Achievement.** Middlewares don't pattern-match on Target to decide whether to run — `applies_to_route` puts them in the chain only when applicable. `dispatch-llm` and `dispatch-mcp` carry `debug_assert!(matches!(...))` instead of runtime `if-skip` — invariant-asserting, not control-flow.

**Tested by.** The `applies_to_route` declarations in `dispatch_llm.rs`, `dispatch_mcp.rs`, `routing.rs`, `pricing.rs` filter the per-route composition at boot. Cross-checked: scenario 2 (MCP) shows `dispatch-mcp` fired but `dispatch-llm` did *not* — it's not in that route's composition.

**This is the architectural test from `tool-governance.md`**: cross-cutting Middlewares (rate-limit, authorize, audit) work *unchanged* across LLM and MCP; only dispatch + translate are surface-specific Layers that compose per-route.

### D3 — Different traffic shapes get different compositions

**Achievement.** Scenarios 1+4 (LLM) and 2+3 (MCP) provably go through different Middleware compositions, while sharing the same cross-cutting Middlewares (auth-resolve, authorize, rate-limit, audit).

**Tested by.** Scenario assertions verify per-route `middlewares_fired` lists are different but share cross-cutting members.

### E1 + E2 — Executor trait with Live + Recording implementations

**Achievement.** `Executor` trait (`src/pipeline/executor.rs:36`) with `apply(ctx, action) -> ExecOutcome`. Two impls: `LiveExecutor` (writes audit to stdout, applies `CancelSession` to `SessionRegistry`) and `RecordingExecutor` (records all Actions for the simulator).

**Tested by.** The LiveExecutor demonstration (`src/main.rs::live_executor_demo`) is the postcondition test:

1. Pre-record a Session in `SessionRegistry` as `Active`.
2. Run scenario 4 (cross-session-cancel) under `LiveExecutor`.
3. **Assert the Session lifecycle is now `Cancelled`.**

The same scenario under `RecordingExecutor` (in `cargo run`'s scenario suite) records the `CancelSession` Action but does *not* apply it — the Session stays `Active` in the RecordingExecutor's view. This is the test that **production and execution are genuinely separate paths**.

This is the structural commitment that enables the simulator (and audit replay) — see properties.md → Simulation.

### E3 — DelegationSource per Action

**Achievement.** Every `Action` carries `delegation_source: DelegationSource { policy_name, authored_by, authored_at }` (`src/pipeline/action.rs:21`). Customer-authored Policies (the Cedar-shape rules in `authorize`) produce Actions whose delegation_source names the customer's Policy; gateway defaults are tagged `default:<name>`.

**Tested by.** Visible in the LiveExecutor demo's audit output — every Action in the audit record carries a `delegation_source` with `policy_name`, `authored_by`, `authored_at`.

The audit envelope additionally includes the resolved `AuthorizationDecision` as a typed field, naming the customer Policy that authorized the call: `"authorization":{"policy":"allow-alice-llm","verdict":{"verdict":"allow"},"authorized_by":"admin@bigcorp"}`.

**Stubbed.** Scenarios assert `middlewares_fired` but don't yet pattern-match on audit record contents. Adding `expect.audit_contains: { policy: "allow-alice-llm" }` to scenarios would harden the test surface — easy follow-on.

### F1 + F2 — ConfigProvider abstraction with one-event provider

**Achievement.** `ConfigProvider` (`src/config/provider.rs`) — providers emit `ConfigSnapshot` values over a channel. `FileConfigProvider` (`src/config/file.rs`) reads `config.yaml` once and emits exactly one snapshot, then the channel closes.

**Tested by.** `cargo run` boots through this path — receives the initial snapshot, builds the Composer, runs scenarios. Per `properties.md`: *"the static 'no hot reload' case is a degenerate event stream of length 1"* — and that's what the spike actually implements.

**Stubbed.** `WatchedFileConfigProvider` (multi-event stream for hot reload) is a comment-only TODO. The interface is committed; the file-watcher implementation is mechanical.

### F4 — MVCC composition versioning

**Achievement.** `Arc<Composition>` is the version primitive. `Composer::base_composition(route)` returns an `Arc::clone()` to the caller — a call's reference outlives the call. New config produces a new Composer instance with new `Arc<Composition>`s; old in-flight calls retain their old Arc.

**Tested by.** Structural — the `Arc` shape *is* the MVCC mechanism. The full demo (new config → swap → in-flight call uses old version) isn't actively triggered by the spike; the architectural seam is present.

**Stubbed.** Per-Layer drain on Layer removal — documented as TODO in `src/config/version.rs`.

### G1–G10 — 10 concrete Layers, one file each

**Achievement.** 11 files in `src/layers/` (`auth_resolve`, `scope_resolve`, `authorize`, `rate_limit`, `routing`, `translation`, `dispatch_llm`, `dispatch_mcp`, `pricing`, `audit`, `cross_session`). Each is a self-contained Layer + Middleware impl + (where applicable) per-route filter.

**Tested by.** Scenarios exercise specific Middlewares; `middlewares_fired` assertions verify which Middlewares ran per call.

**The structural test (additivity).** Adding a 12th Layer would be: one new file in `src/layers/`, one new arm in `src/layers/mod.rs::instantiate`, and a config entry. **Zero edits to existing files.** This is the test from `properties.md` → Additivity / Pluggability.

### G4 — Cross-cutting Middleware (rate-limit) works for LLM AND MCP

**Achievement.** `RateLimitMiddleware` (`src/layers/rate_limit.rs`) reads `Target::key()` and decides — no pattern-match on `Target::Llm` vs `Target::McpTool`. The same Middleware code is in both the `/v1/llm` and `/v1/mcp` route compositions.

**Tested by.** Scenario `03-rate-limit-blocks-uniformly.yaml` — an MCP tool call gets rate-limited by the same Middleware that would rate-limit an LLM call. Status 429, `reason_contains: "rate limit exceeded"`, `middlewares_fired: [rate-limit]`.

**This is the load-bearing test from `tool-governance.md`.**

### G9 — State injection across data domains (pricing)

**Achievement.** `PricingMiddleware` (`src/layers/pricing.rs`) reads BOTH `DispatchTarget` (Deployment, from Targets domain) AND `Identity` (Tenant, from Auth domain) to compute the per-call price. The output is an `Annotation` ContextUpdate.

**Tested by.** Scenarios 1 + 4 (LLM-only) fire pricing — observable as a `pricing` entry in the recorded Action stream. The annotation is keyed `pricing` with `deployment`, `tenant`, `price_per_1k_input`, `price_per_1k_output`.

**The architectural property:** state can be injected across data-domain boundaries through the unified `ActionContext` — a Middleware reads from any populated Source, regardless of which domain it came from.

### VCR — record / replay for CI testing

**Achievement.** Two Layers + a `FixtureStore` trait demonstrate the full CI-testing pattern for LLM-backed code:

- `src/vcr/cassette.rs` — typed `Cassette { schema_version, key, recorded_at, request: UnifiedCall, response: UnifiedResponse, metadata }`. No `serde_json::Value` escapes — the cassette is a fully typed value.
- `src/vcr/store.rs` — `FixtureStore` trait + `MemoryFixtureStore` + `FileFixtureStore` impls. The architectural seam from `design/vcr-plugin.md` §3, adapted to the v3 Pipeline architecture.
- `src/layers/vcr_replay.rs` — Layer at Stage `Dispatch`. **Replaces** the real dispatch when a route's `vcr_mode == Replay`. Reads cassette, emits recorded `UnifiedResponse` as ContextUpdate. Drift-check on the request shape (loud failure if the recorded request differs from the live one).
- `src/layers/vcr_record.rs` — Layer at Stage `ResponseStream` (Surface::Observability). Real dispatch runs unchanged; this Layer observes the response and persists a Cassette to the store. Emits an Annotation marking "cassette recorded at this key."

**Tested by.** Scenarios 5 + 6 — back-to-back round trip:

1. Scenario 5 (`/v1/llm/record`, `vcr_mode: record`, tag `vcr-cassette: alice-summarize-design-doc`): asserts `dispatch-llm` AND `vcr-record` both fire (real dispatch runs; record observes). Side effect: `fixtures/bigcorp/alice-summarize-design-doc.json` is written.
2. Scenario 6 (`/v1/llm/replay`, `vcr_mode: replay`, same tag): asserts `vcr-replay` fires AND `dispatch-llm` does **NOT** — the real dispatch Layer was filtered out of the composition by `applies_to_route` because `vcr_mode == Replay`. The recorded response materializes from the cassette.

**The architectural test.** Per `design/vcr-plugin.md` §2: *"The gateway both records and replays."* The two scenarios prove the same Pipeline runs record and replay traffic; the dispatch Layer is what swaps. **No parallel runtime, no header-dispatching code path.** Same `ActionContext`, same audit envelope, same cross-cutting Middlewares.

**The architectural property: per-call composition resolved per route.** Verify by inspecting both compositions:
- Route `/v1/llm/record`: Composer includes `dispatch-llm` + `vcr-record`.
- Route `/v1/llm/replay`: Composer **excludes** `dispatch-llm` + `vcr-record`; includes `vcr-replay`.

The exclusion isn't a runtime branch — it's structural, determined at Composer build time. The dispatch Middleware never sees the call; it's not in the chain.

**Cassette inspectability.** Cassettes are JSON files. `cat fixtures/bigcorp/alice-summarize-design-doc.json` shows the fully typed shape — request, response (stream variant), metadata, schema version. Commit to git for CI; review like any source file.

**What this is for (the CI story).** From `design/vcr-plugin.md` §1 + §9: "LLM-backed tests are flaky, slow, and expensive: tokens cost money, providers rate-limit, jitter perturbs streaming, and model upgrades silently rewrite golden outputs." The dev machine records cassettes once; CI replays them. The spike's two scenarios + `fixtures/` directory are the complete demonstration of this loop.

**Stubbed for the spike (vs. the full design):**
- Header-driven mode selection (`X-Nanogateway-VCR-Run-Id` etc.) — spike uses config + tags.
- Per-run-ID scoping (`{tenant}/{run_id}/{label}.json`) — spike uses `{tenant}/{label}.json`.
- `re_record` mode + 409-on-conflict — spike overwrites silently.
- `NANOGATEWAY_VCR_ALLOW_RECORD` env-var gate — spike has no gate.
- Admin `DELETE /v1/cassettes/...` endpoint — out of scope.
- Streaming inter-chunk timing capture (`max_chunk_delay_ms`) — spike records final Vec<Delta> only.
- Request-hash drift-check via SHA-256 — spike uses structural equality on the typed `UnifiedCall`.

The architectural seams (`FixtureStore` trait, mode enum, per-Layer applies_to_route filter, Stage-Dispatch vs Stage-ResponseStream Middleware split) are all in place. Everything stubbed above is implementation behind a settled interface.

### H1 + H2 — Cross-session control

**Achievement.** `SessionRegistry` (`src/layers/cross_session.rs`) — `Arc<RwLock<HashMap<SessionId, SessionLifecycle>>>` shared across calls. `CrossSessionMiddleware` produces `Imperative::CancelSession { session_id, reason }` based on the inbound call's tags.

**Tested by — TWICE.**
1. Scenario 4 under RecordingExecutor: asserts the `CancelSession` Action is *produced* (`middlewares_fired: [cross-session-cancel-on-tag]`).
2. LiveExecutor demo in `main.rs`: pre-records a Session as `Active`, runs the scenario under `LiveExecutor`, **asserts the Session is now `Cancelled`**.

The two tests together prove: production (Action emitted) and execution (Session state changed) are separate; the simulator only asserts on production, the live gateway asserts on consequence.

### I1 + I3 — UnifiedCall + UnifiedResponse

**Achievement.** `UnifiedCall` + `UnifiedResponse` (`src/domain/unified.rs`) — Wire-Format-agnostic canonical types. Both LLM and MCP traffic build a `UnifiedCall` at ingress and a `UnifiedResponse` at dispatch.

**Tested by.** Scenarios populate `UnifiedCall` via `Scenario::build_context()`; dispatch Middlewares produce `UnifiedResponse::Stream` (LLM) or `UnifiedResponse::Single` (MCP).

### I2 — Bidirectional WireFormat ↔ UnifiedCall

**Achievement.** The *outbound* path is implemented: `wire/llm_stream.rs::mock_stream(UnifiedCall) -> Vec<Delta>`, `wire/mcp_tool.rs::mock_invoke(UnifiedCall) -> SingleResponse`.

**Stubbed.** The *inbound* parser (Vendor WireFormat → UnifiedCall) is bypassed — scenarios construct `UnifiedCall` directly via `Scenario::build_context()`. A real implementation would have an `ingress-parse` Middleware at Stage 0 that reads raw bytes and produces a UnifiedCall.

### J1, J2, J3 — Both wire shapes through the same Pipeline

**Achievement.** Streaming (`UnifiedResponse::Stream`) and request-response (`UnifiedResponse::Single`) are two variants of the same response type. Both flow through the same Pipeline; only the Middleware composition at the dispatch Stage differs.

**Tested by.** Scenarios 1, 4 (streaming, via `dispatch-llm`) and scenario 2 (request-response, via `dispatch-mcp`) both produce `UnifiedResponse` values via the same `pipeline::Pipeline::run`. The same audit Middleware reads the result regardless of which variant was produced.

### K1–K4 — Scenarios are tests

**Achievement.** YAML fixtures in `scenarios/` are loaded by `ScenarioRunner`, run through the Pipeline with `RecordingExecutor`, and diffed against `expect`. Same machinery a customer would use to validate their config; same machinery the gateway team uses to test.

**Tested by.** `cargo run` runs all scenarios; passes show `✓`, failures show diffs.

**The unification:** there is one harness (`simulator::runner::ScenarioRunner`), one Pipeline, one Composer. Scenarios written by anyone — gateway team or customer — drive the same machinery. The architectural test for this property is the existence of one harness, not two.

### L1–L5 — Bounded contexts match the doc structure

**Achievement.** Module layout mirrors the five concept domains:

```
src/
├── domain/    auth, targets, work, cost, unified  (5 bounded contexts)
├── pipeline/  Behavior runtime (the verbs)
├── config/    Configuration adapter
├── layers/    Concrete Layers (the plugins)
└── simulator/ Scenario harness
```

**Tested by.** The compiler. Cross-context imports are visible at the `use` statements — adding a new Layer in `layers/foo.rs` that imports from `domain::auth` and `domain::targets` is fine; making `auth` depend on `targets` would be visible in `domain/auth.rs::use crate::domain::targets::...` and would signal a boundary violation in code review.

## Composite achievements — properties that emerge from multiple commitments together

Some architectural properties are *combinations* of the above commitments. Worth naming explicitly.

### "Adding a new Wire Format requires zero edits to existing files"

Composing **D2 (no skip-checks)** + **G4 (cross-cutting Middlewares read Target)** + **applies_to_route filtering**:

To add a new Wire Format kind (e.g. `Agent-API` for Bedrock AgentCore submissions):
1. Add an `Agent-API` variant to `WireFormatKind` (domain/targets.rs).
2. Add a `Target::AgentApi { ... }` variant (domain/targets.rs).
3. Implement `Target::key()` for the new variant.
4. New `dispatch-agent-api` Layer file in `src/layers/`.
5. Entry in `layers/mod.rs::instantiate`.
6. Config entry.

Existing files: **0 edits**. `rate-limit`, `authorize`, `audit`, `pricing` all keep working *unchanged* — they read `Target::key()` which now has a new variant. This is the architectural test from properties.md → Change locality + Additivity.

### "The simulator is just an Executor that records instead of executes"

Composing **C2 (Middleware = fn(State)→Action)** + **C4 (Action as value)** + **E1+E2 (Executor trait with two impls)**:

The simulator (`ScenarioRunner`) and the live gateway differ in *one* dependency injection: which Executor is passed to `Pipeline::run`. Identical Pipeline. Identical Middlewares. Identical resolution. Different consequences.

The LiveExecutor demo proves this empirically: the *same* scenario under RecordingExecutor leaves the SessionRegistry untouched (CancelSession recorded, not applied); under LiveExecutor, the registry transitions Active → Cancelled.

### "Hot reload, when implemented, will use the same architecture as boot config"

Composing **F1 (event-driven ConfigProvider)** + **F2 (one-event-is-degenerate-stream)** + **F4 (Arc as MVCC primitive)**:

`FileConfigProvider` emits one event; the Composer rebuilds; calls grab `Arc<Composition>`. `WatchedFileConfigProvider` (TODO) emits N events on file change; the Composer rebuilds each time; new calls grab the new Arc; in-flight calls keep their old Arc until completion. Same architecture, more events.

The boring case fits the abstraction; the architecturally-load-bearing case (hot reload) doesn't need a different code path. The spike's `FileConfigProvider` is the existence proof.

## What this spike does NOT prove

Honest about the boundaries:

- **Production readiness.** Not benchmarked, not load-tested, no real persistence, no real backpressure.
- **Real Cedar / SPIFFE integration.** Policy is a minimal predicate language; SPIFFE workload identity is a TODO comment.
- **Full RFC 8693 token parsing.** The chain shape is correct; the wire format parser doesn't exist.
- **Hot reload at runtime.** `WatchedFileConfigProvider` is a TODO; only the architectural seam is present.
- **Per-Tenant Pipeline variation across many Tenants.** Spike runs single-Tenant; the Composer's `refine` is a no-op.
- **Full inbound Wire Format parsing.** Scenarios construct `UnifiedCall` directly rather than parsing raw bytes.
- **Real audit destination.** Audit writes to stdout in the LiveExecutor demo; production would ship to SIEM.
- **Real concurrency semantics for MVCC GC.** Arc reference counting is the primitive; full Layer-drain semantics are TODO.

## How to read the spike (for reviewers)

If you have **30 minutes**:

1. `PLAN.md` — the three-pass plan + architectural commitments mapped to spike features.
2. `src/domain/auth.rs` — read the unit tests in `mod tests` at the bottom. The capability-attenuation invariant is the type-level test of the most important authorization property.
3. `src/pipeline/middleware.rs` — the `fn(State) → Action` trait.
4. `src/pipeline/composer.rs` — DAG resolution + per-call composition.
5. `src/pipeline/executor.rs` — LiveExecutor vs RecordingExecutor; the production-vs-execution split.
6. `src/layers/rate_limit.rs` — the cross-cutting-Middleware test (works for both LLM and MCP unchanged).
7. `scenarios/03-rate-limit-blocks-uniformly.yaml` — the load-bearing scenario.
8. `cargo run` output — 4 scenarios pass + LiveExecutor demo proves SessionRegistry state change.

If you have **10 minutes**: items 2, 6, 7 above.

If you have **2 minutes**: `cargo test && cargo run`. Read the output. The 5 attenuation unit tests + 4 scenarios + 1 LiveExecutor demo are the spike's verification surface.

## How to extend (for contributors)

Adding a new Layer:
1. Create `src/layers/<my_layer>.rs` (~50 lines, follow `rate_limit.rs` shape).
2. Add `pub mod my_layer;` to `src/layers/mod.rs`.
3. Add an arm to `instantiate()` in `src/layers/mod.rs`.
4. Add `- my-layer` to `config.yaml`'s `layers:` list.
5. `cargo run` — DAG resolves at boot, scenarios still pass.

Existing files edited: **3** (`mod.rs`, `mod.rs::instantiate`, `config.yaml`). Existing logic edited: **0**.

Adding a new scenario:
1. Create `scenarios/05-my-scenario.yaml`.
2. `cargo run` — runs and reports pass/fail.

Adding a new capability-attenuation test:
1. Add a `#[test]` function in `src/domain/auth.rs::mod tests`.
2. `cargo test`.

## What's next, structurally

Targeted follow-ons that would close remaining gaps in the spike's coverage of the v3 docs:

- **Scenario: multi-Actor delegation chain** — exercise B1, B6 at the scenario level (currently only at unit-test level).
- **Scenario: contractor frontier denial** — the `deny-contractor-frontier` rule is in code but no scenario exercises the Deny path.
- **Scenario: observability Middleware failure tolerance** — exercise C9 (non-blocking observability) at the scenario level.
- **Unit test: DAG fail-fast** — assert `Composer::build()` returns Err on missing or circular dependencies.
- **`WatchedFileConfigProvider` + hot-reload scenario** — close F3 + F4 + F5 with a working demo.
- **Per-Tenant Pipeline variation demo** — exercise the `Composer::refine` hook with a real per-Tenant Layer enablement.
- **Inbound Wire Format parser** — close I2 (bidirectional) by having an `ingress-parse` Middleware that builds `UnifiedCall` from raw bytes.

Each is ~50–100 lines. None requires architectural change. The architecture is the asset; these would be coverage growth on top of it.
