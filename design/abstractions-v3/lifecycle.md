# Request lifecycle — how all five domains compose

← [Back to README](README.md) · Related: [Product](product.md) · [Auth](auth.md) · [Targets](targets.md) · [Work](work.md) · [Cost & Usage](cost-and-usage.md) · [Behavior](behavior.md)

The five domains in this model are individually defended in their own subdocs. This file is the falsification test: walk a single realistic call from before-it-existed to its audit record, and show that every step has an obvious home in the framework. If the model is right, nothing in this lifecycle needs a special case.

We do one primary walkthrough — **a sessioned LLM-call traffic shape**, where direct observability + direct control are both fully available — then a short contrast for the **vendor-managed sessioned-agent** case where only indirect mechanisms reach the inner work (the gateway sees what the vendor exports and acts via the vendor's APIs).

## The scenario (sessioned LLM-call traffic — direct mechanisms on both axes)

Alice works at BigCorp Engineering. She opens Claude Code in her IDE to summarize an internal design document. Her IDE integration spawns a Claude Code agent instance and the agent makes an LLM call through nanogateway.

**Pre-call state (the data side, all in the trusted auth context):**

Alice's Tenant is `bigcorp` with no jurisdictional anchor, a `pii` compliance baseline, and the `enterprise` service tier. Alice herself is a User Identity; her authorship chain bottoms out at her (she IS the root). Her Group membership is `bigcorp > engineering > platform-team`. Her Workspace memberships are `Project=foo, Environment=dev`; the Compliance and Data Boundary trees are enabled but Alice's call doesn't touch either. The Tenant has multiple Model Deployments configured — Anthropic-direct, Bedrock, Vertex, OpenAI — each with its own Wire Format.

## Lifecycle

### 0 — Before the call: the agent comes into being (spawn-authority + authorship)

Alice opens Claude Code in her IDE. The IDE integration uses Alice's credentials to spawn a Claude Code instance. Before the instance exists, the gateway runs the **spawn-authority** check:

*"Is `alice@bigcorp` authorized to spawn `claude-code` agents scoped to her Workspace memberships?"*

The check passes because `bigcorp.policy` allows members of `engineering > platform-team` to spawn `claude-code` instances scoped to any Project + Environment they're a member of. This is **distinct from per-call OBO** — the spawn-authority check happens once, *before any chain exists*, and is the answer to *"can this chain even be created?"* (see [Identity → Two identities behind an agent](auth.md#identity)).

A new instance is created:

```
Identity:        claude-code-instance-7f3a
                 account_type = agent
                 authorship:   claude-code-instance-7f3a
                             → claude-code-blueprint  (vendor, Anthropic's identity)
                             → anthropic-IT-admin    (human, in Anthropic's Tenant — cross-Tenant)
                 (separate authorship link)
                              → alice                  (the spawning Identity, in our Tenant)
```

The authorship chain bottoms out at humans on both sides — `anthropic-IT-admin` cross-Tenant, `alice` in our Tenant. Per the [authorship interface commitments](auth.md#authorship-chain--the-static-side-of-identity), this is invariant: no Identity exists without a human gate behind it.

The instance gets short-lived attenuated credentials derived from the blueprint at spawn time (RFC 8693-style downscoping — the implementation is below the line, but the *structural* fact is that the instance's credential is narrower than the blueprint's).

### 1 — The call arrives at the gateway

Alice's Claude Code instance issues an HTTP POST to the gateway over Anthropic Messages. This is the **Ingress** layer — the URL pattern is HTTP-specific implementation, *not* a concept in the Targets model (see [Targets → Ingress](targets.md#ingress-not-a-concept)).

What the gateway extracts from the HTTP request alone:

- The Wire Format (Anthropic Messages, recognized from the URL pattern + body shape).
- A bearer token (the instance's attenuated credential from step 0).
- The body — `{model: "claude-opus-4-7", messages: [...]}`.

Nothing in this step is enforced yet. The bytes are client-supplied — across the [trust line](auth.md#the-trust-line--enforced-vs-advisory) on the advisory side, useful for parsing but not for authorization.

### 2 — Auth context resolution (Auth domain)

The gateway authenticates the bearer token through its auth integration. The customer's auth setup delivers the **trusted auth context** for this call: the current Tenant is `bigcorp`; the Identity chain has Alice as Principal and the spawned Claude Code instance as Actor, reading as *"Claude Code on behalf of Alice."* Memberships resolve from Alice (the Principal) — Group `engineering > platform-team`, Workspace `Project=foo, Environment=dev`. The Compliance tree is optional and Alice's call doesn't touch it; neither Jurisdictional nor Processing Boundary apply (Tenant has no jurisdiction set, no Workspace declares a Processing Boundary).

Two invariants enforced at this stage:

- **Every required tree resolved a current node** (Group always, Compliance auto-required because `compliance_baseline = pii` — but with `none` as the default node when the call doesn't touch sensitive data).
- **Authority will come from the Principal slot only** (commitment #4). Alice's memberships are what authorize. Claude-Code-instance's memberships, *if any*, are not used for authorization. The instance is in the chain for audit, attenuation, and identification — never for expansion.

If any required tree had failed to resolve, the call would have been rejected at this step.

### 3 — Trust line filter (Auth + Cost & Usage)

The auth context is now established. What the gateway carries forward as **enforceable**:

Tenant + typed attributes + jurisdiction · Group memberships · Identity (delegation chain + authorship chain) · Workspace memberships · Processing Boundary (if any) · Dispatch-side context (resolved Provider / Model / Deployment / Wire Format).

What stays **advisory** (client-supplied):

Body, headers, Tags. Useful for attribution and dashboards. Not for enforcement decisions.

This separation is what makes the rest of the lifecycle predictable: every decision below is keyed on the enforced side; advisory data flows in parallel for [Cost & Usage](cost-and-usage.md) attribution but never gates the call.

### 4 — Work entities are minted (Work domain)

A **Task** is created for this user-initiated unit of work:

```
Task:    task-9c2e
         owner = alice (Principal at root of chain)
         workspace = bigcorp:Project=foo + Environment=dev
         tags = {feature: "summarize-design-doc"}  (Alice's IDE applied this)
         lifecycle = Pending → Active
```

A **Session** is opened under the Task. In tier-1 (one LLM call = one Session), Session and Task coincide:

```
Session: session-9c2e-0001  (under task-9c2e)
         identity = alice + claude-code-instance-7f3a (the chain)
         parent_session = null
         lifecycle = Provisional → Active
```

If Alice's Claude Code session ends up making *multiple* LLM calls during this work, each LLM call may be its own Session under the same Task, or they may share one Session (depends on how the agent harness orchestrates). The Task is the rollup unit either way.

### 5 — The Behavior pipeline begins: observability plane opens

The gateway runs the call through the configured **Middleware pipeline** (the [Behavior](behavior.md) domain). At Stage 5 (pre-dispatch policy), Middlewares attach to one or both of the two governance surfaces (observability and action). For this call: observability-side `trace-start` + `audit-emit-open` + `tokens-pre` + `cost-pre`; action-side `rate-limit` (does this fit Tenant + Workspace + Identity quotas?) + `acl-check` (Alice's Group permits frontier Models?) + `workspace-state` (`foo` and `dev` both `active`, not `frozen`?).

Each Middleware draws on **Information Sources** (typed runtime inputs) from the data side — the Identity chain, the Workspace nodes, the Tenant attributes, the Model — and produces decisions via **Policies**.

For this call:

- Rate-limit Policy keyed on `(alice, claude-opus-4-7)` — fits within Alice's quota. Passes.
- ACL Policy keyed on Alice's Group memberships → allowed Models. Passes (engineering > platform-team has frontier-Model access).
- Workspace-state Policy: `foo` is `active`, `dev` is `active`. Passes.

All Actions in this Stage are **Reactive** — they affect the current call (or shape it, or reject it). No external state is mutated by a Principal's authority yet — *Imperative Actions* live later in the pipeline.

### 6 — Routing — pick a Model Deployment (Targets domain + Behavior)

The call requested Model `claude-opus-4-7`. The routing **Policy** picks a Model Deployment from the available set. Inputs to the Policy:

- The requested Model (`claude-opus-4-7`) — from the parsed body.
- The Workspace scope (`foo + dev`) — no Processing Boundary constraint; no Compliance constraint that would filter Providers.
- Per-Deployment health, breaker state, cost ratios.

The picked Deployment for this call:

```
Picked: claude-opus-4-7@anthropic   (Anthropic Messages Wire Format)
        Reason: primary Provider, healthy; pricing baseline; no Processing Boundary constraint
```

**Wire Format check.** The incoming Wire Format is Anthropic Messages. The picked Deployment speaks Anthropic Messages. **Same Wire Format** — no Converter needed; the fast path. If Alice's Claude Code had sent OpenAI Chat Completions (a hypothetical alternative tier-1 setup), the picked Deployment might still be `claude-opus-4-7@bedrock-converse`, and a Converter Middleware would translate inbound→outbound + return path. The data model admits both cases without special-casing; the picker just chooses, and the Converter just runs.

### 7 — Dispatch — the action plane fires

The pipeline reaches the **dispatch Stage**. A Reactive Action sends the call to `claude-opus-4-7@anthropic`:

- Request signing / credential is per-hop (the gateway's relationship with Anthropic, not Alice's). The token the gateway received from Alice's Claude Code instance does *not* get forwarded — [MCP's "MUST NOT pass through" rule](https://modelcontextprotocol.io/specification/draft/basic/authorization) is the reference; the gateway re-authenticates downstream.
- The outbound credential is the gateway's Provider credential for Anthropic.

The HTTP response begins streaming back as SSE deltas.

### 8 — Streaming response — observability middlewares run live

Each delta flows through the **observability plane**: `tokens-stream` (running input/output/cached counts), `trace-event` (OTel span events per chunk), `cost-stream` (running cost = tokens × Deployment pricing), `audit-append` (delta metadata, not content). These are *non-mutating* — they observe, they don't change the response. The control surface is quiet during streaming for this LLM-call case (one call, no sub-actions).

When the LLM completes its response, the gateway finalizes:

- Total input tokens, total output tokens, total cached tokens.
- Total cost (looked up per the Deployment's pricing).
- Total latency.
- Final HTTP status.

### 9 — Attribution (Cost & Usage domain)

With the call complete, **attribution-as-verb** runs over the resolved auth context + Tags:

```
Per-call attribution row:
  call_id            = call-9c2e-0001-001
  tenant             = bigcorp
  identity_principal = alice
  identity_actor     = claude-code-instance-7f3a   (most recent Actor)
  group              = engineering > platform-team
  workspace          = (Project=foo, Environment=dev)
  model_deployment   = claude-opus-4-7@anthropic
  tags               = {feature: "summarize-design-doc"}
  tokens             = {input: 8421, output: 612, cached: 0}
  cost               = $0.13
  latency_ms         = 2103
  task_id            = task-9c2e
  session_id         = session-9c2e-0001
```

The Tenant's configured **Cost Category** rules then assign this call to a category:

```
Cost Category rules (configured by BigCorp finance):
  - if tag.feature is set                       → "Engineering Features"
  - else if workspace.environment == "prod"     → "Production"
  - else if workspace.environment in {dev, staging} → "Pre-production"
  - else                                        → "Other"

This call:           tag.feature = "summarize-design-doc"   → "Engineering Features"
```

Because the category used a Tag (advisory) as an input, the **trust ceiling** of this category assignment is advisory — BigCorp dashboards should treat it as best-effort, not strict allocation. If BigCorp wanted strict enforcement of feature-level cost allocation, they'd model `feature` as a custom Workspace tree and configure their auth integration to populate it; then it'd be in the trusted auth context and the same Cost Category rule would have a higher trust ceiling.

### 10 — Audit record (Auth — the closing invariant)

The audit envelope from step 5 is finalized and written to the configured audit destination. **Two chains, both queryable, both required:**

```yaml
audit_record:
  call_id: call-9c2e-0001-001
  tenant: bigcorp
  delegation_chain:
    principal: { identity: alice@bigcorp, account_type: user }
    actors:
      - { identity: claude-code-instance-7f3a, account_type: agent,
          attenuation: { workspace_scope: [foo, dev] } }
  authorship_chains:
    alice@bigcorp: null                   # human, root
    claude-code-instance-7f3a:
      - claude-code-blueprint             # immediate creator (vendor)
      - anthropic-IT-admin                # cross-Tenant human gate
      - spawned_by: alice@bigcorp         # separate spawn-link
  scope: { workspace: { Project: foo, Environment: dev } }
  dispatch:
    requested_model: claude-opus-4-7
    picked_deployment: claude-opus-4-7@anthropic
    wire_format: { in: anthropic-messages, out: anthropic-messages, converter: null }
  work: { task_id: task-9c2e, session_id: session-9c2e-0001 }
  usage:
    tokens: { input: 8421, output: 612, cached: 0 }
    cost_usd: 0.13
    latency_ms: 2103
    cost_category: "Engineering Features"
  policies_fired:
    - { rate-limit: passed, delegation_source: tenant-default }
    - { acl-check: passed, delegation_source: tenant-default }
    - { workspace-state: passed, delegation_source: workspace.foo }
    - { routing: claude-opus-4-7@anthropic, delegation_source: tenant.routing-policy }
    - { attribution: "Engineering Features", delegation_source: tenant.cost-categories }
```

The audit invariant — **complete auditability and control** — is satisfied: every action has both a delegation account (the chain shows who acted) and an authorship account (the chains show every non-human Identity traces back to a human gate). No client-supplied data was used for any gating decision; every gate read from the auth context. The audit record is structurally complete by virtue of how the model is shaped, not by best-effort logging.

---

## What changes in the Indirect case (brief)

Same Alice, same BigCorp Tenant, same Workspace. But now Alice uses **Anthropic Managed Agents** instead of customer-side Claude Code. The agent runs in vendor infrastructure; the gateway sees only the agent-API surface (`POST /v1/agents/run`) and the emitted event stream.

The two **structural** shifts versus the Direct path above:

- **The "call" the gateway intercepts is the agent-API submission, not an LLM call.** The Targets domain resolves a *managed-agent Deployment* whose Model field is `unresolved` (a visibility property — see [Targets → Model Deployment](targets.md#model-deployment)). The Wire Format is `Agent-API`, not `LLM-call`. The LLM calls Anthropic makes inside its infrastructure never traverse the gateway.

- **Observability and action attach separately**, where in Direct they were co-located:
    - The **observability plane** attaches to the SSE event stream Anthropic emits (session lifecycle events, tool-call events, completion events). This is where cost / latency / tool-use observation happens.
    - The **action plane** attaches to the agent-API submissions Alice's client makes — the params, the tools allowlist, the input. This is where validation, rejection, augmentation happen.
    - Both attach to the same logical Session (which now shadows the vendor's session resource).

Everything else is **the same**: same auth context resolution, same Workspace, same Identity chain, same Cost & Usage attribution structure, same audit invariant. The Behavior pipeline just contains different Middlewares (event-stream consumers + agent-API submitters) because the *unit being governed* shifted from "LLM call" to "agent run." The data side didn't move; the dynamic side adapted.

This is the deep claim from Product: **same chain machinery throughout; different middlewares per surface, different mechanism mix per surface.** The lifecycle is the same shape across every traffic shape; the attachments and the direct/indirect mechanism availability differ.

---

## What changes in the MCP tool-call case (brief)

Same Alice, same BigCorp Tenant, same Workspace. But now Claude Code (still customer-orchestrated) makes a tool call: `github::list_issues` against the customer-hosted GitHub MCP server. The call goes Alice's Claude Code → gateway → upstream GitHub MCP server, with full direct mechanisms on both axes since the customer hosts the MCP server we proxy to.

The structural shifts vs. the Direct LLM-call path:

- **The "call" the gateway intercepts is an MCP tool invocation, not an LLM call.** The Targets domain resolves a Model Deployment whose Wire Format kind is `Tool-call:MCP-over-streamable-http` (not `LLM-call`); whose Provider is the customer's GitHub MCP server; whose Model field is the MCP-server-as-capability identity (or `unresolved` if the customer's MCP server doesn't advertise a stable capability matrix yet).
- **The authorization moment is per-tool-call, not per-LLM-call.** The same Stage 5 (pre-dispatch policy) fires, but the Middlewares evaluate *"does Alice's delegation chain authorize `github::list_issues` against this Workspace?"* — read from the customer's authorization Policy (see [tool-governance.md](tool-governance.md) for the RFC 8693 + Cedar substrate). The per-Action delegation-source recording captures *which customer Policy authorized this specific tool call*, by name.
- **The cost dimensions shift.** No tokens, no model pricing — instead, request count, response-size budget, possibly tool-cost-weighting (future `Resource::McpToolWeight`). The Cost & Usage domain admits this without change — the attribution row still carries Deployment, Identity, Workspace, Tags; the *resource consumed* is different.
- **The audit envelope is structurally identical.** Same delegation chain, same authorship chain, same Workspace scope, same delegation-source-per-Action recording. The only difference is which Wire Format kind appears in the `dispatch` block (`Tool-call:MCP-over-streamable-http`) and which `Target` variant the audit row carries (`Target::McpTool { upstream: github, tool: list_issues }`).

Everything else is **the same**: same auth context resolution, same Identity chain, same Workspace memberships, same Pipeline, same audit envelope shape. The Middlewares at the dispatch + response-stream Stages are MCP-specific (frame parsing, notification fan-in, progress remap), but they read from the same `ActionContext` and produce the same shape of Actions as the LLM-call path. A rate-limit Middleware that handles LLM calls handles MCP tool calls *unchanged* — it reads `(Identity, Target, Resource, Quota)` and decides; whether the Target is `Llm` or `McpTool` is data, not code.

This is the same deep claim: one Pipeline, route-resolved Middleware composition, uniform `ActionContext` across surfaces. MCP isn't a parallel runtime; it's a Middleware composition over the shared Pipeline.

---

## What this lifecycle tests

Every concept in the five domains has an obvious home above. Nothing was special-cased to make the example work:

- **[Auth](auth.md):** Tenant + Identity (with both chains) + Group + Workspace + Data Boundary at every appropriate step. The trust line filters at one specific point. Spawn-authority precedes the chain. Authority comes from Principal. Audit closes the loop with both chains queryable.
- **[Targets](targets.md):** Four nouns (Model requested → Model Deployment picked → Wire Format checked → Provider dispatched to). Ingress lives entirely in step 1 and is invisible to the rest of the lifecycle — *exactly because* it's not a concept.
- **[Work](work.md):** Task minted at step 4, Session under it. Both rollup units for the attribution and audit later.
- **[Cost & Usage](cost-and-usage.md):** Per-call attribution row carries the full enforced + advisory shape. Cost Category applied based on Tags + Workspace. Trust ceiling reflected.
- **[Behavior](behavior.md) (placeholder):** Middleware pipeline at step 5 onwards. Observability middlewares + Action middlewares. Information Sources drawn from the data side. Reactive Actions for the dispatch; Imperative Actions would appear if the agent had triggered downstream state changes. The two governance surfaces co-locate in this Direct case; the Indirect contrast above shows them pulling apart.

**What this falsifies (and what it doesn't).** This walkthrough doesn't *prove* the model is right — a complete falsification would require many varied scenarios, each one exercising different cross-sections, and ideally a few cases the model genuinely couldn't handle so we know its boundaries. What it *does* prove is that the model can describe a real call without invention: every step had a place, every place had a name, every name was already defined. That's the bar a concept-level model has to clear before it earns implementation.

The three [Auth worked scenarios](auth.md#worked-scenarios--pushing-the-concepts-end-to-end) — contractor across Tenants, autonomous agent gone wrong, HIPAA workflow — cover the harder corners of the model from the auth side. Together with this lifecycle, they test the framework end-to-end without ever requiring new concepts. That's the test we wanted to pass.
