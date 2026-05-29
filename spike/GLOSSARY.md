# Glossary — the ubiquitous language

The shared vocabulary of nanogateway, one place. Every important domain name
with a one-line definition and where it lives. Grouped by bounded context.
`†` = deliberately simplified or deferred in the spike (see the note inline).

The rule the whole codebase obeys: **the concept layer never leaks
implementation** ([[separate-concepts-from-implementation]]) and **no leaf value
is a naked primitive** — every one is a newtype ([[no-naked-primitives]]).

---

## A. Identity & Auth — *who/what is acting* (`domain/auth.rs`)

| Term | Meaning |
|------|---------|
| **Identity** | The unit of who/what acts: a human, service account, or agent. Carries its authorship chain (static), max scope, and memberships. |
| **AccountType** | What kind of Identity: `User` \| `ServiceAccount` \| `Agent`. |
| **Authorship** | The *static, immutable* chain — who **created** this Identity (`created_by`, `instance_of`, `spawned_by`). Bottoms out at a human. |
| **DelegationChain** | The *dynamic, per-call* chain — who is **invoking** this call on whose behalf (RFC 8693 on-behalf-of). One Principal + ordered Actors. |
| **Principal** | The root of the delegation chain — the Identity authority is read from. Authorization reads the **Principal only**, never the Actors. |
| **Actor** | One link acting on behalf of the Principal; each Actor's Scope must be ⊆ its parent's (monotonic attenuation). |
| **Scope** | A capability scope: a permission set + workspace set. Shrinks (never grows) down the chain. |

> Two chains on purpose: **Authorship** (authored-by, static) and **Delegation**
> (acting-as, dynamic) — the basis for complete auditability
> ([[auditability-and-control]]). `† Group` (WHO-flavor, from the IdP) and
> `† Data Boundary` (WHERE-flavor jurisdiction) are full-design concepts the
> spike folds into Workspace memberships for now.

## B. Tenancy & Workspace — *the structural boundaries* (`domain/auth.rs`)

| Term | Meaning |
|------|---------|
| **Tenant** | The hard outer boundary — one per customer. Carries name + attributes (tier, compliance, jurisdiction). Nothing crosses it. |
| **Workspace** | A node in a gateway-owned hierarchical tree categorizing work (the WHAT axis). A Tenant has one or more trees. |
| **WorkspaceKind** | The tree a node belongs to: `Project` \| `Environment` \| `Compliance` \| `Criticality` \| `Custom`. |
| **WorkspaceState** | A node's operational state: `Active` \| `Throttled` \| `Frozen`. `†` full design has 6 (adds Provisional/Incident/Archived). |

## C. Targets & Routing — *what the call addresses* (`domain/targets.rs`, `domain/provider.rs`)

