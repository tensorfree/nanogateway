# Behavior — how the gateway decides

← [Back to README](README.md) · Sibling: [Auth](auth.md) · [Targets](targets.md) · [Work](work.md) · [Cost & Usage](cost-and-usage.md)

The Behavior domain is *how the gateway acts at runtime*. The four data domains describe what's true about the world the gateway operates on; Behavior describes what the gateway *does* with that world at request time. This is where the [observability and action planes](product.md#observability-and-action--the-two-planes-of-mission-control) from Product are concretely implemented, and where many verbs ("routing," "attribution," "enforcement," "conversion") that we deliberately kept out of the data domains finally land.

**Scope clarification.** "Behavior" in this document is the *gateway component's* runtime behavior — the one box in the [component map](product.md#the-component-map). Other components in [mission control](product.md#the-product-is-mission-control-the-gateway-is-one-component) (the identity plane, the policy/control plane, the observability backend, the cost-and-usage plane, the AI Partner flywheel) have their own behaviors with different rhythms — provisioning, config rollout, batch rollup, model evaluation. Those aren't in scope here. This domain is exclusively about *what happens during a call.*

## The single invariant: the Middleware chain

Everything in this domain reduces to one structural claim:

**A Pipeline of Middlewares runs per call. Each Middleware, at its Stage, reads Information Sources, evaluates Policies, and produces Actions.**

That's the entire mechanism. Auth resolution is Middlewares. Routing is a Middleware. Wire-format conversion is a Middleware. Required-tree enforcement is a Middleware. Rate limiting is a Middleware. Attribution is a Middleware. The audit emitter is a Middleware. Even the dispatch to the downstream Provider is a Middleware.

**No special-case code paths.** The gateway is, structurally, a Pipeline of Middlewares assembled from registered Plugins. New capabilities ship as new Middlewares; they don't extend the core. This is the *middleware-chain-as-only-invariant* principle — without it, every feature would touch the core (the failure mode documented in [whats-narrow.md](whats-narrow.md): "everything must modify the same core routing and initialization files").

Behavior commits to this invariant. The rest of this document is what the invariant means concretely.

## Concepts

### Information Source

A typed runtime input that Middlewares read from.

Information Sources come from the data domains — they're the *consumable* side of the data-side commitments. The framework supplies:

- **Auth context** — `Identity` (delegation chain + authorship chain + typed attributes), `Workspace.current_nodes` (one per enabled tree), `Workspace.state` / `Workspace.overrides`, `Tenant.attributes` (jurisdiction, service_tier, compliance_baseline). All populated by the auth-resolution and scope-resolution Stages.
- **Targets** — `RequestedModel` (parsed from the call), `DispatchTarget` (picked at the routing Stage), `WireFormat.inbound` / `WireFormat.outbound`, `Model.capability_matrix` (typed data, framework-maintained with customer overrides — read by routing, translation, acceptance). `TranslationVerdict` and `TranslationGaps` are produced at the translate Stage and consumed by audit + attribution.
- **Delegation provenance** — `DelegationSource` per Action: which customer Policy authorized it, when authored, by whom. Sourced from the Control plane and consumed by audit Middlewares so every Action is replayable to its delegation source.
- **Work** — `Task`, `Session`, `Session.parent`, minted at the work-setup Stage.
- **Cost & Usage** — `Tags` (advisory, client-supplied), `Tokens.running` / `Cost.running` / `Latency.elapsed` (accumulated by observability Middlewares during streaming).
- **Indirect-traffic event source** — `VendorEvent` (per-event-stream message) when applicable.

Information Sources are **typed and declared**. A Middleware that reads `Workspace.current_nodes` declares so; the framework verifies the source has been populated before the Middleware's Stage runs. Reading an undeclared or unavailable source is a structural error. Sources are pure data — reading one doesn't change the world.

**Two tiers, so the core doesn't grow per feature.** The Sources above are the *core domain* primitives (Identity, Workspace, Target, the call/response) — a closed, typed set the core owns. A **plugin's own** state is NOT a new core Source: it rides an **open, type-keyed extension map** — a plugin produces a value implementing a small `ContextValue` interface (a stable `kind` string + a JSON projection) and another plugin reads it back *by type*. So adding usage, cost, a risk-score, … adds **no** core Source variant — the open map is exactly what keeps the closed core from growing for every feature. (Spike: `ContextUpdate::Extension(ContextValue)` + `ctx.extensions`; `Usage` and `Cost` ride it.)

### Policy

A decision rule that consumes Information Sources and produces a verdict. Policies are *pure functions* of their inputs — no side effects.

Three kinds, distinguished by what the verdict shape is:

| Kind | Verdict shape | Examples |
| --- | --- | --- |
| **Allow/Deny** | A boolean + a reason | rate-limit (allow / 429-with-reason), ACL check (allow / deny), required-tree check (allow / reject), workspace-state check (active / frozen) |
| **Choice** | One option from a set | routing Policy (picks a Model Deployment), fallback chain selection (picks first healthy Deployment), Cost Category assignment (picks a category) |
| **Annotation** | A value or label added to context | tag derivation, cost projection, regulatory-zone derivation from a Data Boundary node |

A Middleware can compose multiple Policies — e.g., a routing Middleware may consult a "compliance Policy" (filters Deployments by Compliance node), then a "Processing-Boundary Policy" (filters by Data Boundary), then a "health Policy" (filters by breaker state), then a "selection Policy" (picks one from the survivors). The Middleware orchestrates the Policies; the Policies don't act, the Middleware does.

### Action

The effect a Middleware produces, after consulting Policies. **The Control plane *expresses* control; Actions *deliver* it.** Two kinds, distinguished by transport, not by what they mean:

