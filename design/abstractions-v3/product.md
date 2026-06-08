# Product — mission control for enterprise AI

← [Back to README](README.md) · Concepts: [Auth](auth.md) · [Targets](targets.md) · [Work](work.md) · [Cost & Usage](cost-and-usage.md) · [Behavior](behavior.md)

AI is affecting business in two distinct ways:

- **In the product they ship.** Customer-facing software where AI is part of the value proposition.
- **In how they operate.** Internal tools and workflows — coding, research, ops — where AI helps employees work.

The two have completely separate goals, owners, budgets, and metrics. They share nothing in *what the AI does for the company* — and everything in *what governance the traffic requires*: same vendors, same identity / cost / audit / compliance surface, same multi-vendor failover problem.

## AI is becoming the oxygen of the enterprise

Within a few years, AI traffic will be as load-bearing as electricity. Products that incorporate it won't work without it. Employees who depend on it won't be productive without it. The cost of an outage, a leak, or a budget overrun grows in proportion.

**tensorzero sits at the chokepoint of that oxygen supply** — every AI call in the company flows through one place. But what counts as an "AI call" is itself moving, in a specific direction.

## Where AI is going

Three market trends shape what mission control has to handle.

**AI is moving into vendor-managed runtimes.** Anthropic Managed Agents, OpenAI Responses with server-side tools, AWS Bedrock AgentCore, Microsoft Foundry Agent Service, Google Agent Engine — every major vendor now ships a managed agent runtime where the LLM call happens inside their infrastructure. The customer's gateway no longer sits in the LLM call path. *This is the trend that breaks the proxy framing.*

**AI is moving into sessioned, multi-call interactions.** Managed agent sessions, multi-turn customer-orchestrated agent loops, long-running task runs — the unit of work that matters increasingly carries shared state across many calls. Cost, latency, audit, attribution roll up at the session level, not the per-call level. *This is the trend that breaks the single-call governance model.*

**AI is moving into tool-rich agent workloads — MCP, A2A, customer-hosted tool servers.** Agents don't just call LLMs; they call dozens of tools per session, often more tool calls than LLM calls. MCP adoption hit 78% production by Q1 2026 (up from 31% YoY); A2A is at 150+ orgs with v1.0 stable. Every public agent incident in 2025-26 ([Meta Sev-1](https://www.kiteworks.com/cybersecurity-risk-management/meta-rogue-ai-agent-data-exposure-governance/), [PocketOS](https://thenewstack.io/ai-agents-credential-crisis/), [Vercel breach](https://www.darkreading.com/cloud-security/microsoft-salesforce-patch-ai-agent-data-leak-flaws)) was a *tool-call* failure, not an LLM-call failure — tools mutate external systems, so the failure mode is *data leaked / records deleted / messages sent*, not just *bad output returned*. *This is the trend that makes tool-call governance equal-or-greater priority than LLM-call governance for everything a CISO actually asks.* See [tool-governance.md](tool-governance.md) for the full framing.

All three trends compound. *Vendor-managed sessioned agents with rich tool inventories* are where strategic budget is going, and where the proxy + per-call + LLM-only governance pattern has zero purchase. The conceptual model has to admit all of this from day one. (Session and Task as first-class units of work live in [Work](work.md); they're a lower-level concept the gateway tracks. The architectural answer to vendor-managed runtimes is the **observability/control** framing introduced below — that's the axis that actually drives the architecture. Tool-call governance reuses the same five domains as LLM-call governance — same Pipeline, same audit envelope, different Middleware composition.)

## Beyond a proxy: mission control for enterprise AI

The market trends break the proxy framing. **A classic HTTP proxy attaches at one surface (the LLM call on the wire) using one mechanism per axis** — observability via the bytes it sees, control via the bytes it modifies. That works when the customer's LLM call is the unit *and* it crosses the proxy. Vendor-managed runtimes break that — the LLM call lives inside vendor infrastructure and never traverses the proxy. Multi-call sessioned interactions break the unit assumption — what the customer cares about rolls up at the session level. Patching a proxy with a new code path per agent protocol or per traffic shape covers one case at a time and goes legacy when the next case ships.

