# The AI traffic landscape — what we see, what we control

← [Back to README](README.md) · Related: [Product](product.md) · [Sequencing](sequencing.md) · [Behavior](behavior.md)

This is the research-backed survey of the agent / managed-runtime / SDK / protocol market as of May 2026, organized around the *one axis that matters for us*: **at each surface where the gateway can attach, how much can we see (observability) and how much can we control (control)?**

The prior version of this doc organized the landscape by vendor category (cloud platforms / frontier vendors / SDKs / protocols). That's the analyst's view, not ours. The structurally correct view is per *surface*, because the same product exposes different surfaces with very different observability/control scores, and the gateway's job is to attach at every surface it can.

## The axis: observability and control, each with two mechanisms

Two concepts, *independent of each other*, asked at every surface the gateway can attach to. Each concept has **two mechanism dimensions** — direct (we sit in the path) and indirect (the vendor exports telemetry or exposes an API). The total at a surface is the union of what both mechanisms give us.

**Observability at a surface:**

- **Direct observability** — *we sat in the path; the bytes crossed us.* Customer routes through our gateway URL, we host the MCP server, the A2A traffic flowed across our network. Scored: high (full request + response) / medium / low / none.
- **Indirect observability** — *the vendor pushed us telemetry.* Cowork OTel, AgentCore tracing, Foundry telemetry hooks. Same score range.

**Both can be present at the same surface.** Claude Code routed through our gateway URL + Cowork OTel export = direct + indirect observability, both feeding the same backend.

**Control at a surface — flavors per mechanism:**

- **Direct control** — *we sat in the path; we acted on the bytes.* Flavors: block / reject, modify / augment, replace / re-route, cancel / stop in flight, none.
- **Indirect control** — *the vendor exposed an API we can call.* Flavors: cancel-session, freeze-via-policy, configure-identity ahead-of-time, revoke, configure-guardrails — vendor-shaped variants.

**Both can be present.** We can sit in front of a Responses submission (direct control: modify params) *and* call the cancel-API to stop a run mid-flight (indirect control).

