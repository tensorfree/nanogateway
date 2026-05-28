# Tool-call governance — equally important, differently shaped

← [Back to README](README.md) · Related: [Product](product.md) · [Auth](auth.md) · [Properties](properties.md) · [Indirect landscape](indirect-landscape.md) · [Competition: MCP layer](../competition/mcp-layer.md) · [Competition: Identity & authz](../competition/identity-authz.md)

The v3 doc set leans on LLM-call examples throughout — capability matrices, Wire Format conversion, cross-Model translation, per-call cost attribution. That weighting is correct for *cost* (LLM inference is the dollar-heavy component, and the architectural challenge is genuine). **It's misleading for *governance*.** For the questions a CISO actually asks — *who can do what, on whose behalf, with what audit trail* — **tool-call traffic is at least as important as LLM-call traffic, and often more so.**

This doc is the strategic positioning consequence: how the gateway thinks about *tool-call governance as a first-class concern*, and how that lands in the choice between adopting standards (RFC 8693 + Cedar + SPIFFE) and differentiating on architectural commitments (delegated-control + per-Action delegation-source + audit-replay).

## Why tool-call governance is equal-or-greater priority

Three structural reasons:

**1. Density of authorization moments.** An LLM call is one authorization moment per request (Identity ✓, Workspace ✓, Model ✓, dispatch). An agent making 200 tool calls per session is 200 authorization moments — each with its own arguments, target resource, side effects on external systems. Per-call audit volume is 100-1000× higher for tool-heavy agent workloads than for pure LLM workloads. The per-call cost of *not* authorizing each one is also 100-1000× higher: the LLM call leaks tokens into a response; the tool call rewrites a database row.