| Kind | Transport | Where the decision lands | Authority source | Examples |
| --- | --- | --- | --- | --- |
| **Reactive** | In-Pipeline (Direct traffic mostly) | Co-located with the call: reject, modify, pick, return | Implicit — within the Pipeline run | Reject the call; modify the body; pick a downstream Deployment; rate-limit (return 429); attach a header; convert Wire Format |
| **Imperative** | Out-of-band, often via agent-API or external systems | External state, possibly on a Principal's behalf | Explicit — the Principal slot of the [delegation chain](auth.md#delegation-chain--the-dynamic-side-of-identity) (Identity commitment #4) | Write an audit record; mint a token; update a Workspace state; cancel a managed-agent session; emit a metric to an external system; send a webhook; persist a Session; spawn an Identity instance |

**Reactive and Imperative are two transports for the same kind of decision.** When the Control plane decides "this work must stop" — budget exceeded, Workspace transitioned to `frozen`, spawn-authority revoked, compliance gate tripped — the *decision* is one thing, recorded once, with one audit envelope, anchored to one Principal. The *delivery* depends on where the work lives. In Direct traffic the gateway returns 429 (Reactive). In Indirect traffic the gateway calls the vendor's cancel-session endpoint (Imperative). These look totally different on the wire; **structurally they're the same event.** This is the "same pattern at two layers" framing from [Product](product.md#the-same-pattern-at-two-layers): the Control plane's decisions land through both transports uniformly.

The distinction still matters for *implementation*:

- **Reactive Actions consume authority but produce no lasting effect outside the call.** They shape what the gateway returns. If the call is rejected, the world outside is unchanged.
- **Imperative Actions change the world.** They write, mutate, notify, persist, cancel-sessions-at-vendors. Because they outlive the call, their *authority chain is part of the audit record* — every Imperative Action records the Principal whose authority it used.

This is why [commitment #4](auth.md#delegation-chain--the-dynamic-side-of-identity) (authority from Principal slot only) is structural and not a side note: every Imperative Action in the gateway is authority-laden, and the chain must say honestly *whose authority is being spent.*

Reactive Actions chain naturally — multiple Middlewares can each contribute to the outgoing call. Imperative Actions require a separate audit envelope each and don't compose silently.

**Every Action records its delegation source.** The customer extending control to the gateway is the unifier across the [Phase progression](product.md#three-phases--what-mission-control-delivers-in-order). Phase 1 delegations are narrow (*"audit and gate within my Model choices"*). Phase 3 delegations are wide (*"auto-route to whatever Model your fingerprint Policy picks"*). The audit envelope therefore carries, per Action: **what the Action was**, **which Policy fired**, **which configured customer policy authorized that Policy to fire**, and **when the customer authored the policy**. No Action is silent; every Action is replayable to the delegation source.

This makes the trust progression defensible. A customer auditing Phase 3 auto-routing decisions doesn't have to take *"we route smartly"* on faith — they can see *"on call X, your policy P (authored 2026-03-12, last modified 2026-04-01) said: prefer cheapest Model meeting quality bar Q; the routing Policy fired and selected `claude-haiku-4-5@bedrock-converse`; fidelity gaps were [...]; audit record [...]."* Universal routers exercise control without this record; cloud Indirect runtimes exercise control but retain it on the vendor side. The delegation-source field is the structural commitment that makes mission control a different product.

#### Contract

Actions are a **closed, named vocabulary** — not an open bag of "effects." Reactive Actions split by whether they end the chain; each **terminal** has exactly one *delivery* (the thing the executor does to realize it on the wire). The set grows only by adding a named variant **with** its delivery — never by a Middleware inventing an effect the executor doesn't know how to deliver.

| Action | Kind | Ends chain? | Carries | Delivered by |
| --- | --- | --- | --- | --- |
| `Resolve{ target, model? }` | Reactive · non-terminal | no | the picked inbound target + read model | populates context; chain continues |
| `Annotate{ key, value }` | Reactive · non-terminal | no | a typed context value | written to context for later Middlewares |
| `RewriteCall{ … }` | Reactive · non-terminal | no | a modification to the outbound call | applied to the outbound request; chain continues |
| `Forward` | Reactive · **terminal** | yes | the resolved upstream | the effect executor (relays + streams the response) |
| `Reject{ status, reason }` | Reactive · **terminal** | yes | status + reason | built-in: returned to the caller, nothing dialed |
| `Fulfill{ response }` | Reactive · **terminal** | yes | a response the chain itself produced | built-in: the carried response is returned (cache/short-circuit hit) |
| `FetchRecording{ key }` | Reactive · **terminal** | yes | an opaque store key | an effector that owns the store (record/replay), resolves key → response |
| `EmitAudit` / `Persist` / `CancelSession` / … | **Imperative** | no (out-of-band) | its own delegation source | the imperative executor; each gets its own audit envelope |

**Delivery must be total.** Every terminal Action variant maps to exactly one delivery. The set of deliveries the assembled Pipeline can perform must **cover** the set of terminal Actions its Middlewares can emit; a terminal with no delivery is a configuration error, never a silent runtime fallthrough. The *capability-edge* form of this is enforced at **composition (build) time** — a Middleware that emits `FetchRecording` *requires* the effector that delivers it (a [Capability](#plugin--capability), resolved like any other), so the build refuses a composition that emits a terminal nothing delivers. *(Implementation status: the spike enforces the capability edges at build; a general delivery-**coverage** pass — proving every terminal a composed chain can emit has a registered effector — is a tracked gap, surfaced as a loud runtime `500` today rather than a build error. See the totality-checks roadmap item.)* How the chosen delivery is actually carried out — single forward, sequential fallback, fan-out + reconciliation — is [Dispatch](dispatch.md).

**Non-terminal Actions feed the chain; terminal Actions end it.** After a terminal Action the executor performs its delivery and runs no further action-producing Middleware (observability Middlewares may still observe). A chain that produces **no** terminal Action is itself a composition error — every resolved chain must end in exactly one terminal.

### Middleware

The runtime unit that does the work — at a Stage, reading declared Information Sources, evaluating Policies, producing Actions, attaching to one or both governance surfaces (observability and action).

A Middleware is the **atomic unit of pluggable behavior.** A handful of representative examples — each is one Middleware:

- `spawn-authority-check` — Stage −1: reads spawning Identity + agent type + Workspace context; produces Reactive Action (allow spawn / reject spawn) *before the chain comes into being*.
- `routing-pick-deployment` — reads `RequestedModel` + `Workspace.current_nodes` + `ProcessingBoundary` + `Deployment.health`; consults multiple Policies; produces Reactive Action (deployment choice).
- `cross-model-translate` — reads source + target `Model.capability_matrix` + parsed call intent + customer fidelity stance; consults a fidelity Policy; produces `TranslationVerdict` Information Source plus a Reactive Action (rewrite the call, or fall back to routing for re-selection).
- `dispatch-to-provider` — reads picked `DispatchTarget` + outbound credentials; produces Reactive Action (send + stream).
- `audit-emit` — reads everything that happened; produces Imperative Action (write two-chain audit record).

A Middleware is small. Composability is the design goal: small Middlewares with clear declared inputs and Action outputs let the customer add new behaviors without forcing the core to know about them.

### Stage

A named point in the Pipeline. Middlewares run at Stages. Same Stage = same point in the call's processing.

The Stage list is the *Pipeline shape* — invariant across every traffic shape and mechanism mix. The current sketch (will firm up as Behavior matures):

| # | Stage | Typical work |
| --- | --- | --- |
| **−1** | **spawn-authority** | Runs *before* the call's chain exists. If a Middleware here rejects, the call never happens. The spawn moment is recorded with its own audit envelope. |
| 0 | **ingress** | The call arrives. Wire-protocol decoding (HTTP / queue / gRPC), initial parsing, trust-line filter. *Implementation* of ingress; [not a concept](targets.md#ingress-not-a-concept) in Targets. |
| 1 | **auth-resolve** | Bearer token / credential exchange → verified `Identity` chain. |
| 2 | **scope-resolve** | Workspace memberships, Data Boundary attachments (Jurisdictional + Processing), Tenant context all populated into Information Sources. |
| 3 | **trust-line** | Separate enforced auth-context Sources from advisory request payload Sources. (Mostly a marker — downstream Middlewares respect the split.) |
| 4 | **work-setup** | `Task` + `Session` minted. |
| 5 | **pre-effect policy** | Rate limits, ACLs, Workspace-state checks, required-tree enforcement, cross-flavor checks. Most Reactive-Allow/Deny Middlewares live here. |
| 6 | **routing** | A Middleware selects a `DispatchTarget` (Model Deployment) using one or more Choice Policies. When the picked Deployment's Model differs from the requested Model, the routing Stage produces a *translation request* for Stage 7 (carrying the source/target Model pair). |
| 7 | **translate** | Two distinct kinds of translation, both Middlewares at this Stage. **Wire-Format conversion** (lossless): runs when `WireFormat.inbound` ≠ `WireFormat.outbound`; otherwise no-op. **Cross-Model translation** (lossy): runs when the picked target Model ≠ the requested Model — consults the Model capability matrices, computes the fidelity-gap set, and a fidelity Policy issues the verdict (`proceed` / `proceed-with-degradation` / `reject-and-fall-back`). On `reject-and-fall-back`, the Stage returns to **routing** for re-selection. See [Targets → Translation](targets.md#translation). |
| 8 | **effect** | The call is sent downstream. Re-authentication for the downstream hop happens here. |
| 9 | **response-stream** | The downstream response streams back. Observability Middlewares accumulate `Tokens.running`, `Cost.running`, etc. |
| 10 | **attribution** | `Tags` reconciled, Cost Category Policy fired, attribution row finalized. |
| 11 | **audit-emit** | Both chains, all decisions, all dimensions → Imperative Action to the audit destination. |
| 12 | **egress** | Final response returned to the caller. |

**The Stage *axis* is the contract — an open integer line, not a closed list.** A Stage is a position on a wide-spaced integer axis (lower runs first); the rows above are **named constants** on that line, not a bounded set. This is deliberate (the same reasoning as string-named Capabilities, never `TypeId`): a future out-of-tree / `.so` plugin must be able to place itself at *any* position — even *between* two named Stages — **without the core growing an enum variant**. Adding a Stage is "pick an integer." Middlewares attach to positions, not to "phases" or "hooks"; customer composability lives in *which Middlewares run at which positions, in what order, with what configuration*. (In the spike this is `Stage(i64)` with named consts — `stage.rs` — guarded so the core's closed enums can't grow.)

**Stages are coarse; fine order lives below them.** The `#` column is an ordinal label for cross-reference ("Stage 7"); the values are wide-spaced (gaps of ~100), so a new Stage *or* a config-overridden Middleware slots *between* two without renumbering (init.d trick). **Stage *is* priority** — one integer that answers both "*when* in the call's life" and "*in what order among peers*." Within a position, the hard ordering is the Capability DAG (correctness dependencies); config can override a named Middleware's integer; a same-value/no-edge pair falls back to a name tiebreak. You never tune ordering by inventing a new Stage — you pick an integer, and the DAG keeps consumers after providers.

### Pipeline

The full Stage sequence. Per-call, the gateway runs the Pipeline from Stage −1 (or 0 for non-spawning traffic) through Stage 12.

**The Pipeline shape is invariant across traffic shapes and across the mechanism mix.** LLM-call traffic, customer-orchestrated agent loops, vendor-managed runtime submissions, protocol (MCP / A2A) traffic — all run the same Stage sequence. What changes is the Middleware composition at each Stage and which mechanisms (direct + indirect) are wired in:

- For **LLM-call traffic and customer-orchestrated agent loops**: `effect` sends the LLM call; `response-stream` reads SSE deltas; direct-mechanism observability and direct-mechanism control share a Stage because both attach to the same unit (the LLM call itself).
- For **vendor-managed runtime traffic**: `effect` sends an agent-API submission (direct-mechanism observability + control on the submission). `response-stream` reads vendor event-stream messages (indirect-mechanism observability). Imperative Actions can call vendor APIs (cancel-session, freeze — indirect-mechanism control). Direct and indirect mechanisms are wired in parallel for the same surface.
- For **protocol traffic (MCP / A2A on our wire)**: direct mechanisms recovered fully — same shape as LLM-call traffic, just at the protocol level.

Same Pipeline, different Middleware composition, different mechanism mix per surface.

#### Pipeline composition is per-call resolved, not universal

A load-bearing point: the Middleware composition is **resolved per call** from `(ingress route + Tenant + Workspace + Identity attributes + traffic shape)`. Once resolved, the Middlewares in the chain are exactly the ones that should run — no Middleware checks `if (not applicable to this call) skip` inside its own body.

The anti-pattern this rules out: a single universal Middleware chain where every Middleware runs on every call and short-circuits when it doesn't apply. That pattern is brittle in three ways. **Coupling** — every Middleware has to know all the conditions under which it shouldn't run, often referencing other Middlewares' state (a `vendor-anthropic-dispatch` Middleware would have to check whether routing already picked an Anthropic Deployment, etc.). **Reasoning** — looking at the chain doesn't tell you what ran for a given call; you have to mentally simulate every skip-check. **Testability** — *"this Middleware does X"* and *"this Middleware skips correctly when Y"* become entangled; the unit test surface grows quadratically.

Resolution happens **at the earliest Stage that has enough context to decide**. The framework treats this in two layers:

- **Stage 0 (ingress)** establishes the *route-level base composition.* The ingress route the call hit determines the traffic shape (LLM-call vs Agent-API vs MCP vs A2A) and the base set of Plugins that apply. This is precomputed at gateway start for each registered route — the per-route Pipeline composition is a property of the route, not the call.
- **Stages 1–2 (auth-resolve, scope-resolve)** *refine* the composition once Tenant + Workspace memberships are known. Per-Tenant Plugin enablement (some Tenants opt into a "Compliance Plugin", others don't) and per-Workspace policy attachments (a Workspace requires Processing Boundary, another doesn't) extend the composition with additional Middlewares.

After Stage 2 the composition is frozen for the remainder of the call. Stages 3 onward run exactly the Middlewares the resolved composition specifies. **Reasoning is local:** look at the resolved composition, and you know what runs.

This is also why [change locality](properties.md#change-locality--small-feature-change--small-code-change) and [orthogonality](properties.md#feature-orthogonality--independent-features-independent-code-changes) hold structurally — a new Middleware joins a composition only for the calls where it applies, never bleeds into others. Tests assert two independent things: the resolution logic (*"this set of inputs produces this composition"*) and per-Middleware behavior (*"given these Sources, this Middleware produces this Action"*).

#### Contract — the call envelope (relay fidelity)

[Ingress is deliberately ["not a concept"](targets.md#ingress-not-a-concept) — Stage 0 is implementation, and the protocol (HTTP/queue/gRPC) is abstracted away.] But the **fidelity** of what crosses the gateway is a *commitment*, independent of protocol, and it must be written as a field-level contract — "faithful relay" / "passes through unchanged" are intents, and an intent is where an implementer silently drops a field. A call that **no action-surface Middleware modifies** reaches the upstream, and its response reaches the client, with these fields preserved **verbatim**:

| Request (inbound → dispatched) | Contract |
| --- | --- |
| method | preserved exactly; a method the gateway can't represent is **rejected**, never silently changed to another |
| path + query | the SDK-native path **and** the query string preserved; only the gateway's own routing prefix is stripped |
| headers | **every** header, **including repeats** — a header may appear N times (multi-value); none is collapsed or reordered away |
| body | bytes untouched — no parse, no re-serialize on a same-format relay |

| Response (upstream → client) | Contract |
| --- | --- |
| status | preserved exactly |
| headers | **every** upstream response header preserved — `content-type` (so a stream stays a stream to the SDK), `request-id`, rate-limit, repeats |
| body | streamed through **chunk-by-chunk as it arrives**; never buffered into one blob by the relay |

**Streaming is part of the contract, not an optimization.** The first response byte reaches the client as soon as the upstream produces it. A Middleware that needs to *observe* the body (record it, count tokens) must **tee** it — pass each chunk through as it captures it — and may **not** turn a stream into a unary blob.

**Byte-blind = no translation, not no reading.** A relay runs **no** WireFormat translation; it may still perform [reads](targets.md#wire-format) (`extract_model`, `extract_usage`) — those never alter the preserved bytes. This is the line the implementation must hold: reading a fact is allowed; rewriting the envelope on a relay is not.

#### Contract — ownership & altitude (which concept owns which fact, and when it's known)

The recurring implementation error is putting a fact at the wrong altitude (reading the model in the dispatcher, deriving a Provider-wide wire format, etc.). The owner and the Stage at which each fact becomes known are fixed:

| Fact | Owned / produced by | Known at Stage | Read by |
| --- | --- | --- | --- |
| inbound Wire Format | the `(ingress route, Provider)` | 0 · ingress | every request-body read |
| requested **Model** | inbound `WireFormat.extract_model(request)` | 1–2 (after ingress; before routing) | routing, auth, pricing |
| Identity / Tenant / Workspace | auth-resolve / scope-resolve Middlewares | 1–2 | every authorization Middleware |
| Dispatch Target + **outbound Wire Format** | the routing Middleware (picks the Deployment) | 6 · routing | translate, effect |
| token **Usage**, tool calls, finish reason | outbound `WireFormat.extract_usage/…(response)` | 9 · response-stream | attribution, pricing, audit |
| every Action's delegation source | the Middleware that emits the Action | per Action | audit |

The rule the table encodes: **a fact is read through the concept that owns its shape, at the Stage where that owner exists** — never guessed earlier, never re-derived by a concept that doesn't own it.

### Plugin + Capability

A **Plugin** is a bundle of Middlewares that ship together. Examples:

- An "OAuth 2.1 Plugin" provides `auth-resolve` and `token-mint` Middlewares.
- A "Rate-limiting Plugin" provides several `rate-limit-*` Middlewares for different keying strategies.
- A "Compliance Plugin" provides `compliance-tree-enforce` + `audit-route-by-compliance` Middlewares.
- A "Wire-format conversion Plugin" provides `wire-format-convert` Middlewares for the recognized Wire Format pairs.
- A "Vendor Anthropic Plugin" provides `dispatch-to-anthropic` and `parse-anthropic-event-stream`.
- An "MCP Plugin" provides `parse-mcp-frame`, `mcp-notification-fanout`, `mcp-progress-token-remap`, `mcp-subscription-state`, `mcp-cancellation` Middlewares + Wire Format Registry entries for the MCP-over-stdio / SSE / Streamable HTTP transports.

**MCP support is a Plugin, not a parallel runtime.** Concretely: an MCP tool call flows through the *same* Stage sequence as an LLM call (auth-resolve, scope-resolve, work-setup, pre-effect policy, routing, effect, response-stream, attribution, audit-emit). The Middlewares that fire at each Stage differ — at the effect stage, `dispatch-to-mcp-server` runs instead of `dispatch-to-anthropic`; at response-stream, `mcp-notification-fanout` runs instead of `parse-llm-sse-stream`. The cross-cutting Middlewares (rate-limit, ACL, audit-emit, attribution, compliance-tree-enforce) are *identical code*, reading the same `ActionContext`, producing the same shape of Actions — only the `Target` value differs (`Target::McpTool` vs. `Target::Llm`). This is the test from [tool-governance.md](tool-governance.md): if an LLM rate-limit Middleware can't be used directly on MCP tool calls without modification, transport and domain are still conflated somewhere.

A **Capability** is a declared dependency a Plugin needs to function. Capabilities are how Plugins compose without hardcoding dependencies on each other:

- The "Compliance Plugin" depends on Capability `auth-context-resolved` (some other Plugin must populate the auth context first).
- The "Audit Plugin" depends on Capability `audit-destination-configured` (the platform's audit destination must be addressable).
- The "Wire-format conversion Plugin" depends on Capability `inbound-format-parsed` and `outbound-format-known`.

The framework assembles the Pipeline from Plugins + Capabilities. Each Plugin declares what it *provides* (Middlewares at certain Stages, Capabilities to other Plugins) and what it *requires* (Capabilities from other Plugins). The framework resolves the dependency graph and orders the Middlewares.

**Why this matters for the [god-crate problem](whats-narrow.md).** Today, every new feature must touch the core to register itself. With Plugins + Capabilities, a new feature is a new Plugin that declares its dependencies; the core doesn't change. Different teams ship Plugins without merge-conflicting on the same file.

**A Plugin contributes at two planes.** Most contribute only the first: **Middlewares** (+ the Capabilities they provide/require) shape a call on the *data plane* — the proxy chain. A Plugin may also contribute a **management-route surface** on the *control plane* — endpoints for administering the Plugin itself (mint a key, revoke a credential, list recordings). Management routes are answered **locally** — the gateway *authors* the response; nothing is forwarded upstream — and live under a reserved per-Plugin subtree, the mirror of a Provider's proxy subtree (see [Targets → Ingress, subtree ownership](targets.md#ingress-not-a-concept)). They never touch proxy routing: the proxy router stays dumb (path → Provider → forward); the server mounts each Plugin's management subtree alongside the proxy fallback. Adding a management surface is additive — a new subtree, no central route registry, no edits to existing files.

#### Contract

A **Plugin is a packaging unit; a Middleware is the runtime + ordering unit.** A Plugin never runs — it ships Middlewares and the Capabilities they need/offer. The thing that executes at a Stage, reads Sources, and must be ordered relative to its peers is the **Middleware**. This altitude is load-bearing: ordering declared at the *Plugin* level silently breaks the moment a Plugin ships more than one Middleware at a Stage.

- **`provides` / `requires` are declared per Middleware** (a Plugin's declaration is the aggregate of its Middlewares'). So a consumer Middleware runs after the producer Middleware **even when they live in the same Plugin or the same Stage**.
- **Within a Stage, order is the topological sort of the Capability DAG over Middlewares** — consumer strictly after provider.
- **Capability edges are hard order; `priority` orders the rest; name breaks the final tie.** A *correctness* dependency between two same-Stage Middlewares MUST be a declared **Capability edge** — the topological sort honors every edge absolutely (a consumer never precedes its provider, whatever the priorities). Default order comes from **`priority`**: each Middleware inherits its **Stage's wide-spaced** value (`0, 100, 200, … 900` — gaps of 100, the init.d / BASIC-line-number trick), and config can **override** it *by name* to slot a Middleware *between* Stages (e.g. `priority = { "rate-limit" = 450 }`) without renumbering anything. Among independent, ready Middlewares the lower priority runs first; priority can **never** reorder across a Capability edge (the edge always wins), so a real dependency expressed *only* as a priority is a composition bug. A same-`priority` pair with no edge is the **residual tie** — broken by Middleware name for a stable, reproducible build; such peers MUST commute, so that order is not contractual (renaming changes the build order, never the behavior).
- **Reads enforce the edges.** A Middleware reads only declared Information Sources; some Middleware ordered before it must provide each required Source. A required Source unpopulated at the consumer's Stage is a configuration error surfaced **loudly** — never silently swallowed into a `null` read (an observability Middleware that reads an absent Source is still a misconfiguration, not a no-op to hide). *(Implementation status: the Capability `requires`/`provides` edges — including the auth keystone below — are checked at **composition (build) time**; the per-Source `reads()` coverage check is enforced **per call at runtime** (a loud error, not a silent `null`) and is a tracked gap to move to build time. See the totality-checks roadmap item.)*

This is what makes "ordering by dependency, not by name" *true* rather than aspirational: the only orderings that exist are (1) forced by a declared Capability edge or (2) declared not to matter.

#### Contract — authentication resolves, authorization decides

Authentication and authorization are **two Middlewares at two Stages joined by one Capability edge** — never one thing. (The first pass conflated them into a single "auth layer" that both resolved an Identity *and* returned 401; that is the error this contract rules out.)

- **Authentication** (Stage `auth-resolve`) turns a credential into the `Identity` Information Source — **resolve-or-absent**. A missing, malformed, or unverifiable credential leaves `Identity` *absent*; authentication **never emits a terminal Action**, never 401s. Its only outputs are the Source and the `auth-context-resolved` Capability it *provides*. Several mechanisms can do this — an **API-key** Middleware (key → Identity), an **IdP-token** Middleware (validate a bearer JWT → Identity) — and each provides the *same* Capability and populates the *same* Source.
- **Authorization** (Stage `pre-effect policy`) *consumes* the (possibly-absent) `Identity` and decides — and it decides per **target**, not as a blanket gate. The shape is an ACL keyed on `(Identity, target)`: a target with no rule is **public** (anyone, even anonymous); a **restricted** target admits only identities its rule allows — `Reject{403}` for an authenticated-but-disallowed identity, `Reject{401}` when none resolved. ("Require auth everywhere" is just the degenerate case where every target carries a rule.) This is a separate Middleware (`authorize`); a public target is public *by construction* (no rule), not by a special-case branch inside an auth layer.
- **The edge is a Capability.** `authorize` *requires* `auth-context-resolved`; authentication *provides* it. The composer orders authentication first and — edges being checked at composition time — **refuses to build** a composition where `authorize` is present with no provider (you cannot authorize without an authenticator to resolve identities). An allow/deny is never settled by incidental order, and an authorization Middleware can never read an *absent* Identity as a silent allow or deny. This is the [never-run-an-invalid-config](#plugin--capability) guarantee, on the auth edge.

**One IdP, defined once, referenced — not redefined per mechanism.** The IdP is a single **trust anchor** (issuer + signing keys + audience) the gateway federates with. The *same* definition is consumed two ways: the **IdP-token** mechanism validates a presented JWT against it *per request*; the **API-key** mechanism's key-**minting** [management route](#plugin--capability) gates on it *once, at issuance* (the human authenticates to the IdP, then receives a gateway key that later requests merely look up). Both reference the one anchor by name — realized as a top-level IdP definition the auth Plugin *references* (the mirror of how a Provider is defined once and referenced), never an IdP re-described inside each mechanism.

Why the split is load-bearing: conflating resolution and rejection makes an unauthenticated route impossible and welds every mechanism to the rejection policy. Splitting them lets authorization be written **once**, against the Source, independent of how the Identity was obtained.

## How the two governance surfaces attach

The Data plane has two governance surfaces — **observability** and **action** — per [Product](product.md#observability-and-action--two-governance-surfaces). Middlewares attach to one or the other (or both):

**Observability-surface attachment.** A Middleware on this surface *reads from Information Sources and writes to observability sinks* (traces, metrics, audit destinations, event-stream consumers). It does not change the call's outcome. Observability Middlewares can attach at *any* Stage and they don't block the call from advancing.

**Action-surface attachment.** A Middleware on this surface *produces Reactive or Imperative Actions.* It can reject the call, modify it, pick a downstream target, write external state. Action Middlewares may block the call (an Allow/Deny verdict that denies stops the Pipeline).

Surface attachment is a property of the Middleware, declared at registration. A Middleware can attach to both surfaces — `audit-emit` observes everything that happened (observability) and writes the audit record (action). The attachment is what determines:

- **What Information Sources the Middleware can read.** Both planes can read everything in scope.
- **Whether the Middleware can block.** Only action-plane Middlewares can. Observability Middlewares are non-blocking by structural rule — they cannot prevent the call from advancing.
- **Whether failure stops the Pipeline.** An action-plane Middleware throwing or returning Deny halts the call. An observability-plane Middleware throwing is logged but does not halt — the call continues without that observation.

In **Direct** traffic, a single Middleware often does both — observes the LLM call and decides whether to forward/modify/reject in the same pass. The surfaces are co-located because the LLM call *is* the unit being governed.

In **Indirect** traffic, the surfaces pull apart:

- Observability Middlewares at the `response-stream` Stage consume vendor event-stream messages (per-tool-call cost, per-LLM-call inside the agent, session lifecycle events).
- Action Middlewares at the `pre-effect policy` and `dispatch` Stages operate on agent-API submissions (which agent, with what params, what tools allowed).
- The *unit of observation* (an event-stream message) is not the *unit of action* (an agent-API call). The same Middleware almost never bridges both. Multiple Middlewares run in parallel: observability ones consume the event stream, action ones gate the submissions.

The Pipeline structure doesn't need to know this — it just runs Middlewares. The planes are a property of how Middlewares attach, not a separate piece of plumbing.

## What the data domains commit Behavior to

The data-side commitments aren't abstract claims — each one constrains Behavior structurally. The data side gave us nouns; Behavior gives us verbs that must respect those nouns.

| Data-side commitment | Behavior implication |
| --- | --- |
| [Identity delegation (#1–#4)](auth.md#delegation-chain--the-dynamic-side-of-identity) | Impersonation isn't a Middleware option (#1); the chain is exposed in full and policy keying is free (#2); a Middleware can't admit a multi-Principal chain — batching splits into multiple Pipeline runs (#3); authorization reads the Principal slot only, Actor memberships are observable but never authorizing (#4). |
| [Identity authorship #1 (every non-human has a creator)](auth.md#authorship-chain--the-static-side-of-identity) | A spawn-authority Middleware *must* run before any chain comes into being. The Pipeline literally cannot enter Stage 0 without it. |
| [Identity authorship #2 (immutable)](auth.md#authorship-chain--the-static-side-of-identity) | No Middleware can rewrite `Identity.created_by`. Transfers are new Identities. |
| [Identity authorship #3 (blueprint-vs-instance)](auth.md#authorship-chain--the-static-side-of-identity) | The Middlewares that issue per-instance attenuated tokens distinguish blueprint and instance Identities. Blueprint credential rotation is its own Middleware/control-plane process. |
| [Spawn-authority as separate moment](auth.md#identity) | Stage −1 exists. It runs before Stage 0. |
| [Workspace required-ness is conditional](auth.md#workspace-trees) | Required-tree-enforcement Middlewares read `(Tree × resolved Provider/Model/Deployment)` at the `pre-effect policy` Stage — *after* routing has produced a target, so the conditional has something to condition on. |
| [Trust line](auth.md#the-trust-line--enforced-vs-advisory) | Authorization Middlewares read enforced Information Sources only. Attribution Middlewares can read both but record the trust ceiling of their output. |
| [Wire Format Converters](targets.md#wire-format) | A Converter is a Middleware at Stage 7 (translate). Same-format calls have no Wire-Format Converter running at this Stage; cross-format calls have one. |
| [Cross-Model translation with explicit fidelity](targets.md#translation) | A translation Middleware at Stage 7 reads the source/target Model capability matrices and consults a fidelity Policy. The Policy verdict (`proceed` / `proceed-with-degradation` / `reject-and-fall-back`) is recorded as an Information Source consumed by audit and attribution Middlewares downstream. Translation cannot silently lose capability — the gap set is structural data, not a log line. |
| [Capability matrices on Model](targets.md#model) | The matrix is a typed Information Source — translation, routing, and acceptance Middlewares all read it. Implementation is "data loaded into the framework's Wire-Format Registry," not "narrative in docs." |
| [Cross-flavor relationships (e.g., Compliance ↔ Data Boundary)](auth.md#workspace) | A Middleware at `pre-effect policy` reads two Workspace memberships + Data Boundary and enforces composition. |
| [Cost Category trust ceiling](cost-and-usage.md#cost-category) | The attribution Middleware records the lowest trust ceiling of its inputs; downstream rollups inherit. Categories that mix advisory Tags and enforced Workspace dimensions surface as advisory. |
| [Ingress is not a concept](targets.md#ingress-not-a-concept) | Stage 0 is implementation. Different ingress types (HTTP, queue, gRPC) are different Stage-0 Middleware configurations, not different Pipelines. |

This is what makes the data-side decisions *structural*, not just stylistic. Each one rules out an implementation it might be tempting to write.

## A Behavior view of the lifecycle

The [request lifecycle](lifecycle.md) walks one call through all five domains. From the Behavior side specifically, the same call looks like this:

```
Pipeline run for "Alice asks Claude Code to summarize a design doc":

  Stage −1: spawn-authority
    [action]         spawn-authority-check         allow

  Stage 0: ingress
    [observability]  ingress-trace-start
    [action]         http-parse

  Stage 1: auth-resolve
    [observability]  auth-trace
    [action]         auth-resolve                  Identity chain verified

  Stage 2: scope-resolve
    [action]         workspace-resolve             (Project=foo, Environment=dev); no Processing Boundary

  Stage 3: trust-line
    [marker]         partition advisory / enforced

  Stage 4: work-setup
    [action]         task-mint                     task-9c2e
    [action]         session-mint                  session-9c2e-0001 (under task)

  Stage 5: pre-effect policy
    [action]         rate-limit-principal-model    allow
    [action]         acl-deployment-tier            allow
    [action]         workspace-state                allow (foo + dev both active)
    [observability]  policy-decisions-trace

  Stage 6: routing
    [action]         routing-pick-deployment        claude-opus-4-7@anthropic
                       (Choice Policy consulted Workspace + Data Boundary + health)

  Stage 7: wire-format-convert
    [no Middleware runs — Wire Format match]

  Stage 8: dispatch
    [action]         dispatch-to-anthropic          outbound call sent
    [observability]  outbound-trace-event

  Stage 9: response-stream
    [observability]  tokens-stream
    [observability]  cost-stream
    [observability]  audit-append-delta

  Stage 10: attribution
    [action]         attribution-assign             Cost Category = "Engineering Features"

  Stage 11: audit-emit
    [action]         audit-emit                     Imperative: write two-chain audit record

  Stage 12: egress
    [action]         http-respond                   response returned to caller
```

Every step at every Stage is a Middleware. Same Pipeline runs for Indirect — the Middlewares at Stage 6, 8, 9 differ (the dispatch Middleware sends an agent-API call; response-stream Middlewares parse vendor events; routing may resolve a managed-agent Deployment with an unresolved Model), but the Stage shape is identical.

## Plugin model + Capability dependencies (sketch)

The mechanism that makes Plugins + Middlewares actually compose. *Substantially open — this section is a sketch, not a settled commitment.*

The shape we're heading toward:

- **Plugins register at gateway startup** (and ideally at hot-reload time later). Each Plugin declares:
    - Which Middlewares it provides, at which Stages.
    - Which Capabilities it requires (e.g., `auth-context-resolved`, `audit-destination-configured`).
    - Which Capabilities it provides to other Plugins (e.g., `auth-resolve-oauth2-1` provides `auth-context-resolved`).
- **The framework resolves the dependency graph using a Topological Sort (DAG).** At boot, the gateway builds a Directed Acyclic Graph of all Plugins and their Capability relationships. If there are missing dependencies or circular loops, the gateway fails to boot instantly. This guarantees deterministic ordering and fails fast on invalid configurations.
- **Within a Stage, Middleware ordering** is the topological sort of Capability dependencies over **Middlewares** (see [Plugin + Capability → Contract](#plugin--capability)) — edges are hard. Default order is by `priority` (each Middleware inherits its Stage's wide-spaced value `0..900`; config can override it by name to slot between Stages), always **subordinate to edges**; a same-priority pair with no edge is broken by name for a stable build and must commute.
- **Per-Tenant Pipeline variation** is supported by per-Tenant Plugin enablement and per-Tenant Middleware configuration. Pipeline *shape* (Stage sequence) is global; *content* (Middleware composition at each Stage) varies per Tenant.

The plugin model is what makes [whats-narrow.md](whats-narrow.md) addressable: every issue in that doc traces to "the core knows about every feature." Plugins are the structural answer. Concrete plugin-loading mechanism, hot-reload boundaries, and configuration schema are implementation; the *conceptual* commitment is the Plugin + Capability shape.

## Open questions

The concept-level model is mostly closed; most items below are implementation choices behind that interface.

| Concern | What's open |
| --- | --- |
| **Stage list** | The Stage sequence above is a sketch. The right boundaries (e.g., does `trust-line` deserve its own Stage or is it a marker on Sources?) firm up as we implement. |
| **Per-Tenant Pipeline shape variation** | We commit to Pipeline-shape-invariant across cells. Across Tenants is open — do we also keep it invariant (with per-Tenant Middleware config the only variation), or admit per-Tenant Stage extensions? Lean: invariant. |
| **Hot reload** | Can Plugins be added / removed without restart? At what granularity? Per Middleware? Per Plugin? Per Tenant? |
| **Imperative Action audit** | Should every Imperative Action carry a back-pointer to the Reactive Stage that triggered it? (Yes — for replay.) Storage shape is implementation. |
| **Plugin distribution** | How Plugins are shipped — in-tree vs out-of-tree, dynamic loading vs build-time linking. WASM plugins (per [tier3b-proxy-wasm.md](../tier3b-proxy-wasm.md)) is one path. |
| **Configuration shape** | How customers declare which Plugins and Middleware configurations to enable per Tenant. IaC-based, control-plane API, both. Probably both, with IaC as the source of truth. |

What's *settled* at the concept level (was open in earlier drafts): Capability resolution and Middleware ordering within a Stage are a topological sort at startup over Middlewares (not Plugins), fail-fast on missing or circular dependencies; default order is by `priority` (each Middleware inherits its Stage's wide-spaced value `0..900`, config-overridable by name to slot between Stages), always subordinate to Capability edges; a same-priority pair with no edge is broken by name for a stable build and must commute. The Pipeline is strictly scoped to a single Tenant's context — cross-tenant concerns (global rate limiting, billing rollups) are asynchronous Control plane jobs consuming emitted audit logs, not Middlewares on the hot path. Middleware testability is the `fn(State) → Action` shape — typed Information Sources in, Actions out, no global state to mock.

## Thesis

**The gateway is a Pipeline of Middlewares.** That's the only structural invariant. The data domains supply the typed Information Sources; Behavior supplies the Stages, Middlewares, Policies, and Actions that consume them. Observability and control are two independent surfaces a Middleware can attach to, each via direct or indirect mechanism — co-located in Direct traffic, structurally separated under Indirect mechanisms. The Pipeline shape is invariant across every traffic shape; Middleware composition varies per surface, per Tenant, per deployment. Nothing in the gateway is hardcoded except the Pipeline shape — auth, rate limits, routing, wire-format conversion, audit, attribution, cross-flavor enforcement all ship as Plugins of Middlewares declaring Capabilities and registering at Stages. The data-side commitments rule out impersonation, authority expansion, ingress-as-concept, and mutable authorship; the plugin model rules out the god crate.