**Observability and control are not OR; they are independent.** A surface can be high-observe + low-control (vendor exports OTel — full view, no intervention). Low-observe + high-control (vendor API exposes cancel-session — we can stop something we can't see inside). High on both (Direct LLM call). Low on both (vendor-internal tool we never see).

### Per-surface honesty — the third commitment

For every surface, the platform surfaces to the customer: *here's what we observe (direct and indirect), here's what we control (direct and indirect), here's what the vendor doesn't surrender.* Universal routers don't do this — they translate best-effort and don't surface what was lost. Cloud vendor-managed runtimes don't do this — they hand you a dashboard without naming what's vendor-retained. Mission control's differentiator is being honest about every surface, including its limits.

## Control on the customer's behalf — delegation

A pre-requisite framing before the surface matrix lands: **the gateway exercises control *on the customer's behalf*, with the scope of delegation made explicit per Action.**

The same primitive (control at a surface) gets exercised under very different delegation regimes:

| Action | Whose decision is it | Delegation level |
|---|---|---|
| Customer's request specifies Model + Provider exactly | Customer's | None — gateway is a pure dispatcher |
| Customer specifies Model; we pick a healthy Deployment | Shared | Low |
| Customer specifies fallback chain; we follow it when primary degrades | Shared | Medium — customer authored, gateway executes |
| Customer policy: "auto-route to cheapest Model meeting quality bar X" | Mostly ours | High |
| Customer-trained fine-tune; we auto-route there when it beats base | Mostly ours | Higher |
| Self-hosted Model we run; we route there when it wins | Ours | Highest |
| Net-new Model trained on customer's traffic; we deploy + route to it | Ours | Maximum |

These aren't different *kinds* of product — they're points on a single axis (**how much control the customer has delegated**). The Phase 1/2/3 progression in [Product](product.md#three-phases--what-mission-control-delivers-in-order) is the customer's trust extending across this axis. Every Action the gateway takes has a delegation source — explicit (a policy the customer wrote) or implicit (a default we shipped) — recorded in the audit envelope. **No silent decisions.**

This is what separates us from universal routers (who exercise control without explicit delegation — best-effort routing, silent translation) and from cloud Indirect runtimes (who exercise control *but retain it* — they decide, the customer accepts).

## The surface matrix

Every surface a customer's AI stack might expose, with **four scores** per surface — direct observability, indirect observability, direct control flavors, indirect control flavors. **`—`** means the mechanism isn't a separate thing at this surface (the surface only has one mechanism on this axis).

| Surface | Direct obs | Indirect obs | Direct control | Indirect control |
|---|---|---|---|---|
| **LLM call** (OpenAI / Anthropic / Bedrock / Vertex / vLLM …) — bytes on wire | **high** | — | block, modify, replace, augment, re-route | — |
| **Customer-orchestrated agent loop** (LangChain / CrewAI customer-side, every call goes back through us) | **high** | — | block, modify, replace, augment | — |
| **OpenAI Responses submission** | medium (params + final) | low–medium (run events vendor emits) | block, modify-params (no mid-run) | cancel via API, configure-policy ahead |
| **Anthropic Claude Managed Agents submission** | medium | low–medium (event stream) | block, modify-params | cancel-session, freeze-session via API |
| **AWS Bedrock AgentCore submission** | medium | **high** (AgentCore tracing GA) | block, modify-params | configure-identity, block-via-policy, configure-guardrails |
| **Microsoft Foundry Agent Service submission** | medium | medium (telemetry hooks) | block, modify-params | configure-identity (Entra Agent ID), guardrail config |
| **Google Agent Engine submission** | medium | medium | block, modify-params | configure-policy |
| **xAI Agent Tools API submission** | medium | low | block | low — weak vendor governance |
| **Vendor event stream** (Cowork OTel, AgentCore tracing, Foundry telemetry) | — | **high** | — | none (read-only stream) |
| **Customer-hosted MCP server** | **high** (we are the server) | — | block, modify, gate, audit | — |
| **A2A traffic on our wire** (we proxy the endpoint) | **high** | — | block, modify, gate | — |
| **Vendor-internal MCP / A2A** (tool the agent uses we never see) | none | none | none | none |
| **Vendor-managed identity surface** (Entra Agent ID, AgentCore Identity) | — | medium (audit logs export) | — | configure-identity, revoke, OBO-passthrough |

**Patterns visible in the matrix:**

1. **Direct + indirect mechanisms compose, they don't substitute.** AgentCore is a strong example: a customer's submission to AgentCore Runtime gives us *direct* observability (params we see) AND *indirect* observability (AgentCore tracing exports), AND *direct* control on params (modify before submission) AND *indirect* control via Identity / Policy APIs. Four scores, all real, all simultaneously contributing. The honest read of AgentCore as a surface is *all four*, not one.

2. **Indirect observability is opening; indirect control is opening slowly, vendor-shaped.** Cowork OTel, AgentCore tracing, Foundry telemetry hooks — indirect observability becoming table stakes. Indirect control APIs (cancel-session, configure-policy) growing but staying narrow: vendors expose specific Actions (cancel, freeze, revoke), not arbitrary mid-run mutation. **No vendor has shipped "intercept and modify mid-run"** because that undoes the value of the managed runtime.

3. **Protocols recover *direct* mechanisms inside otherwise indirect-only surfaces.** Customer-hosted MCP server: direct observability and direct control, both high, even though the surrounding managed-agent run gives us only indirect mechanisms. A2A traffic routed through the gateway: same pattern. **Protocols are how customers reclaim direct mechanisms** from vendor-locked managed agents. This is structurally load-bearing: MCP and A2A aren't just "more surfaces" — they're the *customer's lever to recover direct mechanisms*.

4. **LLM calls and customer-orchestrated agent loops dominate by call volume.** Direct observability + direct control both high. Most actual LLM call volume in 2026 still flows through these. The vendor-managed runtime growth is real, but it doesn't displace LLM-call traffic — both coexist in every meaningful customer.

## Trends — where the market is going

Three trends, each reinforcing the observability-opens / control-locks-down asymmetry:

### Trend 1 — Observability is becoming table stakes for managed agents

- **Anthropic Cowork shipped native OTel export** (April 2026, GA). First major frontier vendor with first-class observability for admins.
- **AgentCore tracing GA** (October 2025) with rich span-level visibility into managed-agent runs.
- **Foundry Agent Service** has telemetry hooks built in.
- **Microsoft Entra Agent ID** (GA April 2026, packaged into Agent 365 at $15/user/month) — agent identity as a first-class observable.
- **5 vendors shipped agent-identity frameworks at RSAC 2026** — Cisco, CrowdStrike, Palo Alto, Microsoft, Cato — explicit response to the CISO observability gap.

CISO pressure is what's driving this: 92% of CISOs lack full visibility into AI identities; 95% doubt they could detect or contain a compromised agent (2026 CISO AI Risk Report). Vendors have to respond, and they're responding with *more telemetry export*.

### Trend 2 — Control stays vendor-owned, deliberately

No vendor has shipped a public API for *"intercept and modify our managed-agent run mid-flight."* Every vendor managed-agent product exposes:
- Submission-time control (params, tools, session start).
- Lifecycle control (cancel, freeze, override-via-policy where exposed).
- Identity / policy configuration (declarative, ahead of time).

None of them admit *mid-run runtime mutation*. That's not an oversight — it's the value prop of the managed runtime. The vendor is selling *"we'll run it correctly so you don't have to."* Surrendering execution authority undoes the value prop.

This is why **the observation/action (observability/control) asymmetry inside Indirect traffic is hardening, not closing.** Build for it.

### Trend 3 — Protocols (MCP, A2A) reclaim control surface

- **MCP** — 78% of enterprise AI teams report at least one MCP-backed agent in production as of Q1 2026 (up from 31% YoY). 97M monthly SDK downloads. Linux Foundation governance. Gartner: 75% of API gateway vendors will have MCP features by end of 2026.
- **A2A** — 150+ orgs supporting; Linux Foundation; v1.0 stable. Most production use within single-vendor stacks (Salesforce + ServiceNow + Google + Workday combos), but the protocol is stable enough to bet on. IBM ACP merged into A2A.

**The strategic point:** when a vendor's managed-agent calls an MCP server, that server can be *customer-controlled*. Full observe + full control recovered at that surface, even though the surrounding managed-agent run is Indirect. Protocols are the customer's lever to take back what vendors don't surrender.

**Implication for the gateway:** MCP and A2A support is not optional. It's how the customer reclaims surface area from vendor-locked managed agents. **MCP support is Phase 1, not later** — 78% production adoption in Q1 2026 means we're already late if we don't speak it on day one.

### Trend 4 — Vendors are shipping Direct→Indirect funnels intentionally

Every major vendor now ships *both* a Direct SDK and an Indirect managed runtime, with the SDK explicitly positioned as a feeder into the runtime:

| Vendor | Direct SDK | Indirect runtime | Funnel narrative |
|---|---|---|---|
| **AWS** | (Multiple — Strands, others) | Bedrock AgentCore (GA Oct 2025) | "Bring any framework, run on our managed runtime" |
| **Microsoft** | Microsoft Agent Framework 1.0 (April 2026) | Foundry Agent Service (GA) | Foundry can host MAF and LangGraph directly |
| **Google** | ADK (Python/TS/Go/Java, Apache 2.0) | Agent Engine / Gemini Enterprise Agent Platform | "Prototype with ADK, ship with Agent Engine" |
| **OpenAI** | Agents SDK (v0.17.1, 26K stars) | Responses API | "SDK talks to Responses behind the scenes" |
| **Anthropic** | Claude Agent SDK | Claude Managed Agents (beta) | "Prototype with the SDK, ship with Managed Agents" |

**The strategic move from every vendor:** capture the runtime, not the SDK. Direct SDK is the on-ramp; Indirect runtime is where the money is.

This pulls the market toward Indirect by gravity. Universal-vendor-neutral SDKs (LangChain, CrewAI) hold ground because their value prop is vendor-neutrality, but most enterprise procurement gravitates toward the cloud they already use.

## Market reality

### Dollar sizing

- **Gartner:** AI agent software spending $206.5B in 2026, $376.3B in 2027, up from $86.4B in 2025. Worldwide AI spending $2.59T in 2026 (+47% YoY).
- 40% of enterprise applications will have task-specific AI agents by end of 2026 (up from <5% in 2025).
- Enterprise AI coding agents: ~$9.8–11B annualized as of April 2026.
- 84% of enterprises plan to increase agent investment in 2026 (LangChain research).

### CISO governance pain — the customer pull

- **92% lack full visibility into AI identities.**
- **86% don't enforce access policies on AI identities.**
- **71% report AI systems have access to ERP/CRM/financial; only 16% govern that access effectively.**
- **95% doubt they could detect or contain a compromised agent.**
- **78% of agents in 2025–26 breach analyses had permission scope broader than needed.**
- **65% of organizations have had at least one cybersecurity incident caused by AI agents in the past year.**
- **85% of enterprises running agent pilots; only 5% reach production** — the governance gap is the bottleneck.

Recent incidents validate the pain concretely: **Meta Sev-1** (rogue internal AI agent posted incorrect technical advice + leaked internal data, March 2026), **PocketOS** (Cursor coding agent wiped production DB + backups in under 10s, April 2026), **Vercel breach** (pivot through compromised third-party AI tool Context.ai, April 21 2026). Microsoft and Salesforce both patched AI-agent data-leak flaws in 2026.

### Where dollar-weighted demand is going

**Both vendor-managed and customer-orchestrated worlds are growing, but the mechanism mix differs:**

- **Vendor-managed runtimes are where strategic budget is going.** Cloud vendors' managed-agent runtimes (AgentCore, Foundry, Agent Engine, Claude Managed Agents, OpenAI Responses) are where CFO-visible AI agent spend lands. Buy-side ROI 1–6 months for managed platforms vs 12–24 months for custom builds. Customer-support agents commonly cut per-ticket cost 40–70%. **What customers buy here is *vendor-retained control* with observability hooks** — the vendor runs it, indirect observability is increasingly good, indirect control is limited to what the vendor's API admits.
- **Customer-orchestrated agent loops still dominate technical sophistication.** 35% of Fortune 500 use LangChain. CrewAI does 2B executions/year. Most teams who care about model choice, cost control, prompt engineering, or data flow build customer-side *because* it gives them direct observability + direct control at the LLM-call surface.
- **The pattern in practice is hybrid:** buy managed orchestration runtime + build proprietary domain agents on top. Both coexist in every meaningful customer. The vendor-managed work needs indirect-mechanism governance; the customer-orchestrated work has direct-mechanism availability.

**What's missing in every customer's stack today:** a platform that *composes observability + control across every surface in their hybrid AI footprint, using every mechanism available, unified*. That's the opening.

### EU AI Act and the residency angle

- EU AI Act fully applicable for high-risk systems **August 2 2026.**
- The Act doesn't explicitly mandate residency, but combined with GDPR Chapter V, Schrems II, DORA Article 28, and the Act's Article 10 + 12, residency becomes practically essential.
- **The specific problem for Indirect agents:** *"Region selection assumes deterministic transfer paths, but AI agents resolve tools, retrieve from corpora, and delegate to sub-agents at inference time across destinations and processors the pre-deployment inventory never named."* Pre-deployment transfer-impact assessments don't catch this. Residency evidence has to live in the runtime trajectory of every execution — exactly what Indirect runtimes hide. This validates the [Data Boundary multi-layer attachment](auth.md#data-boundary): Jurisdictional anchor at Tenant + Processing Boundary enforcement at Workspace.

## Adjacent gateway competitors

Who's coming at this from neighboring positions:

- **Kong AI Gateway** (3.14, April 2026) — added Agent Gateway with A2A support. Most aggressive existing API-gateway vendor pivoting into agent traffic. Same vocabulary as us at the marketing layer, very different architecture underneath.
- **Databricks Unity AI Gateway** — bundles models, agents, and MCPs under unified policy / observability. Big-bet platform play from inside a data-platform incumbent.
- **Portkey** — gateway + observability suite, agent-oriented. Operates on the observability-without-control side.
- **TrueFoundry** — Gartner 2025 AI Gateway Market Guide Representative Vendor with an Agent Gateway module.
- **OpenRouter / LiteLLM** — universal-router category, ships layer-1 + layer-3 translation as a service. Observability without delegated-control framing.
- Open source: Apache APISIX AI Gateway, agentgateway.dev (Solo.io), Helicone.

**What separates us from this competitive set:** the *delegated-control* framing. Every Action the platform takes has an explicit, audit-replayable delegation source — a customer policy that authorized it. Universal routers exercise control on the customer's behalf *without explicit delegation* (best-effort routing, silent translation). Cloud Indirect runtimes exercise control *but retain it* (the vendor decides, the customer accepts dashboards). **Mission control is the platform where the customer *delegates* control, the gateway *exercises* it, and every Action traces back to the delegation source.**

## What this means for nanogateway's roadmap

Both worlds are growing; the right framing is per-surface, mapped onto the [Sequencing](sequencing.md) phases:

- **Phase 1 — govern what the customer's already doing.** Attach at LLM-call + customer-orchestrated agent-loop surfaces (direct mechanisms on both axes, full) and at protocol surfaces the customer hosts (MCP, A2A on our wire — direct mechanisms recovered). Universal translation as table stakes. Per-surface honesty in the audit envelope from day one. This is where Phase 1's "easy wins" live — most of the LLM call volume in 2026 still flows through these surfaces, and existing observability vendors are well-positioned, so ceding it is not an option.
- **Phase 2 — vendor-managed runtime support + honest cross-Model translation.** Add the vendor-managed runtime submissions (Responses, Managed Agents, AgentCore, Foundry, Agent Engine) with direct-mechanism + indirect-mechanism attachment per surface. Ingest vendor OTel exports (Cowork is the first; more coming). Sharpest possible *honesty* per surface about which control flavors each mechanism admits. Most of the governance-gap pain (Meta, PocketOS, Vercel, 92%/95%/65% CISO numbers) lives here — vendor-managed runtimes where indirect observability is improving but control stays vendor-retained.
- **Phase 3 — delegated decisions across the surface set.** Auto-routing, fine-tunes, self-hosted inference, eventually net-new Models. Every decision under explicit customer-delegated policy, audit-replayable to the delegation source.

The structural commitment across all phases: **attach at every available surface, use every mechanism available on each axis (direct + indirect), surface observability and control honestly per surface, and exercise only the control the customer has delegated.** No competitor in the survey above holds that positioning.

## Sources

Selected references; full list in original research artifact.

- AWS: [Bedrock AgentCore GA](https://aws.amazon.com/about-aws/whats-new/2025/10/amazon-bedrock-agentcore-available/), [Pricing](https://aws.amazon.com/bedrock/agentcore/pricing/), [Identity OAuth](https://docs.aws.amazon.com/bedrock-agentcore/latest/devguide/runtime-oauth.html), [GovCloud expansion](https://aws.amazon.com/about-aws/whats-new/2026/05/bedrock-agentcore-launch-aws-govcloud-us/)
- Microsoft: [Foundry Agent Service](https://learn.microsoft.com/en-us/azure/foundry/agents/overview), [Foundry pricing](https://azure.microsoft.com/en-us/pricing/details/foundry-agent-service/), [Entra Agent ID GA](https://www.bighatgroup.com/blog/entra-agent-id-ga-deep-dive/), [Agent Framework 1.0](https://visualstudiomagazine.com/articles/2026/04/06/microsoft-ships-production-ready-agent-framework-1-0-for-net-and-python.aspx)
- Google: [Gemini Enterprise Agent Platform](https://cloud.google.com/products/gemini-enterprise-agent-platform), [ADK](https://adk.dev/)
- OpenAI: [Responses migration](https://developers.openai.com/api/docs/assistants/migration), [Agents SDK April 2026](https://techcrunch.com/2026/04/15/openai-updates-its-agents-sdk-to-help-enterprises-build-safer-more-capable-agents/)
- Anthropic: [Claude Managed Agents](https://platform.claude.com/docs/en/managed-agents/overview), [VentureBeat coverage](https://venturebeat.com/orchestration/anthropics-claude-managed-agents-gives-enterprises-a-new-one-stop-shop-but), [Cowork GA](https://thenewstack.io/anthropic-takes-claude-cowork-out-of-preview-and-straight-into-the-enterprise/)
- Frameworks: [LangChain Series B](https://blog.langchain.com/series-b/), [CrewAI 2026 stats](https://www.getpanto.ai/blog/crewai-platform-statistics)
- Protocols: [MCP launch](https://www.anthropic.com/news/model-context-protocol), [MCP 2026 roadmap](https://toloka.ai/blog/the-future-of-mcp-enterprise-adoption/), [MCP adoption](https://www.digitalapplied.com/blog/mcp-adoption-statistics-2026-model-context-protocol), [A2A Linux Foundation](https://www.linuxfoundation.org/press/a2a-protocol-surpasses-150-organizations-lands-in-major-cloud-platforms-and-sees-enterprise-production-use-in-first-year)
- Market sizing: [Gartner 40% by 2026](https://www.gartner.com/en/newsroom/press-releases/2025-08-26-gartner-predicts-40-percent-of-enterprise-apps-will-feature-task-specific-ai-agents-by-2026-up-from-less-than-5-percent-in-2025), [Gartner $2.5T 2026](https://www.gartner.com/en/newsroom/press-releases/2026-1-15-gartner-says-worldwide-ai-spending-will-total-2-point-5-trillion-dollars-in-2026)
- Governance: [CISO Playbook 2026](https://securityboulevard.com/2026/05/ai-agent-identity-management-a-2026-ciso-playbook/), [Strata Identity Crisis](https://www.strata.io/blog/agentic-identity/the-ai-agent-identity-crisis-new-research-reveals-a-governance-gap/), [CSA Labs governance gap](https://labs.cloudsecurityalliance.org/research/csa-research-note-ai-agent-governance-framework-gap-20260403/)
- Incidents: [Meta Sev-1](https://www.kiteworks.com/cybersecurity-risk-management/meta-rogue-ai-agent-data-exposure-governance/), [Cursor PocketOS](https://thenewstack.io/ai-agents-credential-crisis/), [MS/Salesforce patches](https://www.darkreading.com/cloud-security/microsoft-salesforce-patch-ai-agent-data-leak-flaws)
- EU AI Act: [Lyceum residency](https://lyceum.technology/magazine/eu-data-residency-ai-infrastructure/), [AgentMode residency analysis](https://agentmodeai.com/agentic-ai-data-residency-eu-ai-act/)