tensorzero is best understood as **mission control for enterprise AI**: one architecture that attaches at *every* surface where the customer's AI work happens, using *every* mechanism available — direct (in-path observation, in-path control) *and* indirect (vendor-exported telemetry, vendor-exposed APIs). The progression from chokepoint to partner is the strategic arc of the product.

**The strategic bet underneath:** anyone who keeps the model rooted in *"gateway for HTTP requests"* loses the battle for mission control of AI. The upper-left cell is the smallest piece of enterprise AI governance and shrinks proportionally as Indirect and Session traffic grow. Breaking out of the request-shaped frame — at the concept level, the data-model level, the policy level — is the prerequisite, not the bonus.

## Three bars to clear

Earning the mission-control position requires clearing three bars. Two are table stakes — non-differentiating, must-be-present from day one. One is where we win.

**Bar 1 — Enterprise infrastructure basics.** Security, uptime, audit integrity, predictable performance at scale. Built in Rust for safety and throughput together. Non-negotiable, but not differentiating — nobody ships an AI gateway claiming they don't intend to be reliable.

**Bar 2 — Universal translation.** Every major wire format and Model represented on day one. A 2026 buyer evaluating an AI control point will not accept *"translation is on the roadmap"* — they have OpenAI SDK code, Anthropic SDK code, Bedrock code, and they're not rewriting any of it to try a new product. **Translation is the price of admission to the conversation, not a Phase-2 feature.** Universal-router products (OpenRouter, LiteLLM, Portkey, Kong AI, others) have made this the baseline expectation. We meet it — the matrix takes time to broaden, but we ship enough to be considered, and the **fidelity accounting is structural from day one** even when the matrix is narrow.

**Bar 3 — An architecture built for AI usage specifically.** tensorzero takes variety as the default: the same primitives govern direct LLM calls, customer-orchestrated agents, vendor-managed agents, and tool traffic under one framework. **Observability and control are treated as two independent concepts, each with direct and indirect mechanism dimensions, attached at every available surface.** Governance attaches to whatever unit of work the traffic exposes — call, session, agent run, tool exchange — and at whatever mechanism the surface admits. The vendor-managed agent case is the sharpest test: the gateway never sees the inner LLM calls (no direct observability or control there), so governance has to live on the surfaces the vendor *does* expose — indirect observability via OTel exports, indirect control via cancel-session APIs, plus protocol surfaces (MCP, A2A) where direct mechanisms can be recovered. **This is where we win** — and the rest of this document is about how we clear it.

**Translation is necessary and not sufficient.** Every serious AI control point in 2026 speaks every major wire format on day one — that's the floor, not the ceiling. The question isn't *whether* you translate; it's whether your translation is honest about what it loses, and whether the rest of your product is built for anything beyond translation. We answer yes to both.

## The product is mission control. The gateway is one component.

The single most important reframing in this document — and the hardest one to hold internally — is the shift from **"we are building a gateway"** to **"we are building a platform, and the gateway is one of its components."**

Both framings agree the gateway is load-bearing. Without it, no AI traffic flows through us; nothing else has data. But the two framings produce very different products:

- *"We are building a gateway"* — the Data plane and the Control plane are collapsed into one binary, configured the same way, redeployed together. Every new feature is "what do we add to the gateway?" Observability is a gateway plugin. Identity sync is a gateway feature. Policy lives in `config.toml`. The product surface *is* the binary's surface.
- *"We are building a platform"* — the **Control plane and the Data plane are separate.** One Control plane drives many things: one or more Data plane instances (per Tenant, per region, including the agent-API surfaces of Indirect traffic), the Observability & Audit backend, the AI Partner flywheel. Every new feature is *"is this Control plane work or Data plane work? Does it configure something or does it carry calls?"* The product surface is the *Control plane's API* + what it drives.

