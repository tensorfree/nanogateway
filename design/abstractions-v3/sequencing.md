# Sequencing — what we ship, when

← [Back to README](README.md) · Related: [Product](product.md) · [What's narrow](whats-narrow.md)

This is the **directional** version of what gets built when. It maps the [three phases](product.md#three-phases--what-mission-control-delivers-in-order) from Product to dated deliverables. Timeframes are honest estimates from where we are today, not commitments; concrete dates need to land after a planning conversation. The goal here is to make *"when?"* answerable without saying *"TBD."*

## The two clocks

[Product](product.md#three-phases--what-mission-control-delivers-in-order) distinguishes **build order** from **value narrative**:

- **Build order** — what ships first, second, third. The architecture (Control / Data plane separation), universal translation, the observability/control framing with direct + indirect mechanism attachment — all in the first build wave. Most of the implementation work is concentrated here.
- **Value narrative** — *what control the customer delegates to us, in order.* Phase 1 (governance, minimal delegation) → Phase 2 (honest mechanical translation, mechanical delegation) → Phase 3 (AI Partner, decision-authority delegation). Each phase extends what the customer is willing to delegate; the gateway's capabilities widen to match. **Trust earned in Phase N enables the delegation customers grant in Phase N+1.**

What follows is the build-order view, with the value-narrative phases (and their delegation level) mapped onto it.

## ~0–6 months: foundation (Phase 1 wedge ready)

**What the customer delegates:** observation, audit, attribution, and gating *within their stated Model and Provider choices*. We don't change where their calls go.

**What we ship.** A defensible Phase 1 product that wins on governance + table-stakes translation, with the architecture shaped right for everything to come.

- **Architecture rewrite.** Control plane separated from Data plane. Plugin / Plugin / Capability model enough to support new features without core edits ([whats-narrow.md](whats-narrow.md)).
- **Universal translation, narrow but honest.** OpenAI Chat Completions + Anthropic Messages + Bedrock Converse + GCP GenerateContent as a starting set. Wire Format Registry + Model capability matrices as data. Fidelity-accounting Policy in place even if the matrix is narrow.
- **Auth core.** Tenant + Group + Workspace + Data Boundary + Identity (with delegation + authorship chains). Stewardship can ship slightly later. Spawn-authority gate at Stage −1.
- **Cost & Usage attribution.** Per-call attribution row + at least one default Cost Category. Budgets enforceable at Workspace level.
- **Audit envelope.** Two-chain audit record (delegation + authorship) emitted on every call, queryable.
- **Observability.** Trace + metric emission to a customer-configured destination; basic dashboards.
- **LLM-call and customer-orchestrated agent-loop surfaces** (where direct mechanisms are full on both axes). Vendor-managed runtimes can wait until Phase 2.

**What this is enough for.** A buyer with a governance / compliance / cost-attribution problem signs the PO. Universal-router shoppers (LiteLLM, Portkey, OpenRouter customers) start looking at us because the SDK coverage is real enough to consider.

**What this isn't enough for.** A buyer who needs managed-agent governance, or who's primarily buying for the AI Partner story.

## ~6–12 months: expansion (Phase 2 buying criterion)

**What the customer delegates:** mechanical execution of their vendor choices across vendors, with explicit fidelity accounting when capability surfaces don't align. The customer still picks vendors; they hand us responsibility for *making the choice mechanical and honest*.

**What we ship.** Translation that wins on the *honesty* dimension that universal routers concede.

- **Wider translation matrix.** Tool-call shapes, vision modalities, thinking/reasoning surfaces, structured-output guarantees all modeled per Model. Coverage broadens to vLLM, SGLang, xAI, additional Azure / Vertex configurations, the long tail.
- **Cross-Model translation with explicit fidelity-gap surfacing.** Customer policies for `strict-reject` / `accept-with-warning` / `accept-silently-up-to-threshold-X`. Every translation in the audit envelope with gap set.
- **Stewardship.** Bob-leaves problem solved (orphan detection + per-Tenant reassignment policy).
- **Indirect traffic — agent-API governance.** Anthropic Managed Agents, OpenAI Threads/Runs. Observability-on-event-stream + action-on-agent-API submissions, the two-governance-surfaces pattern in production.
- **Cross-flavor relationships.** Compliance ↔ Data Boundary and similar enforcement, framework-shipped for reserved kinds.
- **Multi-Tenant Pipeline variation.** Per-Tenant Plugin enablement + per-Tenant Middleware configuration.

**What this is enough for.** A customer who hit silent quality regressions at OpenRouter / LiteLLM and wants honest translation. A customer who needs to govern managed-agent traffic. A customer who's outgrown per-Tenant friction with the v1 architecture.

**What this isn't enough for.** A customer expecting AI Partner — fine-tunes, self-hosted inference, auto-routing decisions.

## ~12–24 months: compounding (Phase 3 begins)

**What the customer delegates:** Model-layer decisions on their behalf, under customer-authored policies, with audit-replay back to the policy that authorized each decision. *"We'll decide Model selection, you set the policy, every decision shows the policy that authorized it."*

**What we ship.** The Model layer the customer co-owns with us. Each capability layered, not all at once.

- **Auto-routing among existing Models.** Task fingerprinting + quality history per workload. Phase 3's most accessible capability — depends on Phase 2's honest translation.
- **Customer-specific fine-tunes.** Use the customer's observed traffic (we have it from Phase 1) to produce fine-tuned variants of base Models. Auto-route to the fine-tune when it beats base.
- **Self-hosted inference.** For workloads where a smaller model on our infrastructure wins on cost / latency / data-residency, we host it. Just a Deployment whose Provider is *us*.
- **Continuous evals against production.** Every Model decision testable against actual customer traffic, with fidelity-accounting making the comparison honest.

**What this is enough for.** A customer who's been with us through Phase 1 + 2 and is ready to grant us Model-layer authority. The data flywheel is what makes this defensible.

**What's still ahead.** Net-new Models trained on customer traffic — the endpoint of the flywheel. Probably year 2+ depending on how Phase 3 capabilities are received.

## Three risks to name honestly

1. **Phase 1 timeline depends on the architecture rewrite landing.** The Control / Data plane separation + plugin model is real work, and the current implementation ([whats-narrow.md](whats-narrow.md)) is what makes it slow. Phase 1 ships only when the rewrite is shaped right; skipping the rewrite for short-term feature velocity is what makes Phase 3 unreachable.

2. **Translation matrix breadth is competitive pressure, not optional.** OpenRouter and LiteLLM have ~50+ vendors each. We start narrow on purpose, but if we stay narrow past 6 months we lose the buyer-comparison step before they read our docs.

3. **Phase 3 needs cross-customer data discipline.** Fine-tunes and net-new Models on customer traffic touch contractual, regulatory, and trust ceilings that have to be designed in from Phase 1 — *not* bolted on at Phase 3. The Tenant boundary as a hard line ([Auth](auth.md#tenant)) is what makes this admissible.

## What this doc isn't

- **Not a quarterly roadmap.** That needs estimation + capacity + dependencies that don't live in this doc.
- **Not a feature list.** Granular features inside each phase will be tracked separately. This is the *shape* of what ships when.
- **Not a commitment.** Dates are directional. Concrete deliverables and sequencing per quarter come out of planning conversations these phases enable.

## Open sequencing questions

- **Cost-and-usage depth before or after Indirect?** Both are in the ~6-12 month window; either can lead. Customer-pull will decide.
- **Self-hosted inference before or after customer fine-tunes?** Self-hosted is operationally heavier; fine-tunes are conceptually heavier. Probably fine-tunes first (the substrate already exists by then), but reversible.
- **Net-new Model training timing.** Year 2+, contingent on Phase 3's earlier capabilities being adopted. Could move sooner if a flagship customer pulls hard.
