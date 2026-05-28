# MCP layer — gateways, registries, proxies, aggregators

← [Back to competition index](README.md) · Related: [LLM gateway](llm-gateway.md) · [Identity & authorization](identity-authz.md) · [Indirect landscape](../abstractions-v3/indirect-landscape.md)

The newest and most-rapidly-evolving category. ~17 vendors tracked in [Hey It Works Q1 2026 survey](https://www.heyitworks.tech/blog/mcp-aggregation-gateway-proxy-tools-q1-2026). The category framing — *"the proxy is the control point for agent-to-tool traffic, the way an API gateway became the control point for REST"* ([Gravitee](https://www.gravitee.io/blog/mcp-proxy-unified-governance-for-agents-tools)).

## What defines this category

A product sits in the **MCP layer** if it sits between MCP clients (agents, IDEs, AI applications) and MCP servers, governing tool discovery, tool execution, authentication, and observability without changes to either side. The category is unsettled — many entries also do agent runtime, registry, or security work — but the gateway / aggregation / governance shape is the throughline.

The MCP 2026 roadmap (David Soria Parra, March 2026) names *gateway and proxy patterns* as one of four enterprise-readiness priorities — currently undefined in the spec, creating architectural uncertainty that every product in this category is filling differently.

## Notable vendors

### Stacklok ToolHive — *most architecturally aligned with our v3 framing*

[`stacklok/toolhive`](https://github.com/stacklok/toolhive), [docs](https://docs.stacklok.com/toolhive/). Open-source MCP platform with explicit OBO ("on behalf of") semantics: tokens carry `sub` (Principal) and `act` (Actor) — direct RFC 8693 implementation. **Cedar** (AWS's policy language) is used to define access rules. **SPIFFE / mTLS workload identity on the roadmap** ([`spiffee-authserver` exploration](https://github.com/stacklok/toolhive/issues/5194)).

Architecture: 4 components — Gateway (policy enforcement + identity propagation), Registry Server (curated catalog + provenance verification), Runtime (container-isolated MCP server deployment, Kubernetes operator), Portal (admin UI). Per-tool rate limiting, claim-based authorization, threaded chat.

**Why it's the sharpest reference.** ToolHive is implementing *exactly* the Principal+Actor commitment our `auth.md` describes — same standards (RFC 8693), same architectural separation between authentication (who) and authorization (what they can do), same idea of policy as a customer artifact. They've made the bet that **Cedar is the right policy language for agent authorization.** Worth following closely; possibly worth reusing the policy-language layer rather than inventing our own.

### IBM ContextForge

Open-source MCP gateway from IBM. Enterprise-focused (audit trails, OIDC integration, multi-tenant). Heavier on operations, lighter on identity-model sophistication than ToolHive.

### Lunar MCPX

[Lunar.dev](https://lunar.dev). The only platform in the survey with **DLP built into the gateway** (data-loss prevention in-flight on MCP traffic). Positioning is security-first MCP governance.

### MintMCP

SOC 2 Type II audited; pre-formatted audit logs designed for compliance. Positioning is *"the MCP gateway your CISO will sign off on."*

### Kong (MCP module)

[Kong AI Gateway → Agent Gateway](https://konghq.com/blog/product-releases/kong-ai-gateway-3-14) added MCP server support and A2A in v3.14 (April 2026). Comes from the API-gateway side — Kong's strength is operational maturity (rate limiting, observability, policy plugins) lifted onto MCP traffic. Weakness: not architecturally agent-native, the MCP support is grafted onto a request-shaped runtime.

### Cloudflare MCP Server Portals

Cloudflare's MCP gateway, integrated with Workers + Workers AI + AI Gateway. Strong on edge networking; minimal identity model so far.

### Microsoft MCP Gateway

Azure-native, integrates with [Azure API Management](https://learn.microsoft.com/en-us/azure/foundry/agents/how-to/tools/governance) for MCP traffic, **Entra Agent ID** for workload identity. Microsoft is leveraging Entra heavily — agent identity as a first-class IAM primitive — positioning the MCP gateway as one more thing Entra governs. Strongest enterprise-IAM integration story.

### IBM agentgateway (Linux Foundation)

[`agentgateway`](https://agentgateway.dev) — donated to Linux Foundation, v1.0. The "neutral" entry; backed by IBM but governed in CNCF-style. Strong multi-tenancy story. Becoming the open de-facto reference implementation.

### Bifrost (Maxim AI)

[`maxim-saas/bifrost`](https://github.com/maxim-saas/bifrost). The reference for agent-loop-on-the-gateway pattern (intercepts LLM `tool_calls`, runs the agent loop server-side, calls MCP). Different shape from us — we explicitly punt the agent loop. Worth understanding because their namespacing + three-gate filtering + credential-store abstraction patterns are what the MCP-gateway PR proposal references.

### Portkey (MCP support)

Portkey AI Gateway added MCP support in 2026. Their differentiator across all categories is *production safety* (guardrails, PII redaction, jailbreak detection). MCP support is one surface among many.

### MCP Manager

[`mcpmanager.ai`](https://mcpmanager.ai). Self-described as the comprehensive MCP gateway + management platform. Targeting CISO-led adoption; the "all-in-one" positioning.

### Obot

[`obot.ai`](https://obot.ai). MCP-native gateway with focus on developer experience. Honest [13-gateway comparison post](https://obot.ai/blog/the-13-best-mcp-gateways-for-enterprise-teams/) — recommended baseline read.

### MetaMCP, MCProxy, MCPJungle, Supergateway, Unla, mcp-proxy, MCP Mesh, MCP-Gateway (aiguicai)

Open-source projects ranging from hobby to lightly-maintained. Together they form the long tail of the category. None has Series-A or visible enterprise wins as of Q1 2026 but the category breadth is the signal: *every infrastructure-engineering subculture is building their own MCP gateway right now.*

### Amazon Bedrock AgentCore Gateway

The MCP-aware gateway inside AgentCore. Not standalone — bundled with the AgentCore agent runtime. Strong identity model (AgentCore Identity), integrates with Cognito / IAM Identity Center. The vendor-managed take on MCP gateway.

### Apigee MCP support

Google Cloud's Apigee added MCP server auto-generation from existing API specs in 2026 — *"convert your existing REST API into an MCP server."* Different positioning: not "govern MCP servers," but "make your APIs visible to agents as MCP." Sibling category.

### Gravitee Agent Gateway

[gravitee.io](https://gravitee.io). Added AI-gateway features late 2025, recognized in Gartner Market Guide for AI Gateways. Strong on the *"existing APIs as MCP tools"* angle. Unified policies across API + AI traffic. MCP analytics + enterprise MCP Resource Server in v4.11.

### TrueFoundry MCP Gateway

TrueFoundry's MCP module on top of their LLM gateway. Strong observability + cost story carried over from LLM side.

## Where nanogateway sits relative to this category

The MCP-layer category as it stands today is fragmented along three vectors:

1. **Identity model sophistication.** *ToolHive* (RFC 8693 + Cedar + roadmap to SPIFFE) is the leader on rigor. Most others have OAuth + per-request gateway-level identity, no Principal/Actor split, no workload-identity story. *Entra Agent ID* (Microsoft) is the strongest enterprise-IAM integration but ties you to Entra.
2. **Scope of governance.** *Lunar MCPX* (DLP), *MintMCP* (compliance audit), *Kong / Gravitee* (rate limit + policy), *ToolHive* (Cedar policy), *AgentCore* (identity + runtime + everything). No vendor yet holds the *delegated-control-with-audit-replay* framing the way our v3 docs commit to it.
3. **Stance on the agent loop.** *Bifrost* runs the agent loop server-side (becomes an agent platform). Most others, including ToolHive and us, deliberately don't (stay a gateway). The line matters strategically.

The opening for nanogateway: **none of the MCP-layer vendors hold the full v3 framing** — observability + control as two independent axes per surface, direct + indirect mechanisms, delegated control with audit-replay to the customer policy that authorized each decision. ToolHive is the closest on identity/authz; the others are stronger on operational features (rate limit, DLP, observability) but narrower on the architectural commitment.

The gravitational risk: this category will get crowded fast, and the API gateways (Kong, Apigee, Cloudflare, Gravitee, Microsoft) are pulling MCP into their existing runtimes from above. Time-to-market matters.

## Sources

- [Hey It Works — MCP Aggregation/Gateway/Proxy Tools Q1 2026](https://www.heyitworks.tech/blog/mcp-aggregation-gateway-proxy-tools-q1-2026)
- [Obot — 13 Best MCP Gateways for Enterprise Teams 2026](https://obot.ai/blog/the-13-best-mcp-gateways-for-enterprise-teams/)
- [Composio — 10 Best MCP Gateways for Developers 2026](https://composio.dev/content/best-mcp-gateway-for-developers)
- [Gravitee — MCP Proxy: How It Works and Why Architects Need One](https://www.gravitee.io/blog/mcp-proxy-unified-governance-for-agents-tools)
- [CSO Online — What CISOs need to know about new tools for securing MCP servers](https://www.csoonline.com/article/4087656/what-cisos-need-to-know-about-new-tools-for-securing-mcp-servers.html)
- [TrueFoundry — Best MCP Security Tools 2026](https://www.truefoundry.com/blog/best-mcp-security-tools)