Same word, very different products. Stuffing the Control plane into the Data-plane binary is what produces the current implementation friction described in [what's narrow](whats-narrow.md) — the "god crate," the monolithic core, the "one auth, one rate limiter" trap. Those aren't gateway bugs; they're symptoms of the Control plane having no separate home.

### The component map

```mermaid
graph TB
    subgraph MC["<b>Mission Control</b>"]
        CP["<b>Control plane</b><br/><i>where decisions live · configures everything below · cold path</i>"]

        subgraph DRIVEN["<b>Driven by the Control plane</b>"]
            direction LR
            DP["<b>Data plane(s)</b><br/><i>hot path · per call</i><br/>can be many: per Tenant, per region,<br/>multiple managed-agent surfaces"]
            OBS["<b>Observability &amp; Audit</b>"]
            FLY["<b>AI Partner</b><br/><i>Phase 3</i>"]
        end

        CP -.-> DP
        CP -.-> OBS
        CP -.-> FLY
        DP -.-> OBS
        OBS -.-> FLY
    end
```

One Control plane drives everything. The **Data plane** is one of several things it drives — and there can be many Data plane instances (per Tenant, per region, including the agent-API surfaces of Indirect traffic). **Observability & Audit** records what the Data plane(s) do; **AI Partner** consumes that record back into routing decisions. The Control plane configures all three.

**The classic-proxy collapse is what makes this hard to see.** When the Control plane and the Data plane are fused into one binary — config baked in, the policy decisions and the data path running in the same process — the "gateway" looks like one thing. Mission control's structural claim is that **separating the Control plane from the Data plane(s)** is what produces a platform: configuration without redeploy, multiple Data plane instances driven by one Control plane, governance that reaches across Direct *and* Indirect traffic uniformly.

### The three mental tests

Three questions resolve differently under each framing. When the team is unsure which framing they're operating under, these are the diagnostic:

| Question | *"Gateway"* framing (Data + Control collapsed) | *"Mission control"* framing (Data and Control separate) |
| --- | --- | --- |
| Where does this feature go? | "Add it to the gateway." | "Is this Data plane work or Control plane work? Hot-path or configuration?" |
| What does a competitor look like? | Other LLM gateways — collapsed binaries with their own config surface. | Other platforms, with a separate Control plane driving Data plane(s) and the rest of mission control. |
| What does AI Partner (Phase 3) depend on? | "A gateway feature we'll ship later." | The Control plane to drive routing decisions, the Data plane(s) to enact them, and the Observability backend to feed the flywheel. **You can't ship Phase 3 from a collapsed gateway** — the Control plane has no decision surface to make routing calls from. |

The phase progression below only makes sense under the mission-control framing. The flywheel needs the Control plane separated from the Data plane(s) so decisions can outlive any single call; a collapsed binary has no place for that to live.

**Holding the framing in the day-to-day is the hard part.** The team builds the data plane every day — they ship to it, they read about gateways online, the other components are either nascent or implied. Two practices help: (1) **name components explicitly in design discussions** ("this is Control plane work" vs "this is Data plane work" vs "this needs both"); (2) **read the concept docs as platform concepts, not gateway concepts** — when you read [Auth](auth.md), notice how much of it has nothing to do with per-call work and everything to do with what the platform stores, syncs, audits, and exposes.

## Observability and Control — two independent concepts

Mission control rests on a single structural insight: **observability and control are two independent things, each with its own mechanism dimensions, asked separately at every surface where the gateway can attach.** Tools that conflate them into one "intercept the request" mechanism solve a narrow case (the customer's call crosses us, we mutate it as we observe it) and lose everything beyond.

The two are **not OR; they are independent.** A surface can be:

- **High observability + low control** — a vendor exports OTel; we see everything; we can't intervene.
- **Low observability + high control** — a vendor exposes a cancel-session API; we can stop something even though we can't see what's happening inside.
- **High on both** — Direct LLM call, customer-hosted MCP server.
- **Low on both** — a tool invocation inside a vendor-managed agent that we never see and can't reach.

These are real combinations the model has to admit honestly.

### Each concept has two mechanisms — direct and indirect

**Observability at a surface** comes through one or both of:

- **Direct observability** — *we sat in the path; the bytes crossed us*. Customer routes LLM calls through the gateway URL; we host the MCP server the agent calls; the A2A request crosses our network.
- **Indirect observability** — *the vendor pushed us telemetry*. Anthropic Cowork OTel export, AgentCore tracing, Foundry telemetry hooks. We didn't see the bytes — the vendor told us about them.

Both can be true at the same surface. Claude Code configured to route through our gateway URL + Cowork OTel export feeding the same backend = direct observability AND indirect observability, both contributing to what we know. **The gateway's total observability at a surface is the union of both mechanisms wherever they exist.**

**Control at a surface** comes through one or both of:

- **Direct control** — *we sat in the path; we can act on the bytes*. Block, modify, replace, return 429, augment the body, transform the request, choose a different downstream.
- **Indirect control** — *the vendor exposes an API we can call*. Cancel a managed-agent session; freeze a Workspace via policy; revoke an identity; configure a guardrail ahead of time.

Both can be true at one surface. We can sit in front of an OpenAI Responses submission (direct control: block, modify params) *and* call the cancel-API to stop a run already in flight (indirect control). **Total control at a surface is the union of flavors available across both mechanisms.**

### What the trends are doing to each mechanism

Across the 2026 market:

- **Direct observability is staying where it is.** When the LLM call doesn't cross the gateway, we can't observe it directly — that's just the network shape, not a market trend.
- **Indirect observability is opening up.** Cowork OTel export (April 2026), AgentCore tracing GA, Foundry telemetry hooks. CISO pressure is forcing vendors to export more (92% of CISOs lack full visibility into AI identities; vendors have to respond). *Indirect observability is becoming table stakes.*
- **Direct control is staying where it is.** When the LLM call doesn't cross the gateway, we can't mutate it in flight — same network-shape reason.
- **Indirect control is opening up *slowly* and in *vendor-shaped* ways.** Cancel-session APIs, identity / policy configuration surfaces, blueprint-vs-instance attenuation patterns. The flavors admit specific Actions (cancel, freeze, configure-ahead-of-time), not arbitrary mid-run mutation. No vendor has shipped *"intercept and modify our managed-agent run mid-flight"* — that would undo the value prop of the managed runtime.
- **Protocols (MCP, A2A) recover direct mechanisms inside otherwise indirect-only surfaces.** When an agent calls an MCP tool the customer hosts, *direct observability and direct control are recovered at that surface,* even though the surrounding managed-agent run only offers indirect mechanisms. Same for A2A traffic routed through the gateway. Protocols are how customers reclaim direct mechanisms.

**Mission control's structural commitment: attach at every mechanism available, on each axis, at every surface — and surface honestly to the customer where mechanisms aren't available.** That's the architectural job; the [Behavior](behavior.md) domain is where it's implemented.

### How control is expressed and delivered

The Control plane / Data plane split (architecture) and the direct/indirect mechanism dimensions (per-surface attachment) compose:

**The Control plane *expresses* control. Actions *deliver* it through whichever mechanism is available — direct (in-path) or indirect (via vendor API).**

The Control plane is where decisions live. **Actions** are how the Control plane's decisions reach the world. The same control decision lands through different transports depending on which mechanism is available at the surface:

- **Direct mechanism delivery** — a **Reactive Action** in the Data plane Pipeline — the gateway returns 429, rejects mid-Stage, modifies the body, returns a structured error. Co-located with the call.
- **Indirect mechanism delivery** — an **Imperative Action** through a vendor API — the gateway calls the vendor's "cancel session" endpoint, attaches a stop-reason to the next agent submission, blocks further submissions. Out-of-band, asynchronous.

These look totally different at the wire level — HTTP 429 vs vendor API calls. **Structurally they're the same event**: same Control plane decision, same audit envelope, same authority anchoring to the same Principal slot. The Control plane picks the transport based on which mechanism the surface admits; the decision doesn't care.

This is what unifies the architecture. The Control plane doesn't need to know whether enforcement is via direct or indirect mechanism. The audit replay doesn't need separate code paths for *"we returned 429"* vs *"we called Anthropic's cancel-session endpoint"* — both are *Control plane decisions delivered as Actions at the appropriate surface*, recorded the same way. Universal-router products can't reach this because their Data plane is shaped for direct-mechanism delivery only; they have no parallel for indirect-mechanism delivery via agent-API or MCP/A2A traffic.

## Surfaces — what we see, what we control

The product attaches at every surface the customer's AI stack exposes, using every mechanism available at each surface. **Per surface, four scores:** direct observability, indirect observability, direct control flavors, indirect control flavors — plus per-surface honesty about what's not achievable.

A partial enumeration:

- **Direct LLM call** (OpenAI / Anthropic / Bedrock / Vertex / vLLM …) — direct observability and direct control both high (the bytes cross us). Indirect mechanisms typically N/A at this surface.
- **Customer-orchestrated agent loop** (LangChain / CrewAI / customer code) — same shape as Direct LLM: every call goes out through us; direct on both axes, indirect typically not separately present.
- **Vendor-managed runtime submission** (OpenAI Responses, Anthropic Claude Managed Agents, AgentCore, Foundry, Agent Engine) — direct observability medium (we see params + final response); indirect observability *opening up* (Cowork OTel export, AgentCore tracing); direct control flavors limited (block, modify-params); indirect control flavors come via vendor APIs (cancel-session, freeze, configure-policy).
- **Vendor event stream** (Cowork OTel, AgentCore tracing, Foundry telemetry) — indirect observability only, often high; no control via this surface.
- **Customer-hosted MCP server** — direct observability and direct control both high. Protocol-level surface where the customer reclaims direct mechanisms inside an otherwise indirect-only runtime.
- **A2A traffic on our wire** — direct on both axes, high. Same reclaim pattern.
- **Vendor-internal MCP / A2A** (the agent calls a tool we never see) — neither mechanism available. The honest answer.

The full per-surface matrix — every product, four scores each, honesty surfaced explicitly — lives in [the Indirect landscape doc](indirect-landscape.md).

### Per-surface honesty is part of the product

For every surface in the customer's stack, the platform surfaces to the customer: *here's what we observe, here's the control flavors admissible, here's what the vendor doesn't surrender*. That honesty is structural, not a footnote. Universal routers translate best-effort and don't surface what was lost. Cloud Indirect runtimes hand customers dashboards without naming what's vendor-retained. **Mission control is the platform that names the limits of every surface alongside its capabilities.**

### Delegated control — the unifier across phases

The gateway exercises control *on the customer's behalf*. The customer can delegate as much or as little as they choose. Same primitive (*control at a surface*) gets exercised under very different delegation regimes:

| Action | Whose decision is it | Delegation level |
|---|---|---|
| Customer specifies Model + Provider exactly | Customer's | None — gateway is a pure dispatcher |
| Customer specifies Model; we pick a healthy Deployment | Shared | Low |
| Customer specifies fallback chain; we follow it when primary degrades | Shared | Medium |
| Customer policy: *"auto-route to cheapest Model meeting quality bar X"* | Mostly ours | High |
| Customer-trained fine-tune; we auto-route there when it beats base | Mostly ours | Higher |
| Self-hosted Model we run; we route there when it wins | Ours | Highest |
| Net-new Model trained on customer's traffic; we deploy + route to it | Ours | Maximum |

These aren't different *kinds* of product — they're points on a single axis (**how much control the customer has delegated**). The Phase 1 / 2 / 3 progression below is the customer's trust extending across this axis.

**Every Action the gateway takes has a delegation source**, explicit (a policy the customer wrote) or implicit (a default we shipped), recorded in the audit envelope. No silent decisions. **This is what separates us from universal routers** (who exercise control without explicit delegation — best-effort routing, silent translation) **and from cloud Indirect runtimes** (who exercise control *but retain it* — the vendor decides, the customer accepts dashboards).

Mission control is the platform that **exercises control on the customer's behalf**, with every Action delegated by explicit policy, surfaced honestly per-surface, and auditable back to the delegation source.

## Three phases — what mission control delivers, in order

Mission control isn't shipped all at once. The phasing below is the **value narrative** — *what the customer delegates to us, in order, as trust extends*. It's not the build order.

**Build order — what ships when.** Universal translation (the table-stakes bar) plus the Control / Data plane separation (the architectural commitment) plus the observability / control framing (each with direct + indirect mechanisms attached at every available surface) ship on day one, every customer. They're the floor of the product. The translation matrix broadens over time; the *fidelity accounting* is structural from day one. There is no Phase-1-only product that doesn't translate — nobody integrates a governance-only gateway that doesn't speak their existing SDK.

**Value narrative — what control the customer delegates to us, in order.** Each phase is the customer *extending the delegation*. The buyer question at each phase: *"what control am I willing to delegate?"* — a much more concrete sales conversation than *"what features are in this phase?"*

### Phase 1 — Governance: the wedge *(delegation: minimal)*

What the buyer signs the PO for. The customer still owns every Model and routing choice; what they delegate to us is *observation, attribution, and gating within their stated choices*. **Three personas, one control point** — they share nothing day-to-day but all need it:

- **Operational.** The platform engineer / SRE keeping the gateway alive. Success is invisibility — AI flowed without anyone noticing the gateway exists.
- **Governance.** Security / CISO, Compliance, Finance, Legal. Every call traceable, every dollar attributable, every regulated workload demonstrably scoped — *for LLM calls and for tool calls equally.*
- **Observability.** Product, engineering leadership, ML / data engineers, compliance. **One coherent answer across all your vendor traffic and all your tool/MCP traffic** instead of four vendor dashboards stitched together.

The third bullet is sharper than it sounds, and it's why universal translation in the box matters even for the governance pitch. Without it, "governance" means *one vendor's traffic at a time* — install audit middleware on your OpenAI gateway, install another on your Anthropic gateway, reconcile two cost reports. With it, **governance is consolidated across every vendor by construction**, even though the customer still chooses the Model. The unified data plane underneath is what makes the governance promise materially different from a per-vendor proxy.

**Tool-call governance ships with Phase 1, not after.** Per [tool-governance.md](tool-governance.md), tool-call traffic is where authorization-density is highest, where blast radius is largest (tools mutate external state), and where CISO procurement checklists are most active in 2026. The five concept domains apply uniformly across LLM calls and tool calls — same Identity chain, same Workspace memberships, same delegation source recording, same audit envelope, different Middleware composition per surface. Standards alignment (RFC 8693 for delegation, Cedar for policy) is Phase 1 because the customer's IdP already speaks it and procurement requires it. *We don't ship "LLM governance now, tool governance later" — we ship "AI governance, all surfaces, day one."*

**Where the wedge actually bites (mid-2026 field scan).** A scan of ~25 MCP-governing gateways (see [tool-governance.md → Competitive landscape](tool-governance.md#competitive-landscape-mid-2026)) shows the table stakes are already commoditized — tool allow/deny by identity, OAuth, credential brokering, per-call logging, rate limiting. The wedge bites at the **intersection of three things no single competitor combines**: (1) **argument-level policy** — gating on tool-call *arguments* (`create_issue` only in repo X), which only a handful do at all and most do not (they gate tool-name only, or tell you to split one tool into many); (2) a **structurally-unified engine** — the *same* policy/identity/audit/rate-limit machinery governing LLM and tool traffic, which we can prove (the spike's core stays byte-for-byte frozen when tool governance is added) rather than assert as "same dashboard"; (3) **replayable, tamper-evident audit** — which *nobody* in the field ships with a verifiable mechanism, and which is the delegated-control moat (`auditability-and-control.md`). The competitive risk is real only if we sell feature-breadth; sold as that intersection, the wedge is defensible. The standards (RFC 8693, Cedar/CEL) are the on-ramp, not the moat — they get us into the procurement conversation the intersection then wins.

### Phase 2 — Honest translation: the expansion *(delegation: mechanical)*

Customers extend the delegation: *"we still pick the vendor, but make our vendor choices mechanical and honest about their trade-offs."* Translation infrastructure ships on day one (table stakes); *honest* translation as a **buying criterion** — what customers come back to expand wallet share for — is Phase 2.

The pain we're addressing is concrete and customer-encountered today. **Silent quality regressions.** Every team that's tried OpenRouter or LiteLLM in production has the same story: "we routed `gpt-5` calls to `claude-haiku` to save money, tool-call success started dropping, structured output went from JSON-schema to JSON-best-effort, and we couldn't tell why — our dashboards showed nothing." The universal-router category translates lossily and silently; customers find out by getting worse outputs.

Our commitment is **explicit fidelity accounting**:

- One **[Wire Format Registry](targets.md#wire-format)** parses every inbound shape and emits every outbound shape. Not five separate adapters — one registry the framework reads from.
- One **[Model capability matrix](targets.md#model)** describes every Model — tool-call surface, vision, structured output, thinking, context. Every vendor's capability surface becomes comparable *data*, not vibes.
- A **fidelity Policy** at translation time reads the source/target Models' matrices, computes the gap set, surfaces it to the customer's configured stance: `strict-reject`, `accept-with-warning`, `accept-silently-up-to-threshold-X`. Every translation records its gaps in the audit envelope.

This is the same translation surface universal routers ship — same vendor coverage, same one-SDK DX — *plus the structural honesty about what gets lost in cross-Model translation that they don't do.* The customer paid for governance in Phase 1; the reason they expand spend in Phase 2 is that no one else gives them honest cross-Model translation, and silent regressions burn them at OpenRouter / LiteLLM / Portkey.

For the full mechanism, see [Translation in Targets](targets.md#translation).

### Phase 3 — AI Partner: we own the Model layer *(delegation: decision authority)*

Customers extend the delegation again: *"we'll let you decide Model selection on our behalf, under policies we author, with full audit-replay back to the policy that authorized each decision."* The gateway earns the right to **own the Model layer** of the customer's workloads. Routing-among-vendors is the first step — but the destination is bigger: choose existing Models, fine-tune them, train customer-specific ones, run inference ourselves where it's the right call, mix-and-match across all of these. The customer brings the workload + the delegation policy; we bring the Model strategy.

The dominant production failure mode isn't prompt quality (table stakes) — it's **overspec**: enterprises reach for the frontier model "to be safe" and never come back to verify whether something cheaper, faster, or fine-tuned would suffice. Cost ratios are 10–100× between tiers, 50–100× to a workload-specific fine-tune, 100–1000× to a workload-specific small model we host. The gateway is the only thing with the data to know what "good enough" means for each task — and increasingly, the only thing positioned to *produce* the right Model for it.

Phase 3 capabilities, layered:

- **Auto-routing among existing Models.** Task fingerprinting + quality history pick the cheapest Model that meets the workload's bar. Requires honest cross-Model translation from Phase 2; without fidelity accounting, this is a black-box discount.
- **Customer-specific fine-tunes.** Use the customer's observed traffic to produce fine-tuned variants of base Models. Auto-route to the fine-tune when it beats the base on the customer's workload.
- **Self-hosted inference.** For workloads where a smaller Model run on our infrastructure beats every public Provider on cost / latency / data-residency, we host it. Same Pipeline, same governance — just a Deployment whose Provider is *us*.
- **Net-new Models trained on the customer's traffic.** The endpoint of the flywheel. The data the platform has been collecting all along is exactly the substrate to do this; nothing else in the customer's stack is positioned to.
- **Continuous evals against production.** Every Model decision is testable against actual customer-encountered traffic, with the fidelity-accounting machinery making the comparison honest.

**This is what we mean by "AI Partner."** Not *"we proxy to other people's models, but with dashboards"* — *"the Model layer is something we co-own with the customer, optimized continuously against their real workloads."* OpenAI / Anthropic / Bedrock become *components* of the customer's Model layer, not the layer itself.

### Why this order

The phasing is the customer's **delegation extending over time**, not the build order. Translation in the box from day one is what makes Phase 1's governance promise materially different from per-vendor proxies. Phase 2 expands the delegation to *mechanical execution of customer choices* across vendors honestly. Phase 3 extends the delegation to *decisions on the customer's behalf* — and the customer has to have lived under Phase 1 + 2 first to grant that authority.

A buyer signs the PO for Phase 1. Phase 2 expands spend on fidelity that competitors can't match. Phase 3 compounds the data into platform-level moat — and into a Model layer that no individual Provider can replicate, because no individual Provider sees the cross-Model production traffic we do. **You cannot ship Phase 3 from a Phase-1-only product** — there's nothing for the flywheel to consume, no honest substrate to route / fine-tune / train on, and no trust path the customer has walked through to delegate decision authority.
