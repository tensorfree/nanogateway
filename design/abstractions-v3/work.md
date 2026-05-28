# Work — what's happening

← [Back to README](README.md) · Sibling: [Auth](auth.md) · [Targets](targets.md) · [Cost & Usage](cost-and-usage.md) · [Behavior](behavior.md)

The Work domain answers *what unit of activity is being governed*. Two concepts: a user issues a **Task** (the named, addressable unit of work) which contains one or more **Sessions** (one agent's bounded execution each). When agents nest, Sessions nest under the same Task — *the Task is the flat business-goal unit; the Session tree is the execution graph underneath it.*

This split exists because the **business goal** and the **execution shape** are different questions with different rollup semantics. A CFO asking *"what did task X cost?"* doesn't care how many sub-agents got spawned; an SRE debugging a stuck workflow needs to see the Session tree. Putting both in one concept forces every downstream consumer to know about agent nesting they don't care about.

## Task

The user-initiated logical unit of work. Named, cost-scopable, audit-traceable.

A Task is what a non-engineer would describe when asked "what's the AI doing?" — "Alice asked the system to do this." It's the unit a CFO sets a budget on ("$5 per task X, 3 min cap"), the unit a compliance officer audits ("show me every task that touched customer data"), and the unit a CTO measures for value ("did task type X actually save engineering time?").

Tasks are *the rollup unit*. Cost, latency, tokens, audit, and policy outcomes aggregate at the Task level. When a Task contains multiple Sessions (nested agent invocations), the rollup spans all of them.

Tasks are owned by an Identity (in delegated cases, the Principal at the root of the chain). They live within a Workspace (project/env context). They may carry Tags for declarative attribution. They have a lifecycle: `Pending → Active → Completed | Failed | Cancelled`.

**Tasks are strictly flat, not hierarchical.** A Task represents a single unit of user-initiated value (e.g., "Summarize this PR"). If fulfilling that Task requires a swarm of sub-agents or multiple steps, that complexity is modeled as a tree of nested **Sessions** (see below) that all roll up to the same parent Task. Keeping Tasks flat prevents conflating the "business goal" (Task) with the "execution graph" (Session tree).

## Session

One agent's bounded execution within a Task. The rollup unit for state aggregated during that execution.

In tier-1 traffic, a Task and a Session coincide (one LLM call = one Session = one Task). In tier-2 (customer-orchestrated agents), a Task contains one or more Sessions corresponding to the agent runs the customer's harness initiates. In tier-3 (managed-agent), a Session shadows the vendor's session resource (Anthropic Managed Agents `Session`, OpenAI Threads + Run).

Sessions can **nest**. When one agent invokes another (sub-agent in a multi-agent flow), the called agent's Session is a child of the calling agent's Session. All nested Sessions belong to the same Task. The tree gives Task-level rollup the right structure.

A Session aggregates: cost, tokens (input/output/cached), latency, audit records, vendor-emitted observability markers. It has a lifecycle: `Provisional → Active → Idle ↔ Active → Completed | Failed | Cancelled`. It's linked to the Identity that owns it (via the parent Task), possibly with the Identity being a delegation chain.

*Open:* Session ID provenance varies: gateway-minted, vendor-minted, client-supplied. Each has different trust properties. The gateway must record provenance with the Session and verify chain-of-custody on subsequent calls that reference it.

## Worked examples — how Task and Session compose across traffic shapes

The Task/Session split looks different across the traffic shapes the gateway sees. Worth walking through several:

- **One-shot LLM call.** Alice asks the gateway to summarize a document via a one-off Chat Completions call. **Task = Session = one LLM call.** Lifecycle trivially `Pending → Active → Completed`. Cost rollup at Task level equals the LLM call's cost; nothing nested. The simplest case.

- **Customer-orchestrated agent loop.** Alice runs Claude Code; her IDE harness initiates several LLM calls in sequence as part of one user-initiated work item. **One Task** (the "summarize the PR" the user kicked off). **One Session per agent run** that the harness initiates — possibly one if the agent runs continuously, possibly multiple if the harness restarts. Cost rollup at Task aggregates across all Sessions, even though each Session ended in the harness's hands, not the user's.

- **One-shot vendor-managed agent run.** Alice submits a one-off agent task to Anthropic Managed Agents inline. **One Task; one Session shadowing the vendor's internal session resource.** Inner LLM calls happen inside the vendor's infrastructure and never traverse the gateway — but the Session lifecycle still exists at our layer, observable through the vendor's event stream (indirect observability). Cost rollup is per-Session, but the per-LLM-call breakdown is what the vendor reports back, not what we count directly.

- **Vendor-managed sessioned agent.** Alice runs a multi-turn Anthropic Managed Agents conversation. **One Task** (the user's overall goal). **One Session shadowing the vendor's session resource**, possibly with nested Sessions for sub-agents the vendor harness spawns inside. The Session tree underneath the Task is partially-visible — we see the vendor's emitted nesting events but not the inner LLM-call boundaries.

The shape that's *invariant* across all of these: **Task is the rollup unit; Session is the execution-graph node.** What varies is how visible the nesting is (fully visible when direct mechanisms are available at the LLM-call surface; partially visible when only indirect observability via vendor event-stream reaches the inner work).

## Where Work meets the other domains

- **Auth — Identity attachment.** A Task carries the chain's Principal (root of [delegation chain](auth.md#delegation-chain--the-dynamic-side-of-identity)). A Session carries the full chain at the moment of its lifecycle events. Audit at Task level rolls up the chain's Principal; audit at Session level shows the full Actor history.
- **Targets — what was dispatched.** Each Session records the [Model Deployment](targets.md#model-deployment) it dispatched to, what [Wire Format](targets.md#wire-format) was used, and (if [Translation](targets.md#translation) ran) what fidelity gaps were recorded.
- **Cost & Usage — rollup grain.** [Tags](cost-and-usage.md#tag) attach at Task or Session level; [Cost Categories](cost-and-usage.md#cost-category) roll up either. The choice depends on whether the customer wants "cost per business goal" (Task) or "cost per execution path" (Session).
- **Behavior — Information Sources.** `Task`, `Session`, `Session.parent` are typed Sources that Middlewares can declare and read. Stage 4 (work-setup) is where they're minted into the auth context.

## Peer terminology

- **OTel** — `gen_ai.workflow.name` is the closest match for Task in multi-agent telemetry. `gen_ai.conversation.id` and `gen_ai.session.id` map to Session.
- **OpenAI Assistants** — Run is one Session-equivalent within a Thread. Thread is closer to "a Session sequence with shared memory," not a Task.
- **Anthropic Managed Agents** — `Session` is a direct match for our Session concept.
- **LangChain / CrewAI** — "Task" with broadly compatible meaning to ours, though their concept includes execution detail we keep in Session.
- **LiteLLM / Portkey** — `session` is a client-supplied tag, not a first-class entity. We promote it to first-class because [observability](product.md#observability-and-action--two-governance-surfaces) and attribution require it.

## Open questions

- **Task hierarchy.** Tasks are currently flat (one Task per user-initiated goal). Customers may want sub-Tasks for multi-stage goals ("first ingest the document, then summarize it, then file a ticket"). Tracking the parent-child as data is easy; the question is whether the Task's *rollup semantics* should also nest. Lean: stay flat, use Tags or a custom Workspace tree for multi-stage grouping. But concrete pull from customers will decide.
- **Session-vs-Task lifecycle drift.** What happens when a Session ends in `Failed` but the Task has other Sessions that succeeded? Currently the Task lifecycle is independent and the customer's harness or our Behavior Policy resolves it. Explicit semantics worth tightening.
- **Cross-Tenant Tasks.** A Task spawned by a vendor agent may belong contractually to one Tenant but execute via a vendor in another Tenant. Which Tenant's Workspace does the Task live in? Default: the Principal's. Edge cases need design.
