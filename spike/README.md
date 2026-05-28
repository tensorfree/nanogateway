# spike — v3 architecture in code

Minimum-viable Rust spike demonstrating every load-bearing architectural commitment from `design/abstractions-v3/`. Built for legibility over polish. *String is not a type, it's an implementation detail* — every leaf-level domain identifier has its own named type.

## What this demonstrates

- **Domain model as source of truth** — `Identity`, `Tenant`, `Workspace`, `Model`, `Provider`, `WireFormat`, `ModelDeployment`, `Target`, `Task`, `Session`, `UnifiedCall` as first-class Rust types. Plus 15 newtypes for leaf identifiers (`CallId`, `RoutePath`, `PolicyName`, `Reason`, `Hostname`, `ToolName`, `LayerName`, `TenantName`, `WorkspaceKindName`, `DimensionKey`/`DimensionValue`, `AnnotationKey`, `TagKey`/`TagValue`). Plus 3 enums (`WorkspaceKind`, `Region`, `TrafficShape`). **Zero raw `String` fields at the domain layer.**
- **Two chains on Identity** — Authorship (static, immutable, bottoms out at human) + Delegation (Principal+Actors, RFC 8693 wire shape).
- **Capability attenuation as a type invariant** — `DelegationChain::add_actor()` rejects an Actor whose scope is broader than its parent. Monotonic narrowing along the chain.
- **`Target` enum is cross-cutting** — `Target::Llm` and `Target::McpTool` flow through the same rate-limit Middleware, the same audit Middleware, the same Pipeline. The test from `tool-governance.md`: same code, different variant.
- **Pipeline of Middlewares** — `fn(ActionContext) -> Vec<Action>`. Pure. Action-as-value.
- **Per-call composition** resolved from `(route + Tenant + Workspace + Identity + traffic shape + VCR mode)` at boot per route. No `if (not applicable) skip` inside Middleware bodies.
- **Layer + Capability DAG** — topological sort at boot. Fail-fast on missing or circular dependencies.
- **Action separated from Executor** — `RecordingExecutor` records would-be Actions for the simulator; `LiveExecutor` applies them for real. Same Middlewares either way.
- **Typed `DelegationSource`** enum (`CustomerPolicy` vs `GatewayDefault`) — string-prefix conventions replaced by typed variants. Every Action carries one.
- **Typed audit envelope** — `AuditRecord`, `DelegationChainAudit`, `AuthorshipChainAudit`, `PolicyFired { outcome: PolicyOutcome }` — no `serde_json::Value` at the audit envelope layer.
- **Two governance surfaces** — observability Middlewares are non-blocking *by structural rule* (Executor swallows their errors); action Middlewares can halt the call.
- **Event-driven config provider** — `FileConfigProvider` emits exactly one event for static config (the degenerate stream of length 1, per `properties.md`). Hot-reload would be more events on the same stream.
- **MVCC composition versioning** — `Arc<Composition>` is the MVCC primitive. In-flight calls keep their version through completion; new config produces a new Arc.
- **Bidirectional UnifiedCall ↔ WireFormat** — `wire/llm_stream.rs` (streaming) and `wire/mcp_tool.rs` (request/response) demonstrate both shapes.
- **State injection across data domains** — `pricing` Middleware reads `DispatchTarget` (Deployment) AND `Identity` (org-specific multiplier).
- **Cross-session control** — `cross-session` Middleware produces `Imperative::CancelSession` targeting another call's Session ID, persisted via `SessionRegistry`.
- **VCR record / replay** — `vcr-record` Layer captures a `Cassette` to disk; `vcr-replay` Layer replaces the real dispatch with the recorded response. The CI pattern from `design/vcr-plugin.md`, demonstrated end-to-end with two back-to-back scenarios.
- **Scenarios = tests** — `scenarios/*.yaml` drive the same Pipeline through `RecordingExecutor`; pass/fail is exact-equality diff on outcome + middlewares-fired.

## Files

