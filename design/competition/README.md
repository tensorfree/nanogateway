# Competitive landscape — who else is in this space

A categorized survey of products adjacent to nanogateway, so we can reference specific vendors from the [v3 design docs](../abstractions-v3/README.md) instead of waving at *"the universal-router category"* or *"observability vendors"* in the abstract.

Organized by **category, not vendor**, because the same vendor often shows up in multiple categories (Portkey is in LLM gateway *and* observability; Kong is in API gateway *and* LLM gateway; AgentCore is in managed runtime *and* MCP). Cross-references in each file note the overlaps.

## Files

- [**MCP layer**](mcp-layer.md) — MCP gateways, registries, proxies, aggregators. The newest and most-rapidly-evolving category. ~17 vendors tracked.
- [**LLM gateway**](llm-gateway.md) — LLM-call gateways and universal routers. The category we're currently positioned against most directly.
- [**API gateway**](api-gateway.md) — Traditional API gateways shipping AI-specific features. The biggest gravitational pull from above.
- [**Observability**](observability.md) — LLM / agent observability platforms. Adjacent — they see traffic, they don't control it.
- [**Security & runtime governance**](security-runtime.md) — AI-agent security platforms (DLP, jailbreak detection, runtime control). Adjacent to control plane, narrower scope.
- [**Identity & authorization**](identity-authz.md) — Workload identity (SPIFFE), agent identity standards (RFC 8693, Cedar, Entra Agent ID), and platforms applying them (ToolHive). The technical substrate for what an `authorization.md` doc commits to.
- [**Managed agent runtimes**](../abstractions-v3/indirect-landscape.md#the-surface-matrix) — Vendor agent runtimes (Bedrock AgentCore, Foundry, Claude Managed Agents, OpenAI Responses, Agent Engine). Already covered in `indirect-landscape.md` — not duplicated here.

## How to use these docs

- **In design discussions.** When someone says *"OpenRouter doesn't do X"*, the LLM-gateway doc has the citation.
- **In strategy conversations.** When the question is *"who's adjacent and what does it mean for our positioning?"* — start from the relevant category file.
- **In hiring conversations.** Candidates who've worked at any of these products have specific shapes of experience that we can map.
- **In sales / GTM.** Customers will ask *"how are you different from Portkey / Kong / Lakera?"* — these files are the answer in shape.

## Conventions

Each category file has:

- **Category framing** — what defines membership in the category, what these products optimize for.
- **Per-vendor entry** — one paragraph: what they are, what they're strong at, what they don't do, where they overlap with us.
- **Where nanogateway sits relative to the category** — the differentiation argument.

Vendors are listed roughly by relevance to nanogateway's positioning, not alphabetically.

## When to update

Update when:
- A vendor ships a material new feature that changes their category placement.
- A new vendor enters one of these categories and crosses a meaningful threshold (Series B, GA launch, or visible enterprise wins).
- A category boundary shifts (e.g., API gateways absorbing LLM-gateway features blurs the line between two of our files).

Don't update for: minor releases, blog posts, marketing claims without evidence of customer wins, vendors who are still pre-Series-A and pre-GA.
