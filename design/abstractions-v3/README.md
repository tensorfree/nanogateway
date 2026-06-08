# tensorzero abstractions (v3)

*Earlier draft: [v2](../abstractions.md) — focused on the request-based subset.*

This directory holds the v3 conceptual model for **AI Mission Control** — the platform that governs every surface where a customer's AI traffic flows. **Scope:**

- **Direct LLM calls** — OpenAI, Anthropic, Bedrock, Vertex, vLLM, self-hosted
- **Customer-orchestrated agent loops** — LangChain, CrewAI, custom harnesses
- **Vendor-managed agent runtimes** — OpenAI Responses, Anthropic Claude Managed Agents, Bedrock AgentCore, Microsoft Foundry Agent Service, Google Agent Engine
- **MCP tool calls, resource reads, prompts** — customer-hosted MCP servers (direct mechanisms recovered) and vendor-internal MCP (named honestly when not directly governable)
- **A2A agent-to-agent messages** on our wire
- **Vendor event streams** — Cowork OTel, AgentCore tracing, Foundry telemetry — for traffic that doesn't cross us directly

**One conceptual model covers all of these uniformly** — same five domains, same Pipeline shape, same audit envelope. The differences across surfaces are in *which mechanisms (direct + indirect) are available* and *which Middlewares compose at each Stage*, not in the architectural model itself. The classic "proxy" and "LLM gateway" framings cover only the upper-left cell of this surface set; the rest of the doc set is about breaking out of that frame.

This file is the short index: a one-screen summary of each major section, linking out to the full subdocs. The [competition folder](../competition/) holds the categorized landscape of vendors across MCP, LLM gateway, identity / authorization, and adjacent categories.

## Contents