```
spike/
├── Cargo.toml
├── PLAN.md                  — the planning artifact, including the three review passes
├── ACHIEVEMENTS.md          — every commitment → code site → test method
├── README.md
├── config.yaml              — gateway config (the single-event stream payload)
├── src/
│   ├── main.rs              — boot orchestration + LiveExecutor demo
│   ├── domain/              — bounded contexts
│   │   ├── auth.rs          — Identity, Tenant, Workspace, Scope, DelegationChain (RFC 8693)
│   │   ├── targets.rs       — Model, Provider, WireFormat, ModelDeployment, Target, Region, TrafficShape
│   │   ├── work.rs          — Task, Session
│   │   ├── cost.rs          — Tags (typed)
│   │   ├── unified.rs       — UnifiedCall, UnifiedResponse (the inter-format canonical)
│   │   └── names.rs         — newtypes for every leaf identifier (15 types)
│   ├── pipeline/            — Stage, Action, Policy, Middleware, Layer, Capability, Composer, Executor, Pipeline runner
│   ├── config/              — ConfigProvider trait + FileConfigProvider + MVCC notes
│   ├── layers/              — 13 concrete Layers, one per file (the additivity test)
│   │   ├── auth_resolve.rs, scope_resolve.rs, authorize.rs
│   │   ├── rate_limit.rs    — cross-cutting (LLM + MCP via Target enum)
│   │   ├── routing.rs, translation.rs
│   │   ├── dispatch_llm.rs  — streaming wire format
│   │   ├── dispatch_mcp.rs  — request/response wire format
│   │   ├── pricing.rs       — state injection (Deployment + Identity)
│   │   ├── audit.rs         — Imperative two-chain audit + typed envelope
│   │   ├── cross_session.rs — the cross-call control corner
│   │   ├── vcr_replay.rs    — replays from cassette (replaces dispatch)
│   │   └── vcr_record.rs    — observes response, persists cassette
│   ├── vcr/                 — VCR plugin (record / replay infrastructure)
│   │   ├── mod.rs           — VcrMode enum
│   │   ├── cassette.rs      — Cassette + CassetteKey types
│   │   └── store.rs         — FixtureStore trait + Memory + File impls
│   ├── wire/                — vendor protocol adapters + registry
│   │   ├── format.rs        — WireFormatAdapter trait (parse/serialize, both directions)
│   │   ├── registry.rs      — WireFormatRegistry
│   │   ├── anthropic.rs     — Anthropic Messages adapter (JSON + SSE stream)
│   │   ├── openai.rs        — OpenAI Chat Completions adapter (JSON + SSE stream)
│   │   ├── passthrough.rs   — generic raw-bytes carrier
│   │   ├── llm_stream.rs    — mock upstream LLM (used by dispatch-llm)
│   │   └── mcp_tool.rs      — mock upstream MCP server
│   └── simulator/           — Scenario + Runner
├── scenarios/               — 6 YAML fixtures
└── fixtures/                — VCR cassettes (committed to git, like a fixture file)
```

## Run

```bash
cd spike
cargo test    # 18 unit tests (attenuation invariant + 4 Middleware test suites)
cargo run     # 6 scenarios + 3 runtime demos (LiveExecutor, WireFormat round-trip, Hot-reload)
```

Expected:
- `cargo test` — **18 passed**: `domain::auth::tests` (5), `rate_limit::tests` (3), `authorize::tests` (3), `pricing::tests` (3), `vcr_replay::tests` (4).
- `cargo run`:
  - **6 scenarios pass** (including VCR record/replay round-trip).
  - **LiveExecutor demo**: `CancelSession` Imperative applied; `SessionRegistry` transitions Active → Cancelled.
  - **WireFormat round-trip**: raw Anthropic Messages JSON parsed, round-tripped to SSE, reparsed, then reserialized via OpenAI Chat Completions adapter — proves the bidirectional translation works end-to-end.
  - **Hot-reload surgery**: `WatchedFileConfigProvider` detects a config change, `Composer::build` produces a NEW `Arc<Composition>`, `Arc::ptr_eq` confirms MVCC swap is structural (in-flight calls would keep the old version).

## What this does not prove

Performance, production-readiness, complete coverage of every Layer / Policy variant in the docs. The spike is for *architecture clarity*, not deployment.

## Read order

1. `PLAN.md` — what gets demonstrated where + why.
2. `ACHIEVEMENTS.md` — every commitment → code site → test method.
3. `src/domain/names.rs` — the *string-is-not-a-type* discipline.
4. `src/domain/auth.rs` — the type-invariant attenuation pattern + unit tests.
5. `src/pipeline/middleware.rs` — the `fn(State) → Action` shape.
6. `src/pipeline/composer.rs` — DAG resolution + per-call composition + applies_to_route filtering.
7. `src/pipeline/executor.rs` — Action production vs execution.
8. `src/layers/rate_limit.rs` — the cross-cutting-Middleware-works-for-both-LLM-and-MCP test.
9. `src/layers/vcr_replay.rs` + `src/layers/vcr_record.rs` — the CI pattern.
10. `scenarios/03-rate-limit-blocks-uniformly.yaml` + `scenarios/05-vcr-record.yaml` + `scenarios/06-vcr-replay.yaml` — load-bearing scenarios.
