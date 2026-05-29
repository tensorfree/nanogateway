# LLM gateway — universal routers and AI-call gateways

← [Back to competition index](README.md) · Related: [API gateway](api-gateway.md) · [MCP layer](mcp-layer.md) · [Observability](observability.md)

The category we're currently positioned against most directly. **Universal routers** (OpenRouter, LiteLLM) and **production gateways** (Portkey, TrueFoundry, Helicone, Kong AI) — both are *"one SDK in, N vendors out"* with varying depth on governance, observability, and translation honesty.

## What defines this category

A product sits in the LLM-gateway category if it accepts LLM API calls (typically OpenAI Chat Completions or vendor-native shapes), routes them to one of several vendor backends, and surfaces some combination of: cost tracking, observability, fallback, caching, rate limiting, and PII redaction.

The category's standard differentiation framing — from [TrueFoundry's competitive guide](https://www.truefoundry.com/blog/a-definitive-guide-to-ai-gateways-in-2026-competitive-landscape-comparison):
- *Universal routers* — focus on vendor coverage + translation. *(LiteLLM, OpenRouter.)*
- *Production gateways* — focus on guardrails + observability + governance. *(Portkey, TrueFoundry, Kong AI.)*
- *Observability-first* — focus on tracing + cost attribution, gateway is the proxy hook. *(Helicone.)*

## Notable vendors

### OpenRouter

[openrouter.ai](https://openrouter.ai). The reference "universal API" — one OpenAI-compatible endpoint, ~50+ vendors behind it, automatic failover, unified billing. **The dominant comparison point in the LLM-gateway market.** Strengths: vendor coverage, simplicity, fast onboarding. Weaknesses: **translation is best-effort and silent** (no fidelity accounting, no surfaced gap set), no enterprise auth/policy story, control is implicit (they decide what's "best", customer accepts).

The pain point our [Targets → Translation](../abstractions-v3/targets.md#translation) section directly addresses: every team that's tried OpenRouter in production has the *"we routed `gpt-5` to `claude-haiku` to save money and tool-call success started dropping silently"* story.

### LiteLLM

[litellm.ai](https://litellm.ai). Open-source universal router. ~100+ models, OpenAI-compatible API, self-hostable. **The community-led alternative to OpenRouter.** Same shape, more enterprise features (cost tracking, basic ACLs, OpenAI-format proxy). Same fundamental weakness: translation is best-effort, silent quality regressions. Performance issues at scale ([TrueFoundry comparison](https://www.truefoundry.com/blog/litellm-alternatives) — LiteLLM struggles past moderate RPS).

### Portkey

[portkey.ai](https://portkey.ai). **Production-safety-first LLM gateway.** Guardrails, PII redaction, jailbreak detection, prompt versioning, audit trails. Open-sourced their gateway (Apache 2.0) in March 2026 — strong adoption tailwind. Closest competitor to nanogateway on the "production governance" framing. Differentiation gaps: no explicit delegated-control framing, no audit-replay-to-policy-source, no per-surface honesty narrative.

### TrueFoundry

[truefoundry.com](https://truefoundry.com). **Enterprise-orchestration LLM gateway** — ~3-4ms latency, 350+ RPS on 1 vCPU, strong on cost attribution + fine-grained access control. Closest competitor on operational maturity. Heavier on platform features (deployment, fine-tuning UX) than identity rigor.

### Helicone

[helicone.ai](https://helicone.ai). **Observability-first** — change one base URL, get traces. Simplest install in the category. **In maintenance mode since March 2026** (founders joined Mintlify) — not recommended for greenfield 2026 deployments. Worth tracking because their pattern (gateway-as-observability-hook) is influential.

### Kong AI Gateway

[Kong AI Gateway](https://konghq.com/products/kong-ai-gateway). The traditional API gateway leader extending into AI. **Strongest operational maturity in the category** (rate limit, observability, plugin ecosystem) but architecturally request-shaped — agent-loop / sessioned-traffic / vendor-managed surfaces are bolted on, not native. Konnect platform (Kong's SaaS) bundles AI gateway with API gateway.

### Databricks Unity AI Gateway

Part of Databricks Unity Catalog. Bundles model serving, agent governance, and MCP under a unified policy + observability layer. **Heavy bet from inside a data-platform incumbent.** Strong story for Databricks-resident customers; less applicable to companies who aren't all-in on Databricks.

### Cloudflare AI Gateway

[Cloudflare AI Gateway](https://www.cloudflare.com/products/ai-gateway/). Managed AI gateway at the edge, integrated with Workers + Workers AI. **Unified billing** introduced 2026 — pay for OpenAI / Anthropic / Google through one Cloudflare invoice. Lightweight on governance; the differentiator is edge latency + bundled billing.

### Apigee (Google Cloud)

[Apigee](https://cloud.google.com/apigee). Google Cloud's API management platform. Added LLM governance via [Model Armor](https://cloud.google.com/security-command-center/docs/model-armor-overview) (prompt validation, output filtering) and token-based policies. Strong on analytics + monetization; less agent-native than Kong AI.

### Tyk AI Studio

[Tyk AI Studio](https://tyk.io/ai-management/). Multi-model routing, cost metering, MCP support. Separate product from Tyk Gateway. Newer entry, smaller deployments than Kong / Apigee.

### Gravitee

[gravitee.io](https://gravitee.io). AI gateway features added late 2025, [Gartner Market Guide for AI Gateways](https://www.gartner.com/document/4938731) recognition. Strongest on the *"existing APIs as MCP tools"* angle. Unified policies across API + AI traffic.

### TokenMix

[tokenmix.ai](https://tokenmix.ai). Newer entrant focused on AI API gateway routing + fallbacks + cost control. Currently smaller deployments.

### Open-source: APISIX AI Gateway, agentgateway.dev (Solo.io)

Apache APISIX added AI gateway features. Solo.io's `agentgateway` is the Linux Foundation reference implementation. These are the open-source baseline the commercial vendors are differentiating against.

## Where nanogateway sits relative to this category

We've been positioning nanogateway against this category most explicitly throughout the v3 docs. The differentiators that survive scrutiny:

1. **Honest translation** ([Targets → Translation](../abstractions-v3/targets.md#translation)) — explicit fidelity-gap accounting against Model capability matrices. OpenRouter / LiteLLM / Portkey all translate best-effort and don't surface what's lost. The *fidelity verdict* (`proceed` / `proceed-with-degradation` / `reject-and-fall-back`) and the audit-recorded gap set are our claim.
2. **Delegated control + per-Action delegation source** ([Behavior → Action](../abstractions-v3/behavior.md#action)) — every Action records which customer Policy authorized it, when authored, by whom. Universal routers exercise control without explicit delegation (silent best-effort routing). Cloud managed runtimes exercise control but retain it. No LLM-gateway in the survey has this audit-replay structure.
3. **Two-chain identity audit** ([Auth → Identity](../abstractions-v3/auth.md#identity)) — Authorship (static, traces to human gate) + Delegation (dynamic, Actor-on-behalf-of-Principal). Most LLM gateways have one notion of identity (the API key / user) and don't distinguish agent vs. principal in their audit.
4. **The mission-control framing** ([Product](../abstractions-v3/product.md)) — Observability and Control as two independent concepts with direct + indirect mechanism dimensions, attached per surface. LLM-gateway vendors are positioned as *"a better LLM proxy"*; we're positioned as *"the control plane for the customer's AI stack across every surface."*
5. **Customer-facing config validation** (spike FINDING F31) — the customer writes a **scenario suite** (`{request} → expected decision`) and runs it on every config change, server-less, *before* shipping. Because producing an Action is separate from executing it, the gateway's decision is a value you assert — the gateway's `opa test`. Two layers over one scenario file: *internal* (assert the decision, no socket) and *external* (serve through a recording forwarder; assert the response + the upstream dialed, no network); a hot reload is just re-running the suite against the new config. **No competitor ships this**: Envoy's `router_check` tests *routes* only; OPA/Cedar test *policy decisions* only; KrakenD has integration specs. None validates the *whole gateway decision* (routing + governance) on config change. This is a direct consequence of the Action-vs-execution architecture — a competitor can't bolt it on without the same split. **Must ship.**

The risk: most LLM-gateway vendors are *adding* MCP, governance, and observability faster than we are shipping them. Portkey is the closest competitive threat — if they extend their open-source gateway with audit-replay + per-surface honesty before we ship Phase 1, the differentiation argument weakens.

The opening: **the architectural commitments in [properties.md](../abstractions-v3/properties.md)** — change locality, feature orthogonality, additivity, customer-authored scenarios — are properties of *the codebase*, not features. No competitor in the survey can claim them without an architectural rewrite. That's defensible long-term *if* we actually build the v3 architecture (see [discussion on the MCP proposal gap](../abstractions-v3/properties.md#cleanroom-core-port-behind-it--not-ship-of-theseus)).

## Sources

- [TrueFoundry — Definitive Guide to AI Gateways 2026](https://www.truefoundry.com/blog/a-definitive-guide-to-ai-gateways-in-2026-competitive-landscape-comparison)
- [TrueFoundry — Best LLM Gateways 2026](https://www.truefoundry.com/blog/best-llm-gateways)
- [Eden AI — LiteLLM Alternatives 2026](https://www.edenai.co/post/best-alternatives-to-litellm)
- [Portkey — Buyers Guide: Leading LLM Gateway Platforms](https://portkey.ai/buyers-guide/leading-llm-gateway-platforms)
- [Future AGI — OpenRouter Alternatives 2026](https://futureagi.com/blog/openrouter-alternatives-2026/)
- [Braintrust — 6 Best LLM Gateways 2026](https://www.braintrust.dev/articles/best-llm-gateways-2026)