- [**Product**](product.md) — why mission control, what makes it different from a proxy
- [**Concepts**](#concepts) — the data-side domains (one subdoc each)
  - [Auth](auth.md) — tenancy, grouping, identity (the biggest domain)
  - [Targets](targets.md) — what's being addressed
  - [Work](work.md) — what's happening
  - [Cost & Usage](cost-and-usage.md) — how usage is grouped and rolled up
  - [Behavior](behavior.md) — how the gateway decides (the middleware-pipeline domain)
  - [Dispatch](dispatch.md) — how the gateway *executes* the decision (the dispatch kernel, effect kinds, fan-out + reconciliation, governed re-dispatch — "Forwarder is one effect, not the spine")
- [**Request lifecycle**](lifecycle.md) — how all five domains compose for a single call (sessioned LLM-call traffic, with a vendor-managed-runtime contrast)
- [**Architectural properties**](properties.md) — what the new architecture must satisfy by design (auditability, change locality, orthogonality, additivity, hot reload, multi-tenancy, blast radius, …)
- [**Tool-call governance**](tool-governance.md) — why tool/MCP governance is a first-class priority equal to LLM governance, and how it lands in the choice between adopting standards (RFC 8693 + Cedar + SPIFFE) and differentiating on architectural commitments
- [**What's narrow**](whats-narrow.md) — where the current implementation's shape is the constraint, and what the v3 framing addresses
- [**Sequencing**](sequencing.md) — directional roadmap of what ships when, mapped to the three phases
- [**Indirect landscape**](indirect-landscape.md) — research survey of the Indirect AI market (cloud agent platforms, frontier-vendor agent products, SDKs, A2A/MCP protocols, enterprise demand, CISO pain)
- [**How to use this doc set**](#how-to-use-this-doc-set) — what to read for what

---

## [Product — mission control for enterprise AI](product.md)

**The product is mission control. The gateway is one component.**

The hardest reframing internally — and the one this whole document is in service of — is the shift from *"we are building a gateway"* to *"we are building a platform, and the gateway is one of its components."* Both framings agree the gateway is load-bearing. They produce very different products. See [The product is mission control. The gateway is one component.](product.md#the-product-is-mission-control-the-gateway-is-one-component) for the component map and the diagnostic tests.

AI is becoming the **oxygen of the enterprise** — every AI call flows through one place. tensorzero sits at that chokepoint.

The architectural framing is **mission control**, not gateway-as-proxy. A classic HTTP proxy attaches at one surface (the LLM call on the wire) using one mechanism per axis (the bytes it sees, the bytes it modifies). That works when the customer's LLM call is the unit *and* it crosses the proxy. **Two market trends break that:** AI is moving into vendor-managed runtimes (the LLM call lives inside vendor infrastructure, doesn't cross any customer-side gateway) and into sessioned multi-call interactions (what matters rolls up at the session level, not the per-call level). The proxy framing has zero purchase on either.

The structural basis at two levels. **Architecturally**, mission control separates a *Control plane* (where decisions live) from one or more *Data planes* (where calls are carried); a classic gateway collapses them into one binary, which is the constraint, not the feature. **In governance, observability and control are two independent concepts**, each with two mechanism dimensions — **direct** (we sit in the path) and **indirect** (the vendor exports telemetry, or exposes an API we can call). They're separable: vendors are increasingly exporting observability under CISO pressure; vendors are *not* surrendering control. A surface can be high-observe + low-control, low-observe + high-control, high on both, low on both — all real combinations. **Mission control is the platform that attaches at every available mechanism, on each axis, at every surface — surfaces honestly per surface what's not achievable, and audits every Action back to the customer policy that delegated it.** Universal routers exercise control without explicit delegation (best-effort, silent). Cloud vendor-managed runtimes exercise control but retain it. We delegate.

The strategic bet: **anyone who keeps the model rooted in "gateway for HTTP requests" loses the battle for mission control of AI.** That constraint shapes the rest of the doc — "call" instead of "request," "ingress" instead of "route," "Indirect" treated equal to "Direct."

**Three bars to clear.** Enterprise infrastructure basics (table stakes); **universal translation** (table stakes — every serious 2026 AI control point speaks every major wire format on day one, no buyer accepts "translation is on the roadmap"); architecture built for AI usage specifically (where we win). Translation in the box is the floor of the product, not Phase 2.

**Three phases** — but **as value narrative, not build order.** What ships on day one: universal translation, Control/Data plane separation, observability + control attachment across direct + indirect mechanisms. The phasing is *how much control the customer delegates to us, in order, as trust extends*: **Phase 1 — Governance** *(delegation: minimal)* (the wedge — audit, attribution, observability, identity, cost, *consolidated across all your vendor traffic by virtue of the unified data plane*; the customer still owns Model + Provider choice); **Phase 2 — Honest translation** *(delegation: mechanical)* (the expansion — same translation surface as universal routers, plus explicit fidelity accounting that addresses the silent quality regressions every team that's tried universal routers in production has stories about; the customer still picks vendors, we make their choice mechanical and honest); **Phase 3 — AI Partner** *(delegation: decision authority)* (the compounding — *we own the Model layer*: auto-routing, customer-specific fine-tunes, self-hosted inference, eventually net-new Models trained on the customer's production traffic, under explicit customer-authored policies with audit-replay back to the policy that authorized each decision; OpenAI / Anthropic / Bedrock become components of the customer's Model layer, not the layer itself).

→ [Full Product framing](product.md)

---

## Concepts

Four domains on the data side — **Auth** (whose authority, what scope), **Targets** (what's being addressed), **Work** (what unit of activity), **Cost & Usage** (how usage is grouped and rolled up) — plus **Behavior** (how the gateway decides), deferred until the data side is stable.

Note on naming: this doc reserves "Routing" and "Attribution" for *verbs* — what middlewares do at dispatch time. The *nouns* those verbs operate over live in the data domains: routing targets (Model, Provider, Wire Format, Model Deployment) in **Targets**; usage-rollup dimensions (Tag, Cost Category) in **Cost & Usage**.

### [Auth — tenancy, grouping, identity](auth.md)

**Two anchors** under each Tenant: Tenant is the structural root (a hard outer boundary, the jurisdictional WHERE); Identity is the functional center.

**Three flavors of categorization**, treated as three separate concepts (not one parameterized primitive):

- **WHO — Group** — IdP-sourced, one tree per Tenant. Org chart structure.
- **WHERE — Data Boundary** — gateway-owned, typically one tree per Tenant (a namespace of jurisdictional regions). *Multi-attachment by layer* — the same Data Boundary tree is referenced two different ways: **Tenant** sets the **Jurisdictional Boundary** (contractual, hard envelope, settled at Tenant creation); **Workspace** sets the **Processing Boundary** (runtime constraint on where the work must run, per-call soft policy enforcement). Two layers, same namespace, different enforcement.
- **WHAT — Workspace** — gateway-owned, *many* trees per Tenant (Project, Environment, Compliance, Criticality, plus custom kinds). Each tree is independent.

**Identity runs two chains, not one:**

- **Authorship chain** (static, per-Identity) — every Identity has a `created_by` reference; chains bottom out at humans. Immutable. Blueprint-vs-instance is a first-class split (adopts the Microsoft Entra Agent ID pattern). Goal: every non-human Identity traces back to a human gate.
- **Delegation chain** (dynamic, per-call) — "Actor on behalf of Principal." Closed by four commitments: OBO-only (Principal immutable), free policy keying, one Principal per call, authority from Principal slot only.

**Spawn-authority** is a separate per-call check that gates whether a chain can come into being at all. Three identities are involved any time an agent acts (the agent's own Identity + the author + the spawn-authority).

**The trust line:** anything in the trusted auth context is enforceable; client-supplied data is not. Customers who want strict enforcement model dimensions as Workspace trees; customers who want flexibility use Tags.

**Design goal:** complete auditability and control — every action traceable through delegation to its Principal, every non-human Identity traceable through authorship to a human gate, every spawn explicitly authorized, every authority decision anchored to the Principal slot only.

→ [Full Auth domain](auth.md) (diagrams, cardinality tables, worked scenarios — contractor across two Tenants, autonomous agent gone wrong, HIPAA workflow — and open questions)

### [Targets — what's being addressed](targets.md)

**Four transport-independent concepts** that name a downstream call (LLM, MCP tool, A2A message, vendor agent submission — uniformly), plus **Translation** as the cross-cutting structural mechanism:

- **Model** — capability identity (Claude Opus 4.7, gpt-5, etc.). Intrinsic capabilities + the **capability matrix** (tool-call surface, vision, structured output, thinking, context) live here as typed data.
- **Provider** — hosted upstream service (Anthropic, AWS Bedrock per region, GCP Vertex, self-hosted). Region is a Provider attribute, not a separate dimension.
- **Wire Format** — protocol shape on the wire. Kinds: `LLM-call`, `Tool-call`, `Agent-API`, `A2A-message`.
- **Model Deployment** — the named `(Model, Provider, Wire Format)` triple. The operational primary — what the gateway actually dispatches to.
- **Translation** — three first-class senses, sharing machinery. **Wire-Format conversion** (lossless, OpenAI Chat Completions ↔ Anthropic Messages for same Model); **cross-Model translation** (lossy, `gpt-5` → `claude-haiku`, with explicit fidelity-gap accounting against the capability matrices); **unified API surface** (one customer endpoint translating to whichever vendor wins under the hood — the OpenRouter pattern). Cross-Model translation is the AI Partner Phase-2 prerequisite, and the differentiator vs OpenRouter (which doesn't model fidelity loss honestly).

The four nouns vary independently. **Ingress is not a concept** — how a call reaches the gateway (HTTP route, queue topic, gRPC path) is transport-layer, deliberately outside the model.

→ [Full Targets domain](targets.md) including the Translation subsection

### [Work — what's happening](work.md)

**Two concepts:**

- **Task** — the user-initiated unit of work. Named, addressable, the rollup unit (cost / latency / tokens / audit aggregate here). Owned by an Identity, lives in a Workspace, may carry Tags. Lifecycle: `Pending → Active → Completed | Failed | Cancelled`.
- **Session** — one agent's bounded execution within a Task. Sessions nest when agents call sub-agents; all nested Sessions belong to the same Task. Aggregates per-Session state (cost, tokens, latency, audit, vendor markers).

In tier-1 traffic, Task and Session coincide. In tier-2, a Task contains multiple Sessions (customer-orchestrated agents). In tier-3 (managed-agent), Session shadows the vendor's session resource.

→ [Full Work domain](work.md)

### [Cost & Usage — how usage is grouped and rolled up](cost-and-usage.md)

**Two concepts**, modeled after AWS Cost Allocation Tags and Cost Categories:

- **Tag** — declarative key-value label attached to a call / Task / Session by the client. Advisory, not enforced.
- **Cost Category** — custom rollup definition over Tags and memberships. Lets the analytical view diverge from the org hierarchy.

Distinct from [Auth](auth.md) (which is about who's authorized): Cost & Usage is about how to count and roll up, possibly across dimensions that don't match the org tree. The trust ceiling of a Cost Category is the trust ceiling of its lowest input — Tags are client-supplied and advisory, so any Cost Category using Tags is advisory.

→ [Full Cost & Usage domain](cost-and-usage.md)

### [Behavior — how the gateway decides](behavior.md)

The Behavior domain is *how the gateway acts at runtime*. The data domains gave us nouns; Behavior gives us verbs — routing, attribution, enforcement, conversion — that deliberately stayed out of the data domains.

**Single structural invariant:** *the gateway is a Pipeline of Middlewares.* Each Middleware reads typed **Information Sources** from the data domains, evaluates **Policies** (Allow/Deny, Choice, Annotation), and produces **Actions** — Reactive (affect the current call) or Imperative (affect external state on a Principal's behalf, governed by the OBO-only chain).

**Stages** are points in the Pipeline; the Stage sequence is invariant across traffic shapes. Middlewares register at Stages. Different shapes (LLM call vs managed-agent submission vs MCP tool call) get different Middleware compositions at the same Stages — same Pipeline shape, different attachments and different mechanism mixes (direct vs indirect observability + control).

**Plugins + Capabilities** are the plugin model. A Plugin bundles Middlewares; Capabilities are declared dependencies between Plugins. The framework resolves the dependency graph at startup and assembles the Pipeline. This is the structural answer to the god-crate problem documented in [whats-narrow](whats-narrow.md): new features ship as new Plugins, never by editing the core.

**Observability and action planes** attach to Middlewares: observability Middlewares read sources and write to observability sinks (never blocking); action Middlewares produce Reactive or Imperative Actions (may block). Co-located in Direct traffic; structurally separate in Indirect.

→ [Full Behavior domain](behavior.md) (Information Source / Policy / Action / Middleware / Stage / Pipeline / Plugin / Capability — plus how the data-side commitments concretely constrain Behavior, a Behavior view of the lifecycle, and the plugin-model sketch)

---

## How to use this doc set

The docs are at different depths — read them depending on what you're trying to do.

| If you want to … | Read |
| --- | --- |
| Get the strategy in one read (~25 min) | [Product](product.md) end-to-end. The mission-control framing, the observability/control axis, Control/Data plane, three bars, three phases. This is the bundle for strategy conversations, candidates, design partners. |
| Skim the strategy in 5 min | This README, top to "Concepts." Lands the headlines without depth. |
| See whether the concept model handles real cases | [Auth](auth.md) — specifically the [worked scenarios](auth.md#worked-scenarios--pushing-the-concepts-end-to-end) (contractor across two Tenants, autonomous agent gone wrong, HIPAA workflow). These are the falsification tests. |
| Understand the Identity / agent-authority model in depth | [Auth → Identity](auth.md#identity). Two chains (authorship + delegation) + stewardship + spawn-authority. TL;DR at the top of the section if you want the headline before diving in. |
| Understand what the gateway dispatches to, and translation | [Targets](targets.md). Four concepts (Model / Provider / Wire Format / Model Deployment) + the Translation section (three layers; fidelity-Policy accounting). |
| Understand how it actually runs per call | [Behavior](behavior.md) (Information Source / Policy / Action / Middleware / Stage / Pipeline / Plugin / Capability) + the [request lifecycle](lifecycle.md) walkthrough (one call from spawn-authority to audit envelope). |
| See why the current implementation needs a rewrite | [What's narrow](whats-narrow.md). |
| See what ships when, mapped to the phases | [Sequencing](sequencing.md). |
| Understand the Indirect-AI market — who's shipping what, who's buying, where the governance gap is | [Indirect landscape](indirect-landscape.md). |
| Understand why tool-call governance is a first-class priority, and how that lands in standards-vs-architecture positioning | [Tool-call governance](tool-governance.md). RFC 8693 + Cedar + SPIFFE as the standards layer; delegated-control + per-Action audit replay as the architectural moat. |
| Look at specific competitors (MCP gateways, LLM gateways, identity & authz vendors) | [Competition folder](../competition/). Categorized by category, with per-vendor entries. |

## Where the docs stand

- **[Product](product.md)** — deep. Strategy bundle is share-ready.
- **[Auth](auth.md)** — deep. The biggest concept doc, with three worked scenarios. Heavy if you read end-to-end; sectioned for skimming.
- **[Targets](targets.md)** — deep. Five concepts including Translation as a structural mechanism.
- **[Behavior](behavior.md)** — substantive, but reads more *settled* than it is — the Stage list and plugin/Plugin/Capability model are a *direction*, not a locked spec.
- **[Work](work.md)** / **[Cost & Usage](cost-and-usage.md)** — short. Concept-level definitions are there; worked examples and depth haven't caught up to the rest of the bundle.
- **[Lifecycle](lifecycle.md)** — substantive pedagogical walkthrough; deep in the weeds for strategy readers, valuable for engineering onboarding.
- **[What's narrow](whats-narrow.md)** — short. Names the constraints in the current implementation; share internally, not externally.

## What's settled at the concept level

These are interface commitments — implementation behind them is open, but the concept-level model is closed:

- **Delegation:** OBO-only; free policy keying; one Principal per call; authority from Principal slot only.
- **Authorship:** every non-human Identity has a creator; immutable; blueprint-vs-instance is first-class.
- **Stewardship:** every non-human has a steward resolving to ≥1 active human; transitions audited; defaults to authorship-or-its-Team.
- **Spawn-authority:** separate per-call gate that runs before any delegation chain exists.
- **Ingress is not a concept:** how a call reaches the gateway (HTTP route, queue topic, gRPC path) is transport-layer, deliberately outside the model.
- **Universal translation is table stakes:** ships day one, fidelity accounting structural from day one even if the matrix is narrow at the start.
- **Two architectural planes:** Control plane / Data plane. **Per-surface attachment with two scores: observability + control flavors admitted.** Mission control composes governance across every surface the customer's AI stack exposes ([Indirect landscape](indirect-landscape.md) has the surface matrix).
- **Delegated control:** the gateway exercises control *on the customer's behalf*; every Action records its delegation source (which customer Policy authorized it); no silent decisions. This is what separates us from universal routers (control without explicit delegation) and from cloud Indirect runtimes (control but vendor-retained).
- **Per-surface honesty:** for every surface, the platform surfaces to the customer what's observable, what's controllable, and what's vendor-retained. Honesty is structural, not a footnote.
- **Tool-call governance is first-class** — equal-or-greater priority than LLM-call governance. The five domains apply uniformly across LLM, MCP, agent, A2A surfaces; the differences are in Middleware composition per surface, not in the model. Authorization density (100-1000× more authorization moments per agent session vs. per LLM call) and blast radius (tool calls mutate external systems; LLM calls leak data into responses) make tool-call traffic the CISO-priority surface. See [tool-governance.md](tool-governance.md).

## What's genuinely open

Most open questions in the per-domain "Open questions" sections are *implementation behind a settled interface*. A handful are real concept-level uncertainty:

- **Consolidated billing semantics** across Tenants for multi-Tenant customers (audit, identity directory, configuration sharing).
- **Multi-tree Data Boundary per Tenant** — regulatory zones vs cloud regions vs network zones as separate trees, or one unified tree.
- **Workspace conditional required-ness scope** — which of Provider / Model / Deployment can required-ness condition on.
- **Cross-tree and cross-flavor relationships** — which the framework ships, and how custom Workspace kinds participate.
- **Stewardship default at creation** — User vs Team; structural consequence is whether stewardship is collective by default or individual.
- **Plugin / Plugin / Capability mechanism** — hot-reload boundaries, per-Tenant Pipeline variation, distribution.

## What's needed next, outside the docs

- **Concrete planning.** [Sequencing](sequencing.md) is the *directional* version. Translating each phase into quarterly deliverables, capacity estimates, and dependencies needs a planning conversation.
- **Architecture rewrite execution.** Phase 1 timeline depends on the Control / Data plane separation landing ([whats-narrow.md](whats-narrow.md)). The model commits to the shape; the rewrite is where it becomes real.