**2. Severity of failure modes.** An over-permissioned LLM call leaks data into a response (bad). An over-permissioned tool call **writes** data, **deletes** records, **sends** messages, **modifies** external systems (worse). Every public agent incident in 2025-26 — [Meta Sev-1](https://www.kiteworks.com/cybersecurity-risk-management/meta-rogue-ai-agent-data-exposure-governance/), [PocketOS](https://thenewstack.io/ai-agents-credential-crisis/), [Vercel breach](https://www.darkreading.com/cloud-security/microsoft-salesforce-patch-ai-agent-data-leak-flaws), Microsoft / Salesforce AI-agent patches — was a *tool-call* failure, not an LLM-call failure. The CISO pain (78% of 2025-26 breach analyses, agent over-permissioned) is concentrated here.

**3. Multi-system blast radius.** An LLM call hits one upstream provider. A tool call is one of dozens of upstream MCP servers, each with its own data, its own authority, its own compromise vector. Tool-call governance is also *cross-system* governance — the customer's authorization model spans GitHub MCP + Slack MCP + filesystem MCP + internal-tools MCP, reasoned about uniformly only at the gateway.

The reframe for the doc set: **cost optimization is an LLM-shaped problem; governance is a tool-shaped problem.** The gateway has to do both, with the architectural understanding that *tool-call traffic is the governance-priority surface*, not LLM-call traffic.

This doesn't demote LLM cost work — translation honesty, capability matrices, auto-routing all remain Phase 2 / Phase 3 priorities for the AI Partner story. It elevates tool-call governance from *"the MCP RFC, when we get to it"* to *"a first-class architectural priority equal to LLM dispatch."*

## What this implies for positioning

The strategic question — *adopt standards, or differentiate on architectural framing* — looks different through this lens. If governance is the priority axis and tool-call governance is its highest-density form, then **the standards adopted on the tool/MCP side determine procurement traction more than anything on the LLM side does.** A CISO doesn't care which Wire Format the LLM call uses; they care whether the tool-call gateway speaks RFC 8693, Cedar, SPIFFE.

Three options, in increasing strategic ambition:

### Option A — adopt the standards (ToolHive-aligned)

- **RFC 8693 OAuth 2.0 Token Exchange** for delegation chain wire format (Principal+Actor, strict downscoping).
- **Cedar** as the policy language customers author authorization policies in.
- **SPIFFE** workload identity on the roadmap for cryptographic agent identity.

**Cost:** RFC 8693 ~1-2 engineer-months, Cedar ~1-2 engineer-months (Apache 2.0 crate exists), SPIFFE 3-6 engineer-months (Phase 2-deferrable).

**Buys:** procurement checkboxes (IdP interop: Okta, WorkOS, Entra, Auth0 all speak RFC 8693 OBO), portable policies (Cedar policies work in AWS Verified Permissions), formal verification properties on policy decisions.

**Risk:** commoditization — *"another good MCP gateway."* If ToolHive ships the same stack with similar features, the differentiation argument becomes feature-breadth, not architecture. We compete on quality of implementation; customers can switch.

### Option B — differentiate on architectural commitments

- **Delegated-control with per-Action delegation-source recording** — every Action records *which customer Policy authorized it*, when authored, by whom.
- **Audit-replay back to the policy that authorized each decision** — *"this call fired because Policy P (authored 2026-03-12) said: prefer cheapest Model meeting quality bar Q."*
- **Five concept domains organized by bounded context**, not by wire protocol.
- **Per-call Pipeline composition** + **MVCC-style hot reload** + **scenarios-are-tests-are-scenarios simulator**.

**Cost:** this is what the v3 docs commit to. The work is shipping the commitments, not designing them.

**Buys:** moat. No competitor in the survey holds the per-Action delegation-source framing. The architectural properties (change locality, orthogonality, additivity) compound over time.

**Risk:** customers don't speak our vocabulary. CISO procurement checklist asks RFC 8693; we say *"we have something better, let me explain delegated control."* That's a procurement-killing answer. They wanted a checkbox; we gave a lecture.

### Option C — both-and (the recommended path)

Adopt the standards as the wire-level substrate. Build the architectural commitments on top.

- **RFC 8693**: Phase 1. The wire format for the Principal+Actor split already in [`auth.md` commitment #1](auth.md#delegation-chain--the-dynamic-side-of-identity).
- **Cedar (or Cedar-shape DSL)**: Phase 1, possibly Phase 2 if engineering is bandwidth-constrained. Customer-facing policy language.
- **SPIFFE**: Phase 2+. Admit architecturally (the credential layer pluggable enough to accept SVIDs); don't ship integration until a customer asks.
- **Delegated-control + per-Action delegation-source + audit-replay**: designed in from day one (already in v3 docs; the work is shipping it).
- **The v3 architectural properties** (per-call composition, bounded contexts, scenarios-as-tests, hot reload via MVCC) — non-negotiable commitments that distinguish us from *"another standards-compliant MCP gateway."*

**Positioning sentence** — *"The only platform that does delegated-control with per-Action audit replay — on top of the standards your CISO already knows. RFC 8693 for delegation, Cedar for policies. We're not asking you to learn a new identity stack; we're asking you to use the one the industry is converging on, with architectural commitments no one else makes."*

Standards are the on-ramp; architectural commitments are the moat. Standards adoption is the *first sentence* in the sales conversation; the architectural framing is the *second.*

## Why Option C is right specifically when tool-call governance is the priority

The standards-adoption answer matters more on the tool/MCP side than on the LLM side because:

- **CISO procurement checklists are tool-call-shaped.** *"Does your gateway speak RFC 8693 for agent OBO?"* is a tool-side question. The LLM-side analog (*"do you support Bearer + per-key + IdP claims?"*) is already table stakes; nobody asks anymore. The active procurement-blocking questions are concentrated on the tool side.
- **The standards ecosystem on the tool side is younger and more contested.** Cedar vs. Rego, SPIFFE vs. proprietary IAM, RFC 8693 vs. custom token shapes — these are *live* debates in 2026. Picking the right substrate matters more here than it did on the LLM side (where OAuth-based auth has been settled for a decade).
- **Tool-call differentiation requires architectural commitments customers can audit.** *"Every tool call records its delegation source"* is checkable per call, replayable on demand. *"We optimize tokens better than OpenRouter"* is harder to demonstrate and easier for competitors to claim.

If we pick Option A (standards only), we win procurement deals but lose the long-term moat. If we pick Option B (differentiate only), we lose procurement to ToolHive on the standards checklist before our framing can land. **Option C is the only path that wins both motions — and it's the path the v3 docs already commit to, structurally.** What we're choosing here is *positioning* on top of those commitments, not architecture itself.

## Phase 1 deliverables (concrete)

What must ship in Phase 1 to make Option C real:

1. **`authorization.md` doc** committing to:
    - RFC 8693 as the delegation wire format.
    - Cedar-compatible policy language for customer-authored Policies.
    - Per-Action delegation-source recording as a structural commitment.
    - Capability attenuation (RFC 8693 downscoping) as a monotonic-narrowing property along the chain.
    - The per-action authorization decision shape: `(Identity chain, Action, Target, Args) → Verdict`.

2. **Domain types in `nanogateway-core`** that admit the standards:
    - `Identity` carries RFC 8693-shaped Principal+Actor.
    - `Action` records `DelegationSource` (which customer Policy authorized it, when, by whom).
    - `AuthorizationDecision` is a typed shape consumed by audit + simulator.

3. **A Cedar (or Cedar-shape) policy evaluator** in the Behavior runtime, attached as a Middleware at the authorization Stage. Customer-authored Cedar policies (or our Cedar-shaped DSL compiled to Cedar) drive the per-action authorization decision.

4. **MCP support shipped as Layers in the v3 architecture**, not as a parallel runtime. The same Pipeline, the same `ActionContext`, the same RFC 8693 + Cedar substrate that handles LLM authorization handles tool-call authorization. *Rate-limit Middleware reads `Target::McpTool` directly; no `mcp-rate-limit` Middleware exists.*

5. **Scenarios that exercise tool-call governance specifically.** YAML fixtures asserting *"when contractor Alice calls `github::list_issues`, the call is allowed via Policy P, audit records both chains + delegation source."* Per [properties.md → simulation](properties.md#simulation--scenarios-are-tests-tests-are-scenarios).

## What this changes elsewhere in the doc set

- **[`product.md`](product.md)** — the three-bars framing should call tool-call governance as a Phase-1 priority axis equal to LLM governance, not as something that arrives via MCP support in Phase 2.
- **[`auth.md`](auth.md)** — already has the Principal+Actor commitment; the *authorization* layer on top of it needs the new `authorization.md` doc. The current doc is authentication-heavy; the gap is named explicitly throughout this session's notes.
- **[`targets.md`](targets.md)** — Wire Format kinds already include `Tool-call` as a first-class kind; the doc weighting is fine, the *implementation priority* is what shifts.
- **[`behavior.md`](behavior.md)** — the per-action authorization Stage needs to exist explicitly (currently absorbed into the pre-dispatch policy Stage); worth naming separately.
- **[`properties.md`](properties.md)** — already commits to the architectural properties; this doc gives those properties their positioning consequence.

## The honest risk

The decision-tree, restated:

- **If the team will actually build v3:** Option C lands and we win. Standards + architectural commitments + credible Phase 1.
- **If the team won't actually build v3:** Option C collapses to Option A. We adopt standards (good), the architectural commitments don't ship (bad), the moat evaporates. We become *"another good standards-compliant MCP gateway"* — likely a worse one than ToolHive, because they're 12 months ahead on the standards integration.

The strategic choice between A, B, and C is genuinely the choice between *"trust the team will build v3"* and *"the team won't."* The MCP RFC under review is the first test of which world we're in. If it ships as a parallel runtime (current proposal), Option C is already off the table — the architectural commitments aren't compatible with parallel-runtime MCP support. If it ships as Layers in the unified Pipeline reading the same `ActionContext`, Option C is the path forward.

**Worth deciding which world we're in before locking positioning publicly,** because what we say to customers, candidates, design partners, and the board depends on the answer.

## Thesis

Tool-call governance is the first-class governance surface — equal to or more important than LLM-call governance. The market is converging on RFC 8693 + Cedar + (eventually) SPIFFE as the substrate; ToolHive is the proof point. Our positioning has to acknowledge that substrate (standards = on-ramp) while building architectural commitments customers can't get elsewhere (delegated-control with per-Action audit replay = moat). The architecture step that makes this real is already committed in the v3 docs; what's open is whether the team ships it. If it does, the positioning lands; if it doesn't, we adopt the consolation prize and compete on operations.