| Term | Meaning |
|------|---------|
| **Provider** | A hosted upstream that exposes Models/tools over Wire Formats. A **kind** (code: `LlmProvider`, `McpServer`) that can be **mounted** as an instance via config. |
| **Model** | A model artifact identified by its *intrinsic capabilities* (context window, tools, vision, …) — what the caller wants to talk to. |
| **CapabilityMatrix** | The typed capability facts of a Model (`has_tools`, `has_vision`, `structured_output`, `max_context`). Input to Translation. |
| **ModelDeployment** | A named `(Model, Provider, WireFormat)` triple — the concrete addressable thing dispatch routes to. |
| **WireFormat** | The on-the-wire encoding paired with the Domain it implies (e.g. Anthropic Messages JSON ⇒ `LlmCall`). |
| **TrafficKind** | What a call *is*, the governance axis: `LlmCall` \| `ToolCall` \| `AgentApi` \| `A2aMessage`. Rides on the Wire Format (the doc's "Wire Format kind" / "traffic shape"). *Named `TrafficKind`, not `Domain`, so it doesn't collide with the DDD bounded-context sense of "domain."* |
| **Target** | The cross-cutting per-call key every middleware reads without branching on traffic shape: `Llm{deployment}` \| `McpTool{upstream, tool}`. |
| **TargetKey** | The stable string of a Target for rate-limit / audit / metric dimensions (`llm:<id>`, `mcp:<upstream>:<tool>`). |
| **Upstream** | The resolved relay destination of a `Forward`: provider + host + SDK-native path. |
| **Route / RouteMount / MountSource / RouteTable** | A path a Provider or Layer projects onto the gateway surface (`RouteMount` = path+domain); `RouteTable::resolve` detects path conflicts across sources. |
| **TranslationVerdict / FidelityGap / Severity** | The outcome of cross-Model translation fidelity: `Proceed` \| `ProceedWithDegradation` \| `RejectAndFallBack`, plus the per-feature gaps (`Soft`/`Hard`). `†` referenced, not yet exercised. |

## D. Transport — *how bytes move* (`domain/transport.rs`, `core/transport/`)

| Term | Meaning |
|------|---------|
| **Transport** | The complete set of facts a proxy needs to relay: protocol × per-side streaming shape (`HTTP_UNARY`, `HTTP_SSE`, `GRPC_BIDI`, `STDIO`, …). |
| **Protocol** | The wire protocol carrying bytes: `Http` \| `Grpc` \| `Stdio`. |
| **Side** | One direction's shape: `Simplex` (unary) \| `Stream`. Streaming is per-side, detected from the request — not a Provider-level fact. |
| **Forwarder** | The seam that *executes* a `Forward`: `forward(req, upstream) → Response`. `HttpForwarder` is the live HTTPS client; `RecordingForwarder` the test double. |

## E. Call & Response — *the canonical request/reply* (`domain/unified.rs`, `domain/request.rs`)

| Term | Meaning |
|------|---------|
| **Request** | The raw inbound HTTP fact: method, path, headers, body (opaque bytes). What a passthrough reads. |
| **UnifiedCall** | The wire-format-agnostic canonical request (kind, model, messages, tool, max_tokens). Materializes only when translation runs. |
| **CallKind** | `LlmInference` \| `ToolCall`. |
| **Message / ToolInvocation** | A turn (`role`+`content`) / a tool call (`name`+`arguments`) inside a UnifiedCall. |
| **UnifiedResponse** | The canonical reply: `Single(SingleResponse)` (one JSON) \| `Stream(Vec<Delta>)` (SSE). One type, both shapes. |
| **Delta / SingleResponse** | A streamed chunk / a single-shot response with token counts. |

## F. Cost & Usage — *attribution* (`domain/cost.rs`)

| Term | Meaning |
|------|---------|
| **Usage** (= TokenUsage) | The canonical enrichment fact the pipeline attaches: `tokens_in`, `tokens_out`, `tokens_cached`. Not part of the call body. |
| **Tags** | Client-supplied **advisory** attribution (`TagKey → TagValue`) — below the trust line. |
| **Dimension** (`DimensionKey`/`Value`) | A bounded-cardinality audit/metric dimension — above the trust line. |
| **Annotation** (`AnnotationKey`) | A per-call note a middleware leaves in context (e.g. pricing). |

## G. Work — *units of activity* (`domain/work.rs`)

| Term | Meaning |
|------|---------|
| **Task** | A user-initiated logical unit of work — the cost/audit rollup unit. Has an owner, workspace, and lifecycle. |
| **Session** | One agent's bounded execution within a Task; can nest (one `parent`). The state rollup unit. |
| **TaskLifecycle / SessionLifecycle** | The state machines (`Pending→Active→Completed/Failed/Cancelled`; sessions add `Provisional`/`Idle`). |

## H. Pipeline & Architecture — *the runtime a plugin plugs into* (`core/runtime/`) — **FROZEN**

| Term | Meaning |
|------|---------|
| **Stage** | The invariant per-call sequence (`Ingress → AuthResolve → ScopeResolve → WorkSetup → PreDispatchPolicy → Routing → Translate → PreDispatch → Dispatch → ResponseStream → AuditEmit`). A plugin declares which Stage it attaches to. |
| **Middleware** | The atomic unit of pluggable behavior: reads the context at its Stage, returns `Vec<Action>`. Declares `stage`, `surface`, `category`, and the Sources it `reads`. |
| **Category / Surface** | Operator-facing tags: Category (`Policy`/`Enrichment`/`Transform`/`Dispatch`/`Observability`) and Surface (`Observability` = non-blocking \| `Action` = may block \| `Both`). |
| **Layer** | A plugin = a bundle of Middlewares. Declares the Capabilities it `provides` and `requires`; that's what the Composer wires. |
| **Capability** | A string-named dependency edge between Layers (e.g. `TARGET_RESOLVED`, `USAGE_EXTRACTED`). The Composer resolves them into an order — no hard-coded sequence. |
| **Composer / Composition** | Builds the per-route ordered Middleware chain from config (DAG + priority), then **refines** it per call (drop rules). |
| **ActionContext** | The per-call carrier. Read-only inside a Middleware; the Executor applies `ContextUpdate`s between invocations. |
| **SourceKind** | The typed set of Information Sources a Middleware may read (Identity, Target, UnifiedCall, Usage, …) — declared, then verified. |
| **Extensions / ContextValue** | The open, `TypeId`-keyed context state that lets a plugin carry its own typed value without a core edit (F20). |
| **Action** | What a Middleware produces. `ActionKind` = `Context(ContextUpdate)` \| `Reactive(ReactiveAction)` \| `Imperative(ImperativeAction)`. |
| **ReactiveAction** | Shapes *this* call: `Reject{status,reason}` \| `Fulfill{response}` \| `RewriteCall` \| `Forward{upstream}` \| `Continue`. |
| **ImperativeAction** | Changes *external* state (authority-laden): `EmitAudit` \| `CancelSession` \| `PersistSession`. |
| **ContextUpdate** | Populates the context for downstream Middlewares (Target, Usage, AuthorizationDecision, Annotation, Extension, …). |
| **DelegationSource** | Per-Action provenance — `CustomerPolicy{name, authored_by}` \| `GatewayDefault{rule}` — the audit-replay anchor. |
| **Shortcut** | A plugin that produces the one *terminal* ReactiveAction (Reject \| Fulfill \| Forward) and ends the decision. Cache / replay / mock are Shortcuts. |
| **Executor / ExecOutcome** | Applies Actions. `LiveExecutor` performs effects for real; `RecordingExecutor` records them without executing. Returns `Continue` \| `Halt{status,reason}`. |
| **Pipeline / PipelineOutcome** | Runs Stages × Middlewares × Executor for one call; yields `status` + optional `reason`. |

## I. Policy & Authorization — *decision rules* (`core/runtime/policy.rs`, `behavior.md`)

| Term | Meaning |
|------|---------|
| **Policy** | A pure decision rule over Information Sources producing a verdict. Kinds: Allow/Deny, Choice, Annotation. |
| **Verdict** | `Allow` \| `Deny{reason}`. |
| **AuthorizationDecision** | The verdict + `policy_name` + `authorized_by`; produced by `authorize`, consumed by audit. |
| **PolicyRule / ContextPredicate** | A customer-authored rule (Cedar-shape): `name`, `when` (predicate over the context), `verdict`, `authored_by/at`. |

## J. Recorder / VCR — *record & replay* (`vcr/`, plugin in `layers/recorder.rs`)

| Term | Meaning |
|------|---------|
| **Cassette** | One recorded request→response, plus metadata. Keyed by `CassetteKey = {tenant}/{label}/{run}`. |
| **label** | The caller's stable name for a recorded call (the `vcr-cassette` tag). |
| **run** | A dimension on the key so the *same* call can be recorded many times and replayed deterministically per run (defaults to `default`). |
| **drift** | The integrity check at replay: if the inbound request ≠ what was recorded under the key, replay **refuses** (never serves a stale hit). |
| **FixtureStore** | The pluggable cassette backend (`MemoryFixtureStore` \| `FileFixtureStore`) — one backend of the shared store/cache seam. |
| **Mode** | The recorder's `record` \| `replay`, from `[plugins.recorder]`. |

## K. Config — *the gateway as a value* (`config/provider.rs`)

| Term | Meaning |
|------|---------|
| **ConfigProvider / ConfigSnapshot** | The pluggable config source and the immutable snapshot it yields (enabled plugins, provider mounts, priority overrides, refine rules, per-plugin config). |
| **GatewayDelta** | A delta merged onto a baseline snapshot (used by scenarios + per-Tenant override): `enable` union, provider append, priority overlay, refine append. |
| **RefineRule** | A per-call composition refinement (`when_role` → `drop`) — operator policy that shortens the chain for some calls (F23). |
| **ProviderMount** | A config reference to a Provider kind by name, optionally overriding its `base_url` (kind vs instance, F30). |
| **Services** | The typed, `TypeId`-keyed DI registry the composition root fills and plugins fetch from (F19) — e.g. the `FixtureStoreHandle`. |

## L. Newtype index — *no naked primitives* (`domain/names.rs` unless noted)

`CallId` · `RoutePath` · `PolicyName` · `Reason` · `TenantName` · `Hostname` ·
`ToolName` · `LayerName` · `DimensionKey`/`DimensionValue` · `AnnotationKey` ·
`TagKey`/`TagValue` · `WorkspaceKindName` · `StatusCode` · `MaxTokens` ·
`Priority` (`core/runtime/stage.rs`) · and every entity id —
`IdentityId` `TenantId` `WorkspaceId` (`auth.rs`), `ModelId` `ProviderId`
`WireFormatId` `DeploymentId` `UpstreamId` (`targets.rs`), `TaskId` `SessionId`
(`work.rs`).
