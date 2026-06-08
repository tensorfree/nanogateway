# Spike plan — v3 architecture in minimum code

> Historical planning artifact. This was the pre-implementation sketch and uses older
> names such as `Layer`, `pipeline/`, and `simulator/`. The current architecture guide is
> `README.md`, `CORE.md`, `ADDING.md`, `GLOSSARY.md`, and the tour. Keep this file as
> rationale, not as current API.

This is the planning artifact for the spike. Three review passes before any code gets written.

## Goal

Demonstrate every load-bearing architectural commitment from the v3 docs in a working Rust spike. Coverage > polish. Types > implementations.

## Architectural commitments to demonstrate

Extracted from `properties.md`, `behavior.md`, `auth.md`, `targets.md`, `work.md`, `tool-governance.md`, `competition/identity-authz.md`. Each gets a numbered ID for cross-reference below.

**Domain (data side):**
- **A1.** `Identity` carries two chains: Authorship (static, immutable, bottoms-out at human) + Delegation (Principal + Actors, RFC 8693 shape, OBO-only).
- **A2.** `Tenant` + `Workspace` as separate concepts. *(Spike simplification: DataBoundary and Group are TODO; Workspace::memberships covers Identity's membership set in the spike.)*
- **A3.** `Model` (capability identity, minimal `CapabilityMatrix`) + `Provider` + `WireFormat` (with `WireFormatKind`: LLM-call / Tool-call / Agent-API / A2A) + `ModelDeployment` (the named triple).
- **A4.** `Target` enum: variants for `Llm { deployment }`, `McpTool { upstream, tool }`, etc. — uniform across surfaces so cross-cutting Middlewares read it without branching.
- **A5.** `Task` + `Session` (nestable, lifecycle: `Pending → Active → Completed | Cancelled`).
- **A6.** `Tag` (advisory, `HashMap<String, String>`) + trust-line concept. *(Spike simplification: full CostCategory is TODO.)*

**Authorization (the new surface):**
- **B1.** Principal+Actor token shape (RFC 8693 `sub` + `act`).
- **B2.** Capability attenuation — monotonic narrowing along the chain (Actor scope ⊆ Principal scope, always). Enforced as a *type-level invariant* — `Identity::add_actor()` only admits a narrower scope, rejected at construction otherwise. Demonstrate with a scenario that attempts an over-broad Actor and shows the rejection.
- **B3.** `AuthorizationDecision` as a typed value, with `Verdict` (Allow / Deny + reason).
- **B4.** Cedar-shape Policy language — *spike simplification:* `Vec<PolicyRule>` where each rule is `{ name, when: ContextPredicate, verdict: Verdict, authored_by: Identity, authored_at: Timestamp }`. Shows the shape and the per-Action delegation-source binding without parsing Cedar grammar.
- **B5.** Authorization decision shape: `(Identity chain, Target, Args) → Verdict`.
- **B6.** Authority from Principal slot only (commitment #4) — `authorize` Middleware reads Principal's memberships, never Actor's.

**Pipeline (Behavior runtime):**
- **C1.** `Stage` — invariant Stage sequence (subset for spike: ingress, auth-resolve, scope-resolve, pre-dispatch policy, routing, translate, dispatch, response-stream, audit-emit).
- **C2.** `Middleware` trait — `fn(&ActionContext) -> Vec<Action>` shape (Action-as-value, no global state). Declares `surface()` (observability / action / both) and `reads()` (which Information Source kinds it consumes — framework verifies populated before invocation).
- **C3.** `ActionContext` — the per-call carrier. *Not* a narrow seam between LLM and MCP; the unified per-call context for every traffic shape. Carries Identity, Tenant, Workspace, Target, Wire Format, accumulated Information Sources, picked DispatchTarget. Typed accessors so Middlewares get compile-time guarantees on what they read.
- **C4.** `Action` enum: `ContextUpdate` (populate Sources downstream), `Reactive` (affect current call), `Imperative` (external side effects, e.g. cancel session, emit audit). Every Action carries `DelegationSource`.
- **C5.** `Policy` — pure function consumed by Middlewares (Allow/Deny, Choice, Annotation).
- **C6.** `Layer` — bundle of Middlewares with declared Capabilities (provides + requires).
- **C7.** `Capability` — string-named dependency between Layers.
- **C8.** DAG resolution at boot — topological sort, fail-fast on missing or circular deps, deterministic hash tiebreak.
- **C9.** Two governance surfaces. Observability Middlewares are non-blocking *by structural rule* (Executor distinguishes failure modes per surface): observability throw → logged, call continues; action throw → halts current call only, no cascade.

**Per-call composition:**
- **D1.** `Composer` resolves Middleware composition per call from `(route, Tenant, Workspace, Identity, traffic shape)` at Stages 0–2.
- **D2.** No `if (not applicable) skip` inside Middleware bodies — the Composer ensures only applicable Middlewares are in the chain.
- **D3.** Different traffic shapes get different compositions at the same Stages (LLM vs MCP demonstrate this).

**Execution model:**
- **E1.** `Executor` interprets Actions — separate from Action production.
- **E2.** Two Executors: `LiveExecutor` (executes Imperative Actions for real) + `RecordingExecutor` (records what would have happened for simulator / replay).
- **E3.** `DelegationSource` recorded per Action: which Policy fired, when authored, by whom.

**Config provider + hot reload:**
- **F1.** `ConfigProvider` trait — emits config-change events on a stream.
- **F2.** `FileConfigProvider` — degenerate event stream of length 1 for static config (the "boring" case fits the abstraction).
- **F3.** `WatchedFileConfigProvider` — file with watcher for hot reload.
- **F4.** `CompositionVersion` — versioned composition. New config → new version. In-flight calls keep their version (MVCC semantics). *Spike simplification:* refcount via `Arc`; actual generation-GC + Layer drain is documented as a TODO comment in `version.rs`, not implemented.
- **F5.** Composition rebuild on config change: re-run DAG, fail-fast if invalid (no half-loaded state).

**Cross-cutting Middlewares (the few plugins):**
- **G1.** `auth-resolve` — produces verified Identity chain (RFC 8693-shaped). Enforces capability-attenuation invariant on chain construction.
- **G2.** `scope-resolve` — populates Workspace + Tenant context.
- **G3.** `authorize` — Cedar-shape Policy decision per call, produces `AuthorizationDecision`.
- **G4.** `rate-limit` — reads `Target` enum, same code for LLM and MCP (the critical test from tool-governance.md).
- **G5.** `routing-pick-deployment` — Choice Policy picks a ModelDeployment from candidates.
- **G6.** `translate-unified-to-model` — Wire Format conversion. Bidirectional (Unified → Model on request, Model → Unified on response). Records lost capabilities in `TranslationVerdict` (proceed / proceed-with-degradation / reject-and-fall-back) consumed by audit downstream — per-surface honesty + fidelity-gaps-as-data.
- **G7.** `dispatch-llm-stream` — dispatches via streaming Wire Format (LLM-call).
- **G8.** `dispatch-mcp-tool` — dispatches via request/response Wire Format (Tool-call MCP).
- **G9.** `pricing` — state injection example: reads `DispatchTarget` (Deployment) AND `Identity` (org-specific pricing); produces a price annotation. Demonstrates state composition across data domains.
- **G10.** `audit-emit` — produces Imperative Action with two chains + delegation source per Action + recorded TranslationVerdict + bounded-cardinality dimensions only.

**Cross-session control (the user-named corner):**
- **H1.** `SessionRegistry` — global registry of active Sessions across calls.
- **H2.** A Middleware that can produce `Imperative::CancelSession { session_id }` referencing *another* in-flight call's Session, demonstrating cross-call control via Imperative Actions.

**Unified translation type:**
- **I1.** `UnifiedCall` — a canonical representation of an LLM call (or tool call), Wire-Format-agnostic.
- **I2.** Bidirectional translation: `WireFormat -> UnifiedCall` (inbound), `UnifiedCall -> WireFormat` (outbound). The same `UnifiedCall` shape can dispatch to any Provider with its respective Wire Format.
- **I3.** `UnifiedResponse` similarly bidirectional for response stream.

**Wire formats — both shapes:**
- **J1.** Streaming Wire Format (LLM-call) — SSE-style delta stream.
- **J2.** Request/response Wire Format (Tool-call MCP) — single-shot request, single-shot response.
- **J3.** Both flow through the same Pipeline; different Middlewares at `dispatch` + `response-stream`.

**Simulator + scenarios:**
- **K1.** `Scenario` — YAML-deserializable fixture (input call + expected outcome).
- **K2.** `ScenarioRunner` — drives the Pipeline with `RecordingExecutor`, diffs result against expected.
- **K3.** Scenarios written for: LLM call routed, MCP tool call allowed by Policy, rate-limit triggered, cross-session cancellation.
- **K4.** Same machinery used for gateway-team tests *and* customer config validation (one harness, different authors).

**Bounded contexts in code layout:**
- **L1.** `domain::auth`, `domain::targets`, `domain::work`, `domain::cost` — five concept domains as module bounded contexts.
- **L2.** `pipeline::` — the Behavior runtime, separate from domain.
- **L3.** `layers::*` — concrete Layers, each a small file.
- **L4.** `simulator::` — scenario harness.
- **L5.** `config::` — config provider abstraction.

## Concrete file plan

```
spike/
├── Cargo.toml                       — standalone, not in workspace
├── README.md                        — what this spike demonstrates, how to run
├── PLAN.md                          — this file
├── src/
│   ├── main.rs                      — boot: load config → resolve DAG → start gateway → run a scenario
│   │
│   ├── domain/                      — bounded contexts
│   │   ├── mod.rs
│   │   ├── auth.rs                  — Identity, AuthorshipChain, DelegationChain, Tenant, Workspace, Group, Scope
│   │   ├── targets.rs               — Model, Provider, WireFormat, WireFormatKind, ModelDeployment, Target, CapabilityMatrix
│   │   ├── work.rs                  — Task, Session, SessionId, lifecycle
│   │   ├── cost.rs                  — Tag, CostCategory, TrustCeiling
│   │   └── unified.rs               — UnifiedCall, UnifiedResponse (the canonical inter-format type)
│   │
│   ├── pipeline/                    — Behavior runtime
│   │   ├── mod.rs
│   │   ├── stage.rs                 — Stage (open integer axis), ordering
│   │   ├── context.rs               — ActionContext (the per-call carrier)
│   │   ├── action.rs                — Action, ContextUpdate, ReactiveAction, ImperativeAction, DelegationSource
│   │   ├── policy.rs                — Policy types (AllowDeny, Choice, Annotation), Verdict, AuthorizationDecision
│   │   ├── middleware.rs            — Middleware trait
│   │   ├── layer.rs                 — Layer trait, Capability
│   │   ├── composer.rs              — DAG resolution + per-call composition resolver
│   │   ├── executor.rs              — Executor trait + Live + Recording implementations
│   │   └── pipeline.rs              — Pipeline orchestration (runs Stages → Middlewares → Executor)
│   │
│   ├── config/                      — config provider abstraction
│   │   ├── mod.rs
│   │   ├── provider.rs              — ConfigProvider trait (event stream of length 1+), ConfigEvent
│   │   ├── file.rs                  — FileConfigProvider (one event), WatchedFileConfigProvider (multi-event hot reload)
│   │   └── version.rs               — CompositionVersion, MVCC semantics, generation tracking
│   │
│   ├── layers/                      — concrete Layers (each a small file)
│   │   ├── mod.rs
│   │   ├── auth_resolve.rs          — G1: Identity resolution Middleware + RFC 8693 token shape
│   │   ├── scope_resolve.rs         — G2: Workspace/Tenant context resolution
│   │   ├── authorize.rs             — G3: Cedar-shape Policy evaluator
│   │   ├── rate_limit.rs            — G4: cross-cutting, reads Target — same code for LLM + MCP
│   │   ├── routing.rs               — G5: routing Middleware
│   │   ├── translation.rs           — G6: bidirectional UnifiedCall <-> WireFormat
│   │   ├── dispatch_llm.rs          — G7: streaming dispatch
│   │   ├── dispatch_mcp.rs          — G8: request/response dispatch
│   │   ├── pricing.rs               — G9: state injection (Deployment + Identity → price)
│   │   ├── audit.rs                 — G10: Imperative Action with two chains
│   │   └── cross_session.rs         — H1/H2: SessionRegistry + cancellation Middleware
│   │
│   ├── simulator/                   — K1-K4
│   │   ├── mod.rs
│   │   ├── scenario.rs              — Scenario (YAML deserialize)
│   │   └── runner.rs                — ScenarioRunner using RecordingExecutor
│   │
│   └── wire/                        — wire format adapters (the I-numbers)
│       ├── mod.rs
│       ├── llm_stream.rs            — streaming Wire Format (J1)
│       └── mcp_tool.rs              — request/response Wire Format (J2)
│
├── scenarios/                       — YAML fixtures
│   ├── 01-llm-call-routes-to-anthropic.yaml
│   ├── 02-mcp-tool-call-allowed.yaml
│   ├── 03-rate-limit-blocks-after-quota.yaml
│   └── 04-cross-session-cancel.yaml
│
└── config.yaml                      — example config: Tenants, Layers, routes
```

LOC budget: ~1500–2000 lines of Rust + ~150 lines of YAML.

## Sequencing for implementation

1. **Skeleton** — Cargo.toml, README, empty module structure.
2. **Domain types** — auth, targets, work, cost, unified (no behavior). Cargo check passes.
3. **Pipeline types** — Stage, Action, Policy, Middleware trait, Layer trait, Capability. Cargo check passes.
4. **Composer + Executor** — DAG resolution, RecordingExecutor first (simpler). Cargo check passes.
5. **Config provider** — FileConfigProvider as one-event stream. CompositionVersion + MVCC. Cargo check passes.
6. **Layers (concrete)** — auth_resolve, scope_resolve, authorize, rate_limit, routing, translation, dispatch_llm, dispatch_mcp, pricing, audit, cross_session. Each is a small file. Cargo check passes per Layer.
7. **Wire formats** — llm_stream + mcp_tool. Cargo check passes.
8. **Simulator** — Scenario + ScenarioRunner. Cargo check passes.
9. **main.rs** — orchestrate: load config, build DAG, run scenario. Cargo run works for at least one scenario.
10. **Scenarios YAML** — 4 fixtures + verify each one runs and asserts correctly.

## Out of scope explicitly

- Real HTTP server / real downstream MCP. Use mocked downstreams.
- Actual Cedar runtime. Show the Policy shape; mock evaluation.
- Actual SPIFFE. Show Identity carries an attestation field; mock issuance.
- Real persistence. In-memory.
- Real tracing/metrics. `println!` if necessary.
- Real concurrency safety guarantees for MVCC. Show the type structure; the GC is mocked.
- Full audit envelope schema. Show the two chains + delegation source; skip the long-tail fields.

## What this spike does *not* prove

- Performance. Spike doesn't benchmark.
- Real production-readiness. Spike is for architecture clarity, not deployment.
- Every Layer / Middleware / Policy variant. Spike has enough to demonstrate the pattern, not to be feature-complete.

## What this spike *does* prove

Every commitment A1–L5 above has a concrete file/type/function it maps to. Reading the spike end-to-end takes ~30 minutes and answers: *"yes, this architecture is actually buildable; here's what each piece looks like in Rust; here's how the corners (MCP, cross-session, hot reload, simulator) compose with the rest."*
