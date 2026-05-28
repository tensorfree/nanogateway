# TensorZero v2 — Design and Execution Plan

> Internal document. Stealth.
> Six-month plan to a v2 launch. v1 deprecated after a transition period.
> Self-host only for v2.0. Big enterprise only. No data migration.

---

## Table of contents

1. What v1 got wrong
2. What v2 is
3. Wedges and buyers
4. Story catalog (the source of truth)
5. Category requirements (what the stories demand of the architecture)
6. Design philosophy
7. Proposed architecture
8. Plugin implementation model
9. Story-driven roadmap
10. Diagrams
11. What v2 explicitly is not
12. Open questions
13. Appendices

---

## 1. What v1 got wrong

Named clearly because every v2 decision flows from these. Not a litany of regret — a constraint set.

### 1.1 We built five pillars at once and underbuilt the gateway one

v1 was positioned as a unified LLMOps platform — gateway, observability, evaluation, optimization, experimentation. The framing was right; the balance wasn't. The differentiated AI pillars (functions/variants, optimization recipes, evaluations, A/B testing) were genuinely strong. The gateway pillar — the one customers actually evaluate first — was underbuilt relative to the others. Credentials, hierarchical access control, hot config reload, audit logs, granular policies, cost controls were thin. The opinionated AI parts had real value, but the buyer evaluates the table-stakes gateway first, and we lost too many evaluations there before the AI work could earn its way in.

### 1.2 Inference is the parent, but the layering didn't roll up cleanly

v1's data model has the right names — `Inference` as the customer-facing call, `ModelInference` rows as the underlying provider invocations. Conceptually correct. The implementation, though, didn't make the rollup work cleanly: aggregating cost, latency, and token counts at the Inference level (across fallbacks, best-of-N, first-of-N, and retries) was harder than it should have been. The shape of the relationship was right; the rollup semantics, the schema choices that drive them, and how the data plane writes the rows were off. v2 keeps the names, fixes the rollup, and makes per-Inference reporting the default path.

This sounds small. It isn't. Per-Inference rollup is what makes cost attribution, latency reporting, and budget enforcement work end-to-end without bespoke joins everywhere.

### 1.3 ClickHouse-as-default for observability was the wrong default for first-touch

v1 originally required ClickHouse for observability and made that the default install path. v1 has since added Postgres as a backend (Postgres for getting started, ClickHouse recommended above ~100 RPS), and the gateway can run without observability if neither is configured. The fix landed, but the historical positioning hurt — the first impression of "you need ClickHouse to try this" cost us evaluations and is still in the muscle memory of teams that bounced. v2 doesn't have to fight this perception by hiding the column store; it has to fight it by making the v2 install demonstrably easy and well-documented for the production case the buyer actually runs (PG + CH).

### 1.4 Templates were prominent without being load-bearing for the gateway use case

Templates aren't required in v1 — customers can call models directly, and functions are an opt-in escalation. But templates and the function/variant abstraction were the prominent path in docs, examples, and tutorials. Customers evaluating the gateway specifically (not the full LLMOps stack) had to navigate around the AI-application worldview to find the gateway features. The cost wasn't "we forced templates on you" — it was "the gateway story was buried under the AI-application story." v2 leads with the gateway story; templates and the deeper abstractions become discoverable when customers want them, not before.

### 1.5 We were weak on the boring gateway basics

Per-user policies, per-workspace policies, real credential management, hierarchical access control, hot config reload, audit logs — these were thin or missing. We focused on the AI-specific differentiators and underbuilt the table-stakes platform features. The buyer evaluates the table stakes first.

### 1.6 We added cost late, and cost is becoming the headline feature

When v1 shipped, cost tracking was nice-to-have. Two years later, finance teams are demanding controls because companies are burning real money — Uber burned a year of Anthropic credits in four months. Cost has shifted from feature to evaluation criterion. We can't ship v2 with cost as a side feature.

### 1.7 We can't get LLM-based CI working internally

The diagnostic sign. We ship a gateway and we still can't write deterministic tests against LLM providers in our own CI. If we can't, our customers can't. Any decent LLM gateway should make this trivial. v1 didn't, and that's not a feature gap — it's an architectural one. The gateway is in the request path; deterministic replay is a natural capability of the architecture, not an add-on.

### 1.8 We had one too many layers in the data architecture

We had PG or we had CH; we never had the clean two-store split. Mixing analytical and transactional concerns in one store, materializing the same data in three different shapes for different access patterns, putting the data plane on the read path of analytical storage — these were all symptoms. v2 needs both stores, properly layered, with the data plane never touching the analytical store directly.

### 1.9 The vocabulary leans research where it could lean platform

v1's vocabulary is mixed — some of it is platform-friendly (A/B tests, evaluations, fallbacks), some leans research-flavored (variants, episodes, optimization recipes, the deeper RL framing in the optimization material). The buyer is a platform engineer; the docs that land first should speak their language uniformly. v2's docs lead with platform vocabulary throughout — eval sets, canaries, deployments, rollback — and let the research-flavored framing live in the deeper optimization sections where it earns its keep.

### 1.10 The function abstraction was right but its prominence misled the buyer

Functions and variants aren't required to use v1 — direct model calls work via `model_name="openai::gpt-4o-mini"` and similar. The function abstraction is correct as the way to express variants, prompt templates, fallbacks-via-routing, A/B tests, and evaluation surfaces. The mistake was making it the dominant configuration object in the docs and examples, which led platform-team buyers to think "do I have to define functions to use this as a gateway?" The answer is no, and v2's surface should make that obvious from the first page of docs. Function as data model: always present internally. Function as configuration: opt-in, escalated to when customers want the AI features.

---

## 2. What v2 is

**TensorZero v2 is the LLM gateway that platform teams at large enterprises will install in 2026, sold by the cost story, retained by the developer story, extensible into the AI infrastructure customers will grow into.**

- **Self-hosted, large enterprise.** PG + CH from day one. No embedded backend. No managed offering in the v2.0 window.
- **Two wedges, both on launch.** Cost and governance for the CFO/COO check. Deterministic CI and developer ergonomics for retention.
- **Foundation + plugins.** Small core, additive modules, no required worldview. The opinionated AI features come back as opt-in plugins in v2.x, not as gates in v2.0.
- **Gateway before AI.** Pass-through, policies, credentials, observability, cost. AI infrastructure (evals, A/B canaries, function configuration) is additive on top.
- **Platform vocabulary throughout.** Eval sets, A/B tests, canaries — not rollouts, experiments, policies-in-the-RL-sense.
- **Six months to launch.** Stealth until ready. Design partners now, alpha in the middle, GA at six months.

---

## 3. Wedges and buyers

Two wedges, both on launch. CFO/COO signs the check; developers drive retention. Descoping either repeats the v1 mistake. Each wedge has a story bundle (see §4); the v2.0 launch is defined as "deliver these story bundles."

**CFO/COO wedge — cost and governance.** Buyer: platform engineering, with finance/COO as economic sponsor. Pain: LLM spend is uncontrolled, compliance gates are real, random developers hold provider keys. Story bundle drives toward hierarchical budgets, audit logs, RBAC, and chargeback.

**Developer/CI wedge — deterministic LLM testing.** Buyer: application developers using the gateway daily. They renew or kill the contract. Pain: LLM testing is broken — flaky, expensive, lossy. Story bundle drives toward zero-config passthrough, VCR with runs, raw error transparency, self-service onboarding.

**Why both, both day one.** CFO-only is high-CAC high-churn (developers hate it, renewal is brutal). Dev-only is low-ACV slow-enterprise (no economic buyer at scale). Together they compound: CFO buys for governance, developers retain because the CI experience saves them days per week. The flywheel from gateway-in-the-path is what justifies the v2.x AI infrastructure plugins down the road.

The story catalog in §4 makes this concrete: every story has a `wedge` tag (`CFO`, `DEV`, both, or `BOTH`). The roadmap in §8 closes wedge bundles in parallel.

---

## 4. Story catalog

This is the source of truth. Every story has a stable ID, tags, dependencies, classification (core vs plugin vs SDK), v2.0/v2.x status, and wedge mapping. The roadmap in §8 is defined by which story IDs close at each milestone — reordering stories here mechanically reorders the roadmap.

### 4.1 Tag system

**Wedge tags**: `CFO` (the cost/governance buyer), `DEV` (the developer/CI buyer), `BOTH` (serves both equally), `ENT` (broader enterprise infrastructure not specific to a wedge).

**Concern tags**: `IDENTITY`, `ACCESS`, `ATTRIBUTION`, `ROUTING`, `POLICY`, `SAFETY`, `RELIABILITY`, `COST`, `PERF`, `OBS`, `DEVX`, `OPS`, `SESSION`, `COMPLIANCE`, `MIGRATION`.

`IDENTITY` answers "who is calling?" `ATTRIBUTION` answers "what should this spend roll up to?" Both attach to every request, but they're different concerns and the architecture separates them.

**Layer tags**: `DP` (data plane, in request path), `CP` (control plane, async), `CP-RT` (control plane real-time, in request path but not in proxy itself), `SDK` (client library work).

**Classification**: `CORE` (Tier 1 — mandatory, compile-time), `PLUGIN-T2` (Tier 2 — in-tree, config-toggleable), `PLUGIN-T3` (Tier 3 — dynamic-loadable), `INFRA` (deployment, ops, build), `STORY-ONLY` (not a feature; a developer/operator workflow).

**Status**: `V2.0` (in launch scope), `V2.x` (post-launch, designed-for), `LATER` (acknowledged, not committed).

### 4.2 The catalog

Stories are grouped by concern for readability; the IDs are the stable references.

#### A. Identity for authentication and access

Identity here means: *who is calling, and what are they allowed to do?* This is the authentication and access-control surface. Attribution metadata (what cost center, what feature, what project) is a separate concern — see section M.

| ID | Story | Wedge | Classification | Status | Tags | Depends |
|----|-------|-------|----------------|--------|------|---------|
| A1 | Centralize provider credentials in the gateway; revoke them at the source. | CFO | CORE | V2.0 | `IDENTITY,CP` | — |
| A2 | Issue gateway-scoped credentials (API keys, OAuth, mTLS) to applications and users; authenticate inbound. | BOTH | CORE | V2.0 | `IDENTITY,CP,DP` | A1 |
| A3 | SCIM provisioning from customer's IdP (Okta, Entra, Google Workspace) — sync users, groups, and group memberships. | CFO | PLUGIN-T2 | V2.0 | `IDENTITY,CP` | A2 |
| A4 | SAML/OIDC SSO for the admin UI. | CFO | PLUGIN-T2 | V2.0 | `IDENTITY,CP` | A2 |
| A5 | Per-model access control — which apps and users can call which models. | CFO | PLUGIN-T2 | V2.0 | `ACCESS,CP-RT` | A2 |
| A6 | Revoke a user's or app's access to specific models or all models, taking effect within seconds. | CFO | PLUGIN-T2 | V2.0 | `ACCESS,CP` | A5 |
| A7 | Role-based access control (RBAC) for admin operations on the control plane. | CFO | PLUGIN-T2 | V2.0 | `IDENTITY,ACCESS,CP` | A2 |
| A8 | Just-in-time access — temporary elevated permissions with TTL, audit-logged. | CFO | PLUGIN-T2 | V2.x | `ACCESS,CP` | A7 |
| A9 | Virtual keys (gateway-issued, scoped, revocable; never expose provider keys). | CFO | CORE | V2.0 | `IDENTITY,DP` | A1, A2 |
| A10 | Service-account tokens for non-human callers (CI, batch jobs); separate from user accounts so they survive employee turnover. | DEV | PLUGIN-T2 | V2.0 | `IDENTITY,CP` | A2 |
| A11 | Fixed identity hierarchy: organization → team → user (plus application as a sibling of user for non-human callers). Used by RBAC, hierarchical budgets, and admin access. | BOTH | CORE | V2.0 | `IDENTITY,ACCESS,CP` | A2 |
| A12 | JWT-claim-to-virtual-key mapping for SSO-fronted developer tools (e.g., Claude Code with corporate SSO) — each authenticated developer maps to their own virtual key with their own limits and attribution. | DEV | PLUGIN-T2 | V2.0 | `IDENTITY,DP,CP` | A4, A9 |

#### M. Attribution and tagging

This is the second identity concern: *what cost center, project, feature, or business dimension should this request roll up to?* Different from A — A asks "who is calling," M asks "where does the cost go." Both attach to every request; both are queryable; both feed dashboards, reports, and budgets. The fixed hierarchy in A handles the core organizational dimensions; tags in M handle everything orthogonal to the hierarchy.

The discipline is the FinOps Foundation pattern adapted for LLM gateways: required tags ensure reports work; flexible tags handle the long tail. Customers define their own tag taxonomy with optional enforcement.

| ID | Story | Wedge | Classification | Status | Tags | Depends |
|----|-------|-------|----------------|--------|------|---------|
| M1 | Attach arbitrary key-value tags to every request (set at virtual-key level, request level, or both). Tags are stored on the Inference row and queryable in all reports. | CFO | CORE | V2.0 | `COST,OBS,DP` | A9, G5 |
| M2 | Customer-defined tag taxonomy: configure which tag keys are recognized, which values are valid, which are required vs optional. Stored in control plane, hot-reloadable. | CFO | PLUGIN-T2 | V2.0 | `COST,POLICY,CP` | M1 |
| M3 | Required-tag enforcement: requests missing a required tag are rejected (with informative error) or pass through with default tag values per policy. Configurable per tenant. | CFO | PLUGIN-T2 | V2.0 | `COST,POLICY,CP-RT` | M2 |
| M4 | Tag-based cost attribution: spend reports group by any tag key (cost_center, environment, feature, project, business_line, etc.) with drill-down. | CFO | PLUGIN-T2 | V2.0 | `COST,OBS,CP` | M1, C7 |
| M5 | Tag-based budgets: define budgets at any tag combination, not just hierarchy levels. "Budget $10K/month for tag feature=customer-chat across all teams." | CFO | PLUGIN-T2 | V2.x | `COST,POLICY,CP` | M2, C2 |
| M6 | Virtual tagging: post-hoc tag assignment to historical inferences without modifying the original request — for re-attributing spend after org changes mid-quarter. | CFO | PLUGIN-T2 | V2.x | `COST,OBS,CP` | M1 |
| M7 | Required core tags (FOCUS-spec-aligned): environment, cost_center, application, owner — shipped as a default tag schema customers can adopt or customize. | CFO | PLUGIN-T2 | V2.0 | `COST,POLICY,CP` | M2 |
| M8 | Tag inheritance: tags set on a virtual key flow to all requests using that key (without re-stating per request); request-level tags override key-level for the same key. | CFO | PLUGIN-T2 | V2.0 | `COST,DP` | M1 |
| M9 | Tag coverage reporting: visibility into what percentage of spend is attributed to each required tag, with alerts on tag-coverage drops (FinOps maturity metric). | CFO | PLUGIN-T2 | V2.x | `COST,OBS,CP` | M3, M4 |
| M10 | Free-form tag values for orthogonal hierarchies — e.g., engineering org wants to slice by sub-team, business line, project simultaneously. Tags handle these without inventing more hierarchy levels in A11. | DEV | CORE | V2.0 | `COST,OBS,DP` | M1 |
| M11 | Audit-safe tags: certain tag keys (e.g., `pii_class`, `data_residency`) trigger compliance behavior (routing constraints, retention policy) in addition to attribution. | ENT | PLUGIN-T2 | V2.x | `COMPLIANCE,POLICY,CP-RT` | M2, K2 |

#### B. Routing, reliability, providers

| ID | Story | Wedge | Classification | Status | Tags | Depends |
|----|-------|-------|----------------|--------|------|---------|
| B1 | Pure passthrough — point any provider SDK at the gateway, it works without code changes. | DEV | CORE | V2.0 | `ROUTING,DP,DEVX` | A2 |
| B2 | Native mode — gateway parses provider API for observability/policy while passing unknown fields through. | BOTH | CORE | V2.0 | `ROUTING,DP` | B1 |
| B3 | Translation — Anthropic ↔ Bedrock for fallback. | CFO | PLUGIN-T2 | V2.0 | `ROUTING,DP` | B2 |
| B4 | Translation — OpenAI ↔ Azure OpenAI. | CFO | PLUGIN-T2 | V2.0 | `ROUTING,DP` | B2 |
| B5 | Translation — Anthropic ↔ Vertex AI. | CFO | PLUGIN-T2 | V2.x | `ROUTING,DP` | B2 |
| B6 | Translation — additional pairs as customer demand emerges (Cohere, Mistral, Groq, etc.). | CFO | PLUGIN-T3 | LATER | `ROUTING,DP` | B2 |
| B7 | Provider fallback — retry on a different provider with the same logical model on upstream failure. | CFO | PLUGIN-T2 | V2.0 | `RELIABILITY,DP` | B3,B4 |
| B8 | Load-balancing across multiple API keys for the same provider. | CFO | PLUGIN-T2 | V2.0 | `ROUTING,PERF,DP` | B1 |
| B9 | Latency-aware load-balancing across multiple endpoints/regions. | CFO | PLUGIN-T2 | V2.x | `ROUTING,PERF,DP` | B8 |
| B10 | Circuit-break on upstream failure with per-route, per-region, per-model granularity. | CFO | PLUGIN-T2 | V2.0 | `RELIABILITY,DP` | B1 |
| B11 | Retry budgets to prevent retry storms during partial outages. | CFO | CORE | V2.0 | `RELIABILITY,DP` | B10 |
| B12 | Session-affinity routing — same upstream/region for same session (for cache locality and tail latency). | DEV | PLUGIN-T2 | V2.x | `ROUTING,SESSION,DP` | J1 |
| B13 | Self-hosted-model support — route to customer-operated inference endpoints (vLLM, llama.cpp, Ollama, etc.). | ENT | PLUGIN-T2 | V2.0 | `ROUTING,DP` | B1 |
| B14 | Inference-aware routing for self-hosted models — KV-cache locality, GPU affinity, LoRA adapters. | ENT | PLUGIN-T3 | V2.x | `ROUTING,PERF,DP` | B13 |
| B15 | Honest fallback — surface model substitution (Opus→Sonnet, Anthropic→Bedrock) to client via response metadata. | DEV | PLUGIN-T2 | V2.0 | `RELIABILITY,DEVX,DP` | B7 |

#### C. Cost, budgets, governance

| ID | Story | Wedge | Classification | Status | Tags | Depends |
|----|-------|-------|----------------|--------|------|---------|
| C1 | Per-user, per-app, per-team rate limits in tokens, dollars, requests over time windows. | CFO | PLUGIN-T2 | V2.0 | `COST,POLICY,CP-RT` | A2 |
| C2 | Hierarchical budgets — org → workspace → app → user — with rollup and inheritance. | CFO | PLUGIN-T2 | V2.0 | `COST,POLICY,CP` | C1, A2 |
| C3 | Soft thresholds — alert at configurable percentages (e.g., 80%) without blocking. | CFO | PLUGIN-T2 | V2.0 | `COST,POLICY,CP-RT` | C2 |
| C4 | Hard thresholds — block at 100%, with informative error responses including budget context. | CFO | PLUGIN-T2 | V2.0 | `COST,POLICY,CP-RT` | C2 |
| C5 | Auto-downgrade — when budget threshold approached, transparently rewrite Opus→Sonnet etc. | CFO | PLUGIN-T2 | V2.0 | `COST,POLICY,DP` | C3, B15 |
| C6 | Per-session budget — terminate a single agent run that exceeds N tokens, dollars, or tool calls. | CFO | PLUGIN-T2 | V2.0 | `COST,SESSION,CP-RT` | J1, J2 |
| C7 | Cost attribution by team/project/environment/tag — exportable monthly reports. | CFO | PLUGIN-T2 | V2.0 | `COST,CP` | C2 |
| C8 | Chargeback-ready exports — CSV/JSON formats integrating with finance systems (NetSuite, SAP). | CFO | PLUGIN-T2 | V2.0 | `COST,CP` | C7 |
| C9 | Pricing config that updates without redeploys — providers change prices, gateway reloads pricing tables. | CFO | CORE | V2.0 | `COST,CP` | — |
| C10 | Real-time spend dashboard — per org/team/app/user, drill-down. | CFO | PLUGIN-T2 | V2.0 | `COST,OBS,CP` | C7 |
| C11 | Spend forecast — extrapolate current burn rate against budget. | CFO | PLUGIN-T2 | V2.x | `COST,OBS,CP` | C10 |
| C12 | Anomaly detection — alert on unusual spend patterns (single user, single app, cross-team). | CFO | PLUGIN-T2 | V2.x | `COST,OBS,CP` | C10 |

#### D. Request and response manipulation

| ID | Story | Wedge | Classification | Status | Tags | Depends |
|----|-------|-------|----------------|--------|------|---------|
| D1 | Inject headers or body fields on outbound requests (e.g., AWS Bedrock guardrail IDs). | CFO | PLUGIN-T2 | V2.0 | `POLICY,DP` | B1 |
| D2 | Rewrite requests based on platform policy — model downgrade, deprecation swap. | CFO | PLUGIN-T2 | V2.0 | `POLICY,ROUTING,DP` | B1 |
| D3 | Inject system prompts (prepend/append) on requests routed through certain paths. | CFO | PLUGIN-T2 | V2.x | `POLICY,DP` | D1 |
| D4 | Default parameter overrides — set defaults for temperature, max_tokens, etc. per route. | DEV | PLUGIN-T2 | V2.0 | `POLICY,DP` | D1 |
| D5 | Strip sensitive fields from outbound logs and traces (configurable redaction). | CFO | CORE | V2.0 | `POLICY,SAFETY,DP` | G2 |

#### E. Safety and guardrails

| ID | Story | Wedge | Classification | Status | Tags | Depends |
|----|-------|-------|----------------|--------|------|---------|
| E1 | Pre-request guardrails — PII redaction, secret scanning on inbound prompts. | CFO | PLUGIN-T2 | V2.0 | `SAFETY,DP` | B1 |
| E2 | Post-response guardrails — output filtering, JSON-schema validation, jailbreak-output detection. | CFO | PLUGIN-T2 | V2.0 | `SAFETY,DP` | B1 |
| E3 | Networked guardrails — HTTP callout to external services (Lakera, Protect AI, customer DLP). | CFO | PLUGIN-T2 | V2.0 | `SAFETY,DP,CP-RT` | E1, E2 |
| E4 | Streaming-aware guardrails — inspect SSE deltas, terminate stream on violation. | CFO | PLUGIN-T2 | V2.0 | `SAFETY,DP` | E2 |
| E5 | Customer-specific guardrail logic via WASM filter. | CFO | PLUGIN-T3 | V2.1 | `SAFETY,DP` | E1 |
| E6 | Built-in regex patterns for common PII (credit card, SSN, Canadian SIN, etc.). | CFO | PLUGIN-T2 | V2.0 | `SAFETY,DP` | E1 |
| E7 | Prompt injection detection — heuristic + LLM-judge based, optional. | CFO | PLUGIN-T2 | V2.x | `SAFETY,DP` | E1 |
| E8 | Tool-call governance — restrict which tools/MCP-servers an agent session may invoke. | CFO | PLUGIN-T2 | V2.x | `SAFETY,SESSION,CP-RT` | J1 |

#### F. Caching and performance

| ID | Story | Wedge | Classification | Status | Tags | Depends |
|----|-------|-------|----------------|--------|------|---------|
| F1 | Exact-match caching — identical normalized request → cached response. | DEV | PLUGIN-T2 | V2.0 | `PERF,DP` | B1 |
| F2 | Provider-native cache passthrough — Anthropic `cache_control`, Bedrock prompt caching, OpenAI auto-cache. | DEV | CORE | V2.0 | `PERF,DP` | B2 |
| F3 | Streaming-aware cache — reconstruct, store, replay as stream on hit. | DEV | PLUGIN-T2 | V2.0 | `PERF,DP` | F1 |
| F4 | Cache hit/miss observability — visibility per route, per tenant. | DEV | PLUGIN-T2 | V2.0 | `PERF,OBS,DP` | F1 |
| F5 | Semantic caching — opt-in, embedding-based similarity matching. | DEV | PLUGIN-T2 | V2.x | `PERF,DP` | F1 |
| F6 | Cache TTL and invalidation policies — configurable per route. | DEV | PLUGIN-T2 | V2.0 | `PERF,CP` | F1 |
| F7 | Sub-millisecond p99 gateway overhead at 1k+ RPS sustained. | BOTH | CORE | V2.0 | `PERF,DP` | — |

#### G. Observability and audit

| ID | Story | Wedge | Classification | Status | Tags | Depends |
|----|-------|-------|----------------|--------|------|---------|
| G1 | OpenTelemetry trace emission with GenAI semantic conventions. | BOTH | CORE | V2.0 | `OBS,DP` | — |
| G2 | Structured request/response logging — full payload with configurable redaction. | BOTH | CORE | V2.0 | `OBS,DP` | D5 |
| G3 | Per-request metrics: TTFT, total latency, token counts, cost, cache hit/miss, model used. | BOTH | CORE | V2.0 | `OBS,DP` | G1 |
| G4 | Prometheus metrics endpoint with gateway operational metrics. | BOTH | CORE | V2.0 | `OBS,OPS` | G3 |
| G5 | Inference rollup — cost, latency, tokens at the Inference (parent) level, automatic across child ModelInferences. | CFO | CORE | V2.0 | `OBS,COST,CP` | — |
| G6 | Trace-as-first-class-object — multi-request agent sessions queryable as a unit. | BOTH | PLUGIN-T2 | V2.0 | `OBS,SESSION,CP` | J1 |
| G7 | Framework-agnostic post-mortem console — paste session ID, get full trace, PII redacted by policy. | BOTH | PLUGIN-T2 | V2.0 | `OBS,CP` | G6 |
| G8 | Searchable, exportable audit log — who called what, when, with which prompt. | CFO | CORE | V2.0 | `OBS,COMPLIANCE,CP` | A2 |
| G9 | Tamper-evident audit log — append-only, hash-chained, exportable to SIEM. | CFO | PLUGIN-T2 | V2.0 | `OBS,COMPLIANCE,CP` | G8 |
| G10 | Trace replay — select N production traces, replay against candidate model/prompt, diff outputs. | DEV | PLUGIN-T2 | V2.x | `OBS,DEVX,CP` | G6, H4 |
| G11 | Long-tail integrations — Datadog, Grafana, Honeycomb, Splunk via OTel. | ENT | PLUGIN-T2 | V2.0 | `OBS,OPS` | G1 |

#### H. Developer experience and CI

| ID | Story | Wedge | Classification | Status | Tags | Depends |
|----|-------|-------|----------------|--------|------|---------|
| H1 | Zero-config provider passthrough — point any LLM SDK at the gateway, works in <5 minutes. | DEV | CORE | V2.0 | `DEVX,DP` | B1 |
| H2 | Pass through raw upstream errors transparently — no wrapping that hides the underlying problem. | DEV | CORE | V2.0 | `DEVX,DP` | B1 |
| H3 | Local cassette VCR mode — record once, replay deterministically. SDK-mediated. | DEV | PLUGIN-T2 | V2.0 | `DEVX,DP,SDK` | B1 |
| H4 | Runs — same test invoked N times produces N cassette sets for coverage variance under determinism. | DEV | PLUGIN-T2 | V2.0 | `DEVX,DP,SDK` | H3 |
| H5 | Server-side eval over recorded runs — opt-in, runs in CI integration. | DEV | PLUGIN-T2 | V2.x | `DEVX,CP` | H4 |
| H6 | Variant replay — replay a captured run against a different model/prompt, diff outputs. | DEV | PLUGIN-T2 | V2.x | `DEVX,CP` | H4, G10 |
| H7 | Self-service application registration — devs create apps, get credentials, view own usage, no tickets. | DEV | PLUGIN-T2 | V2.0 | `DEVX,CP` | A2 |
| H8 | Python SDK — idiomatic, lightweight, transparent over `anthropic`/`openai`/etc SDKs. | DEV | INFRA | V2.0 | `DEVX,SDK` | B1 |
| H9 | TypeScript SDK at parity with Python. | DEV | INFRA | V2.0 | `DEVX,SDK` | H8 |
| H10 | Go SDK. | DEV | INFRA | V2.x | `DEVX,SDK` | H8 |
| H11 | Local dev — gateway runs as a sidecar locally, transparent to the application. | DEV | INFRA | V2.0 | `DEVX,OPS` | — |
| H12 | OpenAI-compatible HTTP API — drop-in for existing OpenAI client code. | DEV | CORE | V2.0 | `DEVX,DP` | B2 |
| H13 | Anthropic-compatible HTTP API — drop-in for existing Anthropic client code. | DEV | CORE | V2.0 | `DEVX,DP` | B2 |
| H14 | Per-developer API keys (separate from app credentials) for local dev and exploration. | DEV | PLUGIN-T2 | V2.0 | `DEVX,IDENTITY` | A2 |

#### I. Operations and deployment

| ID | Story | Wedge | Classification | Status | Tags | Depends |
|----|-------|-------|----------------|--------|------|---------|
| I1 | Self-hosted Kubernetes deployment via Helm chart — reproducible, documented. | ENT | INFRA | V2.0 | `OPS` | — |
| I2 | Hot config reload — policy changes, key rotations, plugin enable/disable, take effect without restart or in-flight loss. | ENT | CORE | V2.0 | `OPS,CP` | — |
| I3 | GitOps-friendly config — declarative YAML, three-tier source-of-truth (Git/runtime/external). | ENT | INFRA | V2.0 | `OPS,CP` | I2 |
| I4 | Admin console for FinOps and platform PMs — read-mostly, dashboards, no Kubernetes knowledge required. | CFO | INFRA | V2.0 | `OPS,CP` | C10, G7 |
| I5 | Multi-tenancy — slice keys, budgets, policies, dashboards by tenant; supports internal multi-team and external multi-customer. | CFO | CORE | V2.0 | `OPS,DP,CP` | A2 |
| I6 | Air-gap deployment mode — no telemetry phoning home, no auto-update, locally-mirrored container registries. | ENT | INFRA | V2.0 | `OPS,COMPLIANCE` | — |
| I7 | mTLS for all internal connections; configurable cipher suites and TLS minimum versions. | ENT | CORE | V2.0 | `OPS,COMPLIANCE` | — |
| I8 | KMS / Vault integration for secrets at rest. | ENT | PLUGIN-T2 | V2.0 | `OPS,COMPLIANCE` | A1 |
| I9 | Bring-your-own-KMS for customer-controlled key management. | ENT | PLUGIN-T2 | V2.x | `OPS,COMPLIANCE` | I8 |
| I10 | Health endpoints — separate liveness/readiness, deep-check option for upstream connectivity. | ENT | CORE | V2.0 | `OPS` | — |
| I11 | Structured logs in JSON, configurable verbosity, redaction-aware. | ENT | CORE | V2.0 | `OPS,OBS` | G2 |
| I12 | Multi-cluster federation — single control plane, multiple data plane clusters. | ENT | PLUGIN-T2 | V2.x | `OPS` | I5 |
| I13 | Blue/green and canary deployment support — version pinning, gradual rollout, fast rollback. | ENT | INFRA | V2.0 | `OPS` | I2 |
| I14 | Plugin artifact signing and verification — signed `.so` files for Tier 3a. | ENT | CORE | V2.0 | `OPS,COMPLIANCE` | — |
| I15 | Hot plugin loading — pull new plugin artifact from registry, validate, hot-load on next reload. | ENT | CORE | V2.x | `OPS,CP` | I14, I2 |

#### J. Session-level controls

| ID | Story | Wedge | Classification | Status | Tags | Depends |
|----|-------|-------|----------------|--------|------|---------|
| J1 | Identify a session — group related requests by ID (header, JWT claim, framework convention). | BOTH | CORE | V2.0 | `SESSION,DP` | A2 |
| J2 | Per-session token/dollar/call-count budgets with kill-switch on exceed. | CFO | PLUGIN-T2 | V2.0 | `SESSION,COST,CP-RT` | J1, C2 |
| J3 | Per-session policies — "this session can call tools X, Y, Z but not W." | CFO | PLUGIN-T2 | V2.x | `SESSION,SAFETY,CP-RT` | J1 |
| J4 | Session-shaped observability — trace view groups requests, tool calls, sub-agents into one structure. | BOTH | PLUGIN-T2 | V2.0 | `SESSION,OBS,CP` | J1, G6 |
| J5 | Cross-session aggregation — analyze all sessions of an agent across requests for cost trends. | BOTH | PLUGIN-T2 | V2.x | `SESSION,OBS,COST,CP` | J4 |

#### K. Compliance and EU AI Act

EU AI Act enters full enforcement August 2026. NIST AI RMF and ISO/IEC 42001 increasingly procurement-grade. These stories prepare the gateway for those reviews.

| ID | Story | Wedge | Classification | Status | Tags | Depends |
|----|-------|-------|----------------|--------|------|---------|
| K1 | Tamper-evident audit log compatible with SOC 2 / ISO 27001 control requirements. | CFO | CORE | V2.0 | `COMPLIANCE,OBS` | G9 |
| K2 | Data-residency configuration — restrict routing to providers in specific regions per tenant. | ENT | PLUGIN-T2 | V2.0 | `COMPLIANCE,ROUTING` | I5, B1 |
| K3 | Right-to-deletion workflows — delete all data for a user/session within retention SLA. | ENT | PLUGIN-T2 | V2.0 | `COMPLIANCE,CP` | G2 |
| K4 | Data retention policies — configurable per data class (payloads, traces, audit log). | ENT | CORE | V2.0 | `COMPLIANCE,CP` | G2 |
| K5 | Risk classification for AI Act — tag requests/sessions by risk tier; emit compliance events. | ENT | PLUGIN-T2 | V2.x | `COMPLIANCE,POLICY` | J1 |
| K6 | Model card and provider compliance metadata — surface provider attestations to auditor reports. | ENT | PLUGIN-T2 | V2.x | `COMPLIANCE,CP` | — |
| K7 | Right-to-explanation support — for high-risk AI Act systems, expose decision provenance (which model, which prompt, which version). | ENT | PLUGIN-T2 | V2.x | `COMPLIANCE,OBS` | G6 |

#### L. Migration from v1

| ID | Story | Wedge | Classification | Status | Tags | Depends |
|----|-------|-------|----------------|--------|------|---------|
| L1 | Documented migration path from v1 — config translation, behavioral differences enumerated. | ENT | INFRA | V2.0 | `MIGRATION` | — |
| L2 | Side-by-side operation — v1 and v2 can run concurrently during transition. | ENT | STORY-ONLY | V2.0 | `MIGRATION,OPS` | — |
| L3 | v1 deprecation timeline — communicated, with security patch support window. | ENT | STORY-ONLY | V2.0 | `MIGRATION` | — |
| L4 | v1 customer onboarding playbook for v2 — covers their specific configurations and use cases. | ENT | STORY-ONLY | V2.0 | `MIGRATION` | L1 |

### 4.3 Counts and totals

- **Total stories**: 126 (was 113; added A11, A12, and 11 attribution stories M1-M11)
- **V2.0 launch scope**: 90
- **V2.x post-launch**: 30
- **LATER / unscheduled**: 6
- **CORE (Tier 1, mandatory)**: 30
- **PLUGIN-T2 (in-tree, toggleable)**: 73
- **PLUGIN-T3 (dynamic-loadable)**: 4 (with the architecture supporting more)
- **INFRA / STORY-ONLY**: 19

Of the V2.0 set, the wedge split is roughly:
- CFO-driven: ~46 stories (cost and attribution dominate)
- DEV-driven: ~18 stories
- BOTH: ~15 stories
- ENT (cross-cutting): ~11 stories

This is the source of truth. Reorder stories or change `Status` columns to drive the roadmap automatically.

### 4.4 Gaps explicitly out of scope for v2

Worth being clear about what we considered and rejected:

- **MCP gateway / A2A protocol gateway** — covered by agentgateway; not our differentiation. v2 emits OTel and works alongside MCP; we don't compete on protocol breadth.
- **Built-in eval harness** — designed-for via H5/H6 but not implemented in v2.0. Customers using Braintrust/LangSmith continue to do so via OTel.
- **Prompt management UI** — customers manage prompts in their codebase; gateway logs/replays them.
- **Generic API gateway features** (HTTP-API auth flows beyond LLM use, GraphQL, etc.) — not our domain.
- **Embedded SQLite / DuckDB deployment** — production install only, PG + CH required (per §6.5).
- **Managed offering** — v2.0 is self-host only; managed control plane is a future product.

---

## 5. Category requirements (what the stories demand of the architecture)

This section is the bridge between the story catalog (§4) and the proposed architecture (§7). For each category in the catalog, it derives the architectural requirements those stories collectively impose, surfaces the technical considerations and trade-offs, and flags issues that constrain downstream design choices.

The discipline: every architectural commitment in §7 should map back to a requirement here, and every requirement here should map back to specific stories in §4. If a §7 commitment doesn't appear here, it's unmotivated. If a requirement here doesn't trace to stories, it's speculative.

### 5.1 Identity for authentication and access (stories A1-A12)

**What the stories collectively demand:**

R-A1. **Two distinct identity surfaces.** Application identity (what's calling the gateway, story A2) and human identity (who's behind the call, A2/A3/A4/A12). Same identity service, different attestation paths. Application identity comes from gateway-issued API keys, OAuth client credentials, or mTLS certs. Human identity comes from JWT/OIDC, propagated either as the application's caller (A3 SCIM-synced from IdP) or as a dev-mode token via JWT-claim mapping (A12).

R-A2. **A credential vault that holds provider keys.** A1 is unambiguous: developers never see provider keys. The gateway holds them, scopes them per route or per workspace, rotates them on demand. KMS-backed at rest (I8). The vault is a security-critical subsystem; treat it as such (audit every read, rate-limit failed access, alert on anomalies).

R-A3. **Virtual keys (A9) as the customer-facing identity primitive.** Every inbound request authenticates with a gateway-issued virtual key. The virtual key resolves to a tenant, an app, optionally a user via the fixed hierarchy (A11). The provider key is selected by the gateway based on routing decisions, never visible to the application. This is what makes "centralize keys" work end to end.

R-A4. **A fixed identity hierarchy: organization → team → (user | application).** A11 locks this. Three to four levels, opinionated, used by RBAC and budgets. We intentionally don't allow customers to define their own hierarchy depth — that path leads to schema chaos and degenerate cases ("the team with one user," "the org with one team"). Orthogonal dimensions (business line, sub-team, project) are handled by **tags** (see §5.13), not by adding hierarchy levels.

R-A5. **Real-time access control on the request path.** A5 (per-model access control) and A6 (revocation taking effect within seconds) require that authorization decisions happen on every request, not just at credential issuance. This is a CP-RT pattern: the data plane consults a control-plane decision (cached locally with short TTL) before forwarding. Cache invalidation on revocation must be aggressive — a revoked virtual key should be effective within ~10 seconds across all gateway pods.

R-A6. **SCIM (A3) and SAML/OIDC (A4) as separate concerns.** SCIM keeps the user/group directory in sync; SAML/OIDC handles login. Both are async/admin-plane concerns; neither sits in the request path directly. SCIM provisioning produces audit log entries — directory changes are themselves auditable events.

R-A7. **RBAC (A7) is for admin operations, not for routing.** RBAC governs who can change config, view audit logs, modify budgets — control plane operations. It does not govern what models a tenant can call (that's A5). Conflating these is a v1 trap; v2 keeps them distinct.

R-A8. **JWT-claim-to-virtual-key mapping (A12) as the SSO-fronted developer pattern.** When developers use Claude Code or similar tools authenticated via corporate SSO, each authenticated user maps to their own virtual key automatically (claim like `sub` or `client_id` is the lookup key). No manual key issuance per developer; budget and access scoped per-user; spend tracked per-user. This is what makes "every Claude Code user has their own attribution" actually work without administrative burden.

R-A9. **Service accounts vs user accounts is a property of the virtual key.** A10 — keys for non-human callers (CI, batch jobs, production apps) survive employee turnover. Architecturally: a flag on the virtual key, with different lifecycle semantics (service-account keys aren't deleted when a user is). Not a separate hierarchy level.

**Technical considerations and issues:**

- *Cache invalidation correctness.* The CP-RT cache for access decisions must propagate revocations within seconds. Naive TTL caching is too slow; we need explicit invalidation events (a revocation broadcast from the control plane to all data plane pods). This is a real engineering surface — pub/sub via NATS or Redis, or a streaming gRPC connection from each pod to the control plane.
- *mTLS for application identity is non-trivial operationally.* Customers want it (zero-trust environments) but it requires PKI infrastructure on their side. Make mTLS optional but well-supported; default to API keys.
- *SCIM deletion semantics.* When IdP deletes a user, what happens to their in-flight requests? Sessions? Cassettes they recorded? Default: hard-revoke (block new requests, terminate sessions, retain audit log). Configurable per tenant. Service-account keys (A10) created by that user remain — they're owned by the team, not the individual.
- *Identity is in the hot path.* Every request resolves an identity. The implementation must be cheap — cached parsed JWTs, cached virtual-key-to-tenant lookups, no PG hits per request. Sub-millisecond identity resolution at p99 is a hard requirement (it's a substantial fraction of the F7 latency budget).
- *The hierarchy depth is a product decision, not a customer decision.* Customers will ask for "5-level org structures" or "departments under business units under regions." Resist. Tags (§5.13) handle this. Adding a hierarchy level is a forever decision; tags are flexible and free.

### 5.2 Routing, reliability, providers (stories B1-B15)

**What the stories collectively demand:**

R-B1. **Three operational modes per route, not just per gateway.** B1 (passthrough), B2 (native), B3-B6 (translation). The gateway routes some paths in passthrough, others in native, others with translation — same gateway instance, configured per route. This is significant: the data plane has three distinct code paths for handling responses, and the routing decision determines which one runs.

R-B2. **A schema translator that handles streaming.** B3-B5 require translating between provider event formats *as bytes flow through*. Anthropic's `content_block_delta` events, OpenAI's `tool_calls` deltas, Bedrock's binary AWS event-stream — translate while streaming, never buffer the full response. This is the hardest piece of streaming engineering in the gateway and the area where naive implementations ship bugs (OpenRouter has well-documented streaming-tool-call bugs to learn from).

R-B3. **Mid-stream failover.** B7 (provider fallback) implies that if Anthropic returns 5xx after we've already streamed N chunks to the client, we transparently switch to Bedrock and continue. Architecturally: the schema translator must support resumption (state machine that can swap upstream mid-flight), the response stream to the client must not have committed termination yet, and the cost ledger must record both upstream attempts as ModelInferences under one Inference (G5).

R-B4. **Honest substitution metadata in responses.** B15 demands that fallback be visible to the client via response headers. This is a contract: silent degradation breaks customer trust at exactly the moment trust matters most. The header format becomes part of our public API.

R-B5. **Circuit breaking at multiple granularities.** B10 — per-route, per-region, per-model. A single misbehaving region shouldn't trip the entire provider, and a single bad model shouldn't trip an entire region. The state machine is per-(provider, region, model) tuple.

R-B6. **Connection pooling per provider with health awareness.** B8 (load-balance across keys) and B9 (latency-aware) require a pool that tracks per-key and per-endpoint health, not just connection-level liveness. This is more sophisticated than `deadpool` defaults; we may need to fork or wrap.

R-B7. **Self-hosted-model support is a routing concern, not a provider concern.** B13 — customers run vLLM, llama.cpp, Ollama on their own GPUs. The gateway routes to these the same way it routes to Anthropic, with the same plugin chain, same observability. The "provider" abstraction must accommodate non-API endpoints. B14 (inference-aware routing for KV-cache locality) is harder and v2.x.

**Technical considerations and issues:**

- *Streaming translation is where bugs hide.* Tool-call argument deltas arrive as character-by-character JSON construction; translating these between OpenAI's and Anthropic's encodings while preserving partial-write semantics is fiddly. Property-based tests are essential. We should plan for a dedicated month of streaming hardening (see roadmap §9).
- *Mid-stream failover has a UX boundary.* If we've streamed "The capital of France is" from Anthropic and Anthropic dies, switching to Bedrock and continuing with "Paris." may produce coherent text or may produce nonsense. Honest fallback header (B15) tells the client a substitution happened; it's then the client's choice whether to accept or retry. We don't promise output coherence across substitutions; we promise transparency.
- *Provider rate limits matter.* B8 (load-balance across keys) is partially about throughput, but also about working around per-key rate limits. The pool must track per-key rate-limit state (429 responses, retry-after headers) and route around limited keys.
- *Self-hosted models lack standardization.* vLLM exposes an OpenAI-compatible API; some don't. Provider abstraction must allow per-deployment shape configuration. Customers will ask "can you support our custom deployment?" — answer is yes, via plugin-configured shapes (which means this work is partially v2.0 native, partially v2.x plugin work).

### 5.3 Cost, budgets, governance (stories C1-C12)

**What the stories collectively demand:**

R-C1. **A hierarchical entity model.** C2 — org → workspace → app → user. This is the data model. PG holds the hierarchy. Every Inference attributes to all four levels. Budgets are defined at any level; the effective budget for a request is the most-constrained ancestor.

R-C2. **Real-time budget enforcement on the request path.** C1, C3, C4 require that the gateway block requests that would exceed budget. This is CP-RT (data plane consults control plane synchronously). The control plane must answer in single-digit milliseconds at p99 — anything slower destroys the latency budget. Implementation implication: the budget service caches running totals locally on the gateway pod, with eventual consistency from the central spend ledger; precision is bounded by the cache window (we accept slight over-spend at the boundaries).

R-C3. **Auto-downgrade as a request transformation.** C5 — when budget is approaching threshold, transparently rewrite Opus→Sonnet. Architecturally: a request rewrite plugin that consults budget state and modifies the request body before forwarding. Substitution metadata in response (B15) tells the client.

R-C4. **A spend ledger that supports rollup queries.** C7 (chargeback by team/project/environment/tag) requires querying spend grouped by hierarchical dimensions plus arbitrary tags. ClickHouse with the Inference table partitioned by tenant and indexed on hierarchical entity IDs and tag keys handles this. Query performance is the bottleneck; we need to test with realistic data volumes (tens of millions of rows per tenant per month).

R-C5. **Pricing config that updates without redeploys.** C9 — providers change prices. Keeping the gateway's pricing tables current shouldn't require a release. Hot-reload via the config plane (I2) suffices, but pricing has the additional twist that historical inferences should be priced at the rate that was in effect when they happened, not at current rates. This means the pricing config is versioned with effective-from timestamps, and the cost calculation in the data plane reads the version applicable at request time.

R-C6. **Per-session budgets are different from per-user budgets.** C6 (kill runaway agent at $20) requires real-time tracking of spend within a session, not aggregate spend over a time window. This needs per-session state (J1) with low-latency write+read, which is not what CH is good at — we need a separate fast store (Redis or PG with appropriate indexing) for session-scoped real-time counters. ClickHouse remains the durable record; the fast store is the working set.

R-C7. **Spend forecast (C11) and anomaly detection (C12) are async analytics.** Not on the request path. These run as scheduled jobs against the spend ledger and emit alerts; they don't affect routing decisions in real time.

**Technical considerations and issues:**

- *The budget consult on every request is the single biggest latency risk in the architecture.* If we get this wrong, the gateway is slow; if we cache too aggressively, we over-spend; if we cache too little, we hit the control plane on every request. Design target: in-pod cache with ~1-second TTL, plus push-based invalidation when a budget threshold is crossed. Worst-case over-spend bounded by 1 second of traffic at the cap.
- *Hierarchical inheritance requires care.* If an org has a $50K budget and a team within it has a $20K budget, the team's effective limit is $20K (tighter wins). But what if the team has no budget set? It inherits the org's $50K, divided how? Equal shares across teams? First-come-first-served? Configurable. Default: no budget at level N means "share parent's budget without sub-allocation," which is fine for small orgs and dangerous for large ones. Document the trap clearly.
- *Pricing freshness matters for trust.* If a customer's dashboard shows $50K spend and it's actually $48K because pricing was stale, they lose confidence. Pricing config updates from us must be timely. Build the update pipeline early; this is a data-engineering concern that's easy to underestimate.
- *Chargeback exports are a procurement concern.* Finance teams want exports that integrate with their existing systems (NetSuite, SAP). Format matters. Don't over-engineer; CSV plus JSON covers most. Worry about NetSuite-specific schemas only when a customer asks.
- *Anomaly detection is where AI infrastructure leaks back into the gateway.* Tempting to make C12 use ML. Don't, in v2.0. Threshold-based alerts are enough; "spend > 3x rolling 7-day average" catches most real anomalies. ML-based anomaly detection is v2.x or never.

### 5.4 Request and response manipulation (stories D1-D5)

**What the stories collectively demand:**

R-D1. **A request-rewrite plugin slot in the request path.** D1 (header injection), D2 (model rewrite), D3 (system prompt injection), D4 (default parameter overrides) all need to mutate the outbound request before it reaches the provider. This is a Tier 2 plugin layer in the chain.

R-D2. **Symmetric response-rewrite capability.** D5 (strip sensitive fields from logs) needs to operate on the response side, post-stream, before logging. The plugin chain runs in both directions: each layer sees the response on the way back.

R-D3. **Configuration that scopes rewrites.** Header injection should be applicable per-route, per-tenant, or globally. D1 specifically calls out "per-provider rewrites" (e.g., AWS Bedrock guardrail IDs). Config schema needs to express scope — and scope must be hot-reloadable (I2).

**Technical considerations and issues:**

- *Rewrite plugins must not break passthrough's "unknown fields ride along" guarantee.* If we rewrite a request and accidentally drop a field we don't recognize, we've broken passthrough's value proposition. Rewrites should be additive or surgical (modify specific fields), never destructive.
- *Order matters.* If both header injection and model rewrite apply, which runs first? Plugin chain ordering is explicit (§8) but requires deterministic config-driven specification. Lexical ordering in YAML is not enough; the chain definition needs explicit phase/order metadata.

### 5.5 Safety and guardrails (stories E1-E8)

**What the stories collectively demand:**

R-E1. **Pre-request and post-response inspection points in the chain.** E1 (PII redaction inbound) and E2 (output filtering outbound) are symmetric, both as plugin slots.

R-E2. **External callout primitive (ext_authz pattern).** E3 — synchronous HTTP call to a customer-supplied service for guardrail decisions. Configurable timeout, fail-mode (open/closed), retry policy. Standard pattern from the API gateway world (Envoy ext_authz); we adopt it.

R-E3. **Streaming-aware guardrails.** E4 — inspect SSE deltas as they arrive, terminate stream on policy violation. This is hard because most guardrail services (Lakera, Protect AI) want full text, not chunks. Architectural commitment: guardrails operate in two modes — "buffer-then-check" (high latency, full context, usable for non-streaming or short responses) and "incremental check" (low latency, partial context, may miss violations that span chunks). Per-route choice.

R-E4. **Customer-specific guardrail logic via WASM (E5).** Tier 3b plugin (§8). The host runtime exposes guardrail-specific host calls (read prompt, read response chunk, return decision). v2.1, not v2.0.

R-E5. **Built-in PII regex packs (E6).** Common patterns shipped with the gateway. Tier 2 plugin. Configurable to enable specific patterns (credit cards, SSNs, etc.) per tenant.

R-E6. **Tool-call governance for sessions (E8).** Restrict which tools/MCP-servers an agent session may invoke. Requires session identification (J1) plus a policy plugin that inspects tool-use blocks in requests and responses. v2.x.

**Technical considerations and issues:**

- *Streaming guardrails are a fundamentally hard problem.* Detecting "the model just leaked a credit card number" requires seeing enough of the chunk stream to match the pattern. If the credit card number is split across two SSE deltas, the regex on chunk N misses it. Architectural answer: guardrails maintain a sliding window across chunks (configurable window size); regex applied to the joined window. This adds memory and a small latency cost per chunk; document it.
- *External guardrail services add latency.* Lakera and similar typically respond in 50-200ms. That's fine for non-streaming or pre-request; awful for streaming inspection. For streaming, customer-supplied services need a contract to be fast (<10ms per chunk) or we use built-in regex/heuristic guardrails for streaming and reserve external services for full-payload checks.
- *Fail-mode is a product decision.* If Lakera is down, do we block all traffic or let it through? Both are wrong; both are right. Make it configurable per guardrail with sensible defaults: fail-closed for compliance-critical guardrails (HIPAA PII), fail-open for advisory ones (style). Customers must choose explicitly.
- *Prompt injection detection (E7) is a moving target.* Heuristics get bypassed; LLM-based judges add cost and latency. v2.0 doesn't try; v2.x watches what customers actually want.

### 5.6 Caching and performance (stories F1-F7)

**What the stories collectively demand:**

R-F1. **Two distinct caches with different semantics.** F1 (exact-match) is content-addressed — request hash → cached response. F2 (provider-native cache passthrough) is *not our cache* — it's preserving Anthropic's `cache_control`, Bedrock's prompt caching, OpenAI's auto-cache by not breaking them. F2 is mostly a discipline: don't strip provider-specific fields, don't modify cache-relevant payload portions, don't introduce nondeterminism that defeats provider caches.

R-F2. **Streaming-aware cache replay.** F3 — when a request hits the cache, we replay the cached streaming response as a stream, not as a single blob. Requires storing the chunk sequence (with timing if we want to be fancy, though instant replay is fine). Architecturally: the cache stores `(request_hash, chunks: Vec<Bytes>, headers, status)`.

R-F3. **Cache observability.** F4 — hit/miss visibility per route, per tenant. Standard metrics; no architectural impact beyond ensuring cache events are emitted as OTel spans/metrics.

R-F4. **Semantic caching is a different beast.** F5 — embedding-based similarity matching. Requires an embedding model (which is itself an LLM call), a vector store, similarity threshold tuning. This is a Tier 2 plugin in v2.x, not v2.0. Architecturally: it sits in the same chain slot as F1 but with different lookup semantics. Customer opts in per route.

R-F5. **Sub-millisecond p99 gateway overhead at 1k+ RPS.** F7 is a quantitative requirement. Bifrost claims 11μs at 5k RPS as the new bar. We don't need to beat it but we need to be in the same league. Architectural implications: every plugin in the hot path has a budget (~10μs each at most), no synchronous I/O on the hot path, identity resolution from cache, budget consult from cache, no PG reads, no CH reads. Anything that violates this needs to be async or out-of-band.

**Technical considerations and issues:**

- *Cache invalidation for exact-match is harder than it looks.* If the customer's prompt changes (new system prompt deployed), do old cached responses still apply? Default: cache key includes the full normalized request, so any change invalidates. Configurable normalization (e.g., ignore certain headers) is per-route.
- *Cache storage backend choice is non-trivial.* Local in-memory per-pod is fast but has poor hit rates (each pod has a different cache). Shared Redis/Memcached has good hit rates but adds latency and a dependency. Default: per-pod LRU for v2.0, shared cache as a v2.1 plugin. Customers with large pod counts may be unhappy with v2.0; document the trade-off.
- *The overhead budget is the most restrictive single requirement in the catalog.* It dictates that everything in the request path must be cheap. This is why so many things in the catalog are async or cached. Keep the F7 number visible during implementation reviews — every PR that adds a feature should be measured against it.

### 5.7 Observability and audit (stories G1-G11)

**What the stories collectively demand:**

R-G1. **OpenTelemetry as the primary emission mechanism.** G1, G2, G3, G4 all build on OTel. The gateway emits spans, metrics, and logs in OTel format; everything else (G6-G11) consumes those. Customer integrations (Datadog, Grafana, Honeycomb, Splunk per G11) are OTel-native; we don't write integrations per tool.

R-G2. **GenAI semantic conventions compliance.** G1 specifically calls out the OTel GenAI conventions (gen_ai.* attributes). The conventions are evolving; v2.0 targets the version stable as of launch and tracks updates. Compliance is a contract with the entire OTel ecosystem.

R-G3. **Inference rollup as a first-class data-model commitment.** G5 — cost, latency, tokens at the parent Inference level, automatic across child ModelInferences. This is the v1 lesson made architectural. The data model in §7 must enforce this; it's not a query-time aggregation, it's a write-time materialization.

R-G4. **Session-shaped observability.** G6 (trace-as-first-class-object) and J4 (session view groups requests, tool calls, sub-agents) demand that sessions are queryable as units, not just as collections of unrelated spans. OTel's trace_id is the foundation but session_id (J1) is the relationship key.

R-G5. **Tamper-evident audit log.** G9 — append-only, hash-chained, exportable to SIEM. This is a compliance requirement (K1, EU AI Act, SOC 2). Architecturally: a separate audit log table with cryptographic linking, distinct from the regular request log. PG with explicit hash columns; rotate keys per tenant; export format compatible with common SIEMs (Splunk HEC, Sumo Logic, Elastic Common Schema).

R-G6. **Trace replay (G10) requires the data to be replayable.** Means we capture full request and response payloads, with retention. Storage cost concern — a tenant doing 1M requests/day at 5KB average payload is 5GB/day. Configurable retention per tenant (default 30 days, extend for paying customers).

R-G7. **Post-mortem console (G7) is a UI feature backed by trace storage.** Paste session ID, get full reconstructed trace with PII redacted by policy. Backend needs efficient session-id-indexed retrieval; frontend needs a coherent visualization. Both v2.0.

**Technical considerations and issues:**

- *OTel GenAI conventions are still stabilizing.* Tracking spec changes is ongoing work. Plan for one engineer-week per quarter on OTel maintenance through 2026-2027.
- *Audit log storage growth is non-trivial.* Tamper-evident requirements mean we can't truncate. Long retention plus high volume means many TBs per large tenant per year. Plan for cold-tier storage (S3, GCS) as a v2.1 feature; v2.0 keeps hot storage in PG but documents the growth curve.
- *PII redaction in trace replay is a circular problem.* We capture full prompts and responses; we redact at query time per the policy in effect at query time. But what if the policy changes between capture and query — should we redact retroactively? Yes; redaction is a query-time concern, not a write-time one. This means the storage holds raw data, which is a security commitment we must take seriously (encryption at rest, restricted access, audit on access).
- *Session-ID propagation requires application cooperation.* Stories J1 and G6 work only if the application sends a session ID. We provide SDK helpers but ultimately the application controls it. Document this contract clearly.

### 5.8 Developer experience and CI (stories H1-H14)

**What the stories collectively demand:**

R-H1. **Zero-config provider passthrough.** H1, H12, H13 — point any LLM SDK at the gateway and it works. Architectural commitment: the gateway accepts requests in each provider's native API shape on dedicated paths (`/anthropic/v1/...`, `/openai/v1/...`, etc.) and forwards transparently. No SDK swap, no code changes.

R-H2. **Raw upstream errors passed through.** H2 — when Anthropic returns a 429 with a specific error message, the customer sees that, not a wrapped TensorZero error. This is a disciplined no-op: we avoid wrapping. Where we add detail (gateway-side errors like budget-exceeded), we use distinct status codes and clearly-namespaced error bodies so the customer can tell.

R-H3. **VCR architecture as data-plane modes.** H3 (record), H4 (runs) require the data plane to operate in three modes: live, record, replay. Mode is per-request, controlled by SDK headers. The plugin chain recognizes mode and dispatches accordingly. Streaming responses must be reconstructible from cassettes (same problem as F3 cache replay; same solution).

R-H4. **Cassette storage as a first-class subsystem.** Cassettes are persistent, structured, addressable. v2.0 stores them locally per-developer (filesystem); v2.1 adds shared cassette storage in CH for team-wide replay. Hash-key strategy: normalized request hash.

R-H5. **SDKs as a real engineering investment.** H8 (Python), H9 (TypeScript), H10 (Go, v2.x). Idiomatic, transparent, lightweight. Wrap not replace existing provider SDKs. Story-only level requirements: don't lock customers in via the SDK — the gateway must remain useful via raw HTTP for the long tail of languages.

R-H6. **Self-service application registration.** H7 — developers create apps, get credentials, view usage, no tickets to platform. Admin UI feature backed by control-plane APIs. Authorization comes from RBAC (A7).

R-H7. **Local dev experience.** H11 — gateway runs as a sidecar locally, transparent to the application. Same binary as production, smaller footprint, no auth required for localhost-only mode. Critical for adoption: developers won't use the gateway for testing if running it locally is a chore.

**Technical considerations and issues:**

- *VCR cassette format is forever.* Once customers have committed cassettes to their repos, format changes break their tests. Design the format with extension in mind from day one. Versioning every cassette; gateway can read older formats.
- *Streaming replay must be byte-exact.* If the application's parser depends on specific chunk boundaries (some do, badly), small differences break tests. Cassettes must record chunk boundaries faithfully and replay them with timing close enough to live (we don't reproduce the exact wall-clock gaps; we do reproduce the order and contents).
- *SDK ergonomics versus provider-SDK fidelity.* Customers want minimal changes from `anthropic.Anthropic()` to the wrapped version. Implementation pattern: monkey-patch or thin-wrap, not re-implement. This locks us to provider SDK behavior; when Anthropic ships a new feature in their SDK, we want it to flow through with zero work. Tradeoff: when their SDK has a bug, we inherit it.
- *Local dev mode security.* When running locally, the gateway needs sane defaults — no auth required for localhost — but must not allow this in production accidentally. Detection should be explicit (env var, config flag), not implicit (binding address).

### 5.9 Operations and deployment (stories I1-I15)

**What the stories collectively demand:**

R-I1. **Helm-chart-shipped Kubernetes deployment.** I1 — reproducible, documented, sane defaults. The default Helm install spins up the gateway plus PG and CH (or expects external instances), an admin UI deployment, and the necessary services and ingress. Customers with existing PG/CH bring their own.

R-I2. **Hot config reload without in-flight loss.** I2 — config and policy and key changes take effect without restart. Already analyzed in §5.3 (budgets) and §5.5 (rewrites). Architecturally: a config service that the data plane subscribes to, with atomic chain-rebuild semantics and graceful in-flight handover.

R-I3. **GitOps-friendly config (I3).** Three-tier source-of-truth model documented in §7.6 (Configuration model in the architecture section). The config plane reads from Git (declarative source), reconciles with runtime state, and presents a unified view via the UI (which can override Git for runtime exceptions, with explicit pinning).

R-I4. **Multi-tenancy as first-class (I5).** Every storage row, every config object, every audit entry tags by tenant. Cross-tenant queries explicitly require admin permissions. This is not a v2.0 feature to add later; it's a foundational data model commitment.

R-I5. **Air-gap deployment (I6).** No telemetry phoning home, no auto-update, locally-mirrored container registries. v2.0 must work in disconnected environments. This is a discipline (every dependency on an external service must be documentable and overridable) more than a feature.

R-I6. **mTLS, KMS integration (I7, I8).** For internal service-to-service connections within the gateway deployment, and for secret storage at rest. KMS integration via standard cloud APIs (AWS KMS, GCP KMS, Azure Key Vault) plus HashiCorp Vault for on-prem.

R-I7. **Multi-cluster federation (I12).** Single control plane, multiple data plane clusters. v2.x. Architecturally: the control plane becomes the source of truth for config and identity across clusters; each data plane cluster has its own request-path-local cache. Cross-cluster spend aggregation happens in CH (which is itself federated or aggregated).

R-I8. **Plugin artifact signing (I14, I15).** Hot plugin loading from signed `.so` artifacts. v2.x for the loading itself; v2.0 ships the signing infra so artifacts produced now are verifiable later.

**Technical considerations and issues:**

- *Default Helm chart trade-offs.* If we ship PG and CH inside the chart, customers can `helm install` and have a working gateway. But running stateful services inside a Helm chart is not what serious enterprises do — they want managed PG (RDS, Cloud SQL) and managed or operator-deployed CH. Solution: two Helm charts. One "all-in-one" for evaluation; one "production" that requires external PG and CH.
- *Hot reload with in-flight handover is non-trivial.* The pattern is: build new chain, atomically swap listener pointer, drain old chain. Tower supports this but requires care with `tower::Service` lifetimes. Engineering risk; budget for it.
- *Air-gap means our own dependencies must be vendorable.* No phone-home means no license servers, no telemetry, no opportunistic updates. Customers running in air-gap want our container images mirrored to their internal registry and our Helm chart pointing at their mirror. Build pipeline must produce releases that are mirrorable without modification.
- *KMS abstraction is messy.* Every cloud's KMS is slightly different. AWS KMS uses envelope encryption with KMS key IDs; GCP uses KMS key paths; Azure uses Key Vault URLs; Vault uses transit secrets engine. Abstract via a `SecretBackend` trait; ship implementations for the four; let customers implement their own.

### 5.10 Session-level controls (stories J1-J5)

**What the stories collectively demand:**

R-J1. **Session identity is request metadata, not a separate concept.** J1 — sessions are identified by IDs propagated via headers (or JWT claims, or framework conventions). The gateway recognizes the convention and tags every Inference with the session ID. No special "session API"; sessions are an attribute of inferences.

R-J2. **Session-scoped real-time state.** J2 (kill on exceed) requires fast read-and-update of session totals on every request. Same store as §5.3 R-C6 — Redis or PG with appropriate indexing, separate from CH.

R-J3. **Tool-call governance per session.** J3 — restrict which tools an agent session may invoke. This requires inspecting tool-use content in requests and tool-result content in responses. Plugin sits in both directions of the chain. v2.x.

R-J4. **Session-shaped observability.** J4 — same data model commitments as G6, with session_id as the relationship key.

**Technical considerations and issues:**

- *Session identification is a contract with the application.* If the application doesn't send session IDs, sessions don't exist for the gateway. We provide SDK helpers and document conventions for popular frameworks (LangGraph, OpenAI Agents SDK, Anthropic Agent SDK), but we can't force adoption.
- *Mid-session kill propagation.* When session budget is exceeded mid-stream of request K, we terminate that request. But what about request K+1 already in flight in another agent worker? The kill signal must propagate to all gateway pods in seconds. Same machinery as A6 revocation propagation.
- *Session retention.* Sessions can run for hours (long agent runs). Their working state (running token total) needs to be retained at least that long. Default retention: 24 hours of inactivity, configurable per tenant.

### 5.11 Compliance and EU AI Act (stories K1-K7)

**What the stories collectively demand:**

R-K1. **Tamper-evident audit (K1).** Already covered in §5.7 R-G5.

R-K2. **Data residency (K2).** Per-tenant configuration that restricts routing to providers in specific regions. The routing plugin consults the tenant's data-residency config and refuses (or fails-closed) requests to providers/regions outside the allowed set. Architecturally: a routing constraint plugin, with config-driven enforcement.

R-K3. **Right-to-deletion (K3).** Customer can delete all data for a user/session within a retention SLA (typically 30 days for GDPR). Implementation: a deletion job that removes from PG and CH, plus invalidates cassettes. Emit a deletion certificate for auditors.

R-K4. **Configurable retention (K4).** Per-data-class (payloads, traces, audit log) and per-tenant retention windows. Implementation: scheduled jobs in CH that delete partitions older than retention. Audit log retention is typically longer (regulatory) — separate policy.

R-K5. **Risk classification (K5).** Tag requests/sessions with EU AI Act risk tier (high-risk, limited-risk, minimal-risk). Customer-defined; the gateway logs it. Compliance events emitted on tagged requests for downstream auditor reports. v2.x.

R-K6. **Right-to-explanation (K6, K7).** For high-risk AI Act systems, expose decision provenance: which model, which prompt version, which routing decision. The trace already contains this; the explanation feature is a query/UI on top. v2.x.

**Technical considerations and issues:**

- *EU AI Act enforcement starts August 2026.* Customers are evaluating gateways on AI Act readiness now. K1-K4 (audit, residency, deletion, retention) must be solid in v2.0. K5-K7 (explicit AI Act instruments) can be v2.x because customers can satisfy the obligations with the v2.0 primitives — they just don't get the friendly explainers and reports.
- *Right-to-deletion has correctness pitfalls.* Deleting a user's data must include cassettes they recorded, audit log entries about them (or the audit log retains a redacted record per regulations), spend ledger entries (or summarized to preserve totals while removing PII), and OTel exports already shipped to the customer's observability stack (we can't delete those — document the boundary).
- *Data residency interacts with fallback.* If a tenant's config says EU-only and the EU provider fails, what happens? Fail closed (no fallback to non-EU) is safer; the customer made the policy choice. Configurable per tenant.
- *Compliance work takes more time than engineers estimate.* Document control boundaries explicitly in v2.0 so customers' compliance teams can map them to their controls. This isn't engineering polish; it's procurement-gate work.

### 5.12 Migration from v1 (stories L1-L4)

**What the stories collectively demand:**

R-L1. **Documented migration path from v1 to v2 (L1).** Config schema differences enumerated, behavioral differences explained, breaking changes called out. No data migration required (per §1).

R-L2. **Side-by-side operation (L2).** v1 and v2 can run concurrently during transition. Customer can route some traffic to each. Implementation: this is mostly an operational concern (customers run both), but the docs and migration playbook (L4) must explicitly support it.

R-L3. **v1 deprecation timeline (L3).** Communicated to customers, with security patch support window. Operational concern; doc it.

R-L4. **Per-customer migration playbook (L4).** For each significant v1 customer, a concrete plan: which v1 features they use, what the v2 equivalent is, what breaks, what gets better.

**Technical considerations and issues:**

- *No data migration is a strong commitment.* It means v2 starts each customer fresh: empty CH, empty PG. Their v1 traces and feedback data stay in v1. Document that explicitly so no one is surprised.
- *Some v1 features have no v2 equivalent in v2.0.* Templates, optimization recipes, the deeper experimentation framework — v2.0 doesn't ship these. v1 customers using them keep using v1 until v2.x adds the equivalents (or until they migrate off).
- *The migration playbook for v1 customers is sales work as much as engineering.* Each customer has a specific config and use case. Estimate one engineering-day of consulting per significant v1 customer for migration.

### 5.13 Attribution and tagging (stories M1-M11)

**What the stories collectively demand:**

R-M1. **Identity-for-auth and identity-for-attribution are different concerns.** R-A1 to R-A9 cover authentication and access ("who is calling, what can they do"). R-M covers attribution ("what should this spend be charged to"). Both attach to every request, but they're answering different questions, populated by different sources, and queried for different purposes. The architecture treats them as separate columns on the Inference row, not as conflated fields.

R-M2. **Tags are the primary attribution mechanism, sitting alongside the fixed hierarchy.** The fixed hierarchy in R-A4 (org → team → user/app) handles core organizational dimensions that drive RBAC and budget enforcement. Tags handle the orthogonal dimensions: environment, cost_center, application, feature, project, business_line, customer_id (for B2B), and any customer-specific dimensions. Per FOCUS spec and FinOps Foundation guidance, this is the cross-industry pattern; we adopt it.

R-M3. **Tags attach at three points.** Virtual-key-level tags (set when the key is issued; flow with every request using that key — M8). Request-level tags (sent on a specific request via header or body field, override key-level for the same key — M8). Server-side tags (added by the gateway based on the request, e.g., `model_family`, `provider`, `environment` derived from the route). All three sources merge onto the Inference row.

R-M4. **Customer-defined tag taxonomy with optional enforcement (M2, M3, M7).** Customers configure which tag keys are recognized, allowed values, and whether each is required. Required-tag enforcement runs at request time — missing tags either reject the request or apply default values per policy. Tag taxonomy lives in the control plane and is hot-reloadable.

R-M5. **Tag-based queries and budgets (M4, M5).** Reports and dashboards group by any tag key with drill-down. Budgets can be defined at any tag combination ("$10K/month for `feature=customer-chat` across all teams"), not just hierarchy levels. The query patterns require tag indexing in the spend ledger; storage decisions in §7 (R-C4) need to account for this.

R-M6. **Tags solve the "Claude Code at scale" attribution problem (M10).** Engineering teams using Claude Code want to slice spend by sub-team, business line, individual developer, and active project simultaneously. Forcing all of these into a fixed hierarchy doesn't work — they're orthogonal. With tags, a single virtual key (per developer via JWT mapping, R-A8) carries `business_line=infra`, `sub_team=platform`, `project=v2-gateway`, and the developer's `user_id` is in the hierarchy. Reports slice by any combination; no schema changes needed when org structure shifts.

R-M7. **Virtual tagging for historical re-attribution (M6).** When org structure changes mid-quarter (team renamed, members reorganized, cost center merged), customers want to re-attribute historical spend to the new structure without modifying the original Inference rows. Implementation: a separate "virtual tags" table that maps `(time_range, source_tag, target_tag)` and is applied at query time as a join. Inference rows stay immutable; reporting reflects current structure. v2.x.

R-M8. **Some tags trigger compliance behavior (M11).** Specific tag keys (`pii_class`, `data_residency`, `ai_act_risk`) aren't just for attribution — they drive routing constraints, retention policy, audit verbosity. The tag plugin must integrate with compliance plugins (K2, K3, K4) so a tag value can have downstream policy effect. v2.x for the integration; v2.0 stores the tags faithfully.

**Technical considerations and issues:**

- *Tag cardinality is the storage and query trap.* Customers will set tags like `request_id` or `session_id` per-request, accidentally creating millions of unique values for a single tag key. The spend ledger schema must handle high-cardinality tags efficiently (ClickHouse `Map(String, String)` columns work; PG JSONB with GIN indices works); query performance degrades nonlinearly with cardinality. Document a soft cap (e.g., warn at 100K unique values per tag key) and provide tools to detect runaway cardinality.
- *Tag enforcement on the request path adds latency.* M3 (required-tag enforcement) runs on every request. Implementation: a fast in-pod cache of the tag taxonomy, a hash-based lookup. <100μs target for the whole tag validation step.
- *Tag governance is an organizational problem, not just a technical one.* The FinOps Foundation literature is clear: 90%+ tag coverage requires sustained governance work by platform teams. We provide the tools (M9 — coverage reporting); customers do the work. Don't promise more than that.
- *Reserved vs customer tag namespaces.* Server-side tags (`tz:model`, `tz:provider`, `tz:cache_status`) are namespaced under `tz:` so customer tags don't collide. Customers can read these but not set them. Document the namespace contract.
- *Tag-based budgets (M5) are operationally complex.* "Budget $10K/month for `feature=customer-chat`" requires summing spend across all requests carrying that tag value, in real time, with the same CP-RT latency budget as hierarchical budgets (R-C2). Architecture is the same (cached snapshots, pub/sub invalidation); the indexing in the fast store needs to support tag-based aggregation. v2.x for the implementation; v2.0 supports the data model.
- *Multi-tenancy and tags interact carefully.* Tag keys defined by tenant A must not be visible to tenant B. The tag taxonomy is per-tenant, queries are tenant-scoped, and dashboards never leak across tenants. Standard isolation discipline applies.
- *The "hierarchy vs tags" question will recur.* Customers and prospects will ask "can we have 5-level org structures?" Push back. Tags solve almost every case where customers think they want more hierarchy. The fixed hierarchy is fixed because it's load-bearing for budgets and RBAC; tags are flexible because they're not. Explain the pattern and most customers accept it.

---

## 6. Design philosophy

The principles that prevent v2 from regressing into v1.

### 6.1 Foundation + plugins, additive not modifying

A super-strong, deliberately small foundation. Every capability beyond it is a plugin the customer opts into. Plugins add behavior; they do not change the foundation. Customers who don't want a feature don't pay its cost — in install complexity, in operational burden, in mental model.

The implementation is detailed in §8 (the plugin implementation model). Briefly: tower-style composition for in-tree plugins, dynamic library loading for out-of-tree plugins shipped by us, WASM (proxy-wasm) for customer-supplied logic. Three tiers, one trait, unified config surface.

This is the architectural commitment that prevents the v1 trap. v1 had every capability in the same monolith with the same opinions. v2 has a small core that knows how to proxy traffic, and everything else is a plugin — including most of what we ship in v2.0.

### 6.2 Self-host first, no managed offering in v2.0

Customers we want all run the data plane themselves. Data residency, network topology, trust posture, compliance — they need it inside their environment. The product is the OSS gateway plus enterprise distribution.

Managed control plane is a future product. Not v2.0. Designing for it now means: nothing in the data plane ever phones home, no telemetry leaves the customer's environment without opt-in, no licensing handshake to an external service. Air-gap is a first-class deployment mode tested in CI.

### 6.3 Gateway before AI

Get the gateway right first. Cost. Policies. Credentials. Observability. CI. These are the table stakes. AI-specific value (evals, canaries, function configuration, optimization) is additive in v2.x, not gating in v2.0. v1 had all the pillars but the gateway one was the weakest; v2 makes it the strongest, then layers the AI infrastructure back on as customers grow into it.

### 6.4 Platform-engineer vocabulary

A/B tests, eval sets, canaries, deployments, rollback, drift detection. Not rollouts, experiments, policies-in-the-RL-sense, optimization-recipes. The buyer is a platform engineer. We speak their language.

### 6.5 Production install only

No SQLite default, no DuckDB embedded, no "single binary for evaluation." Customers we want already operate Postgres and a column store at scale. Assuming otherwise is condescending and produces an architecture that's wrong for the buyer. The install is a production install. It has dependencies. It is documented, automated via Helm, and reproducible — but it is not pretending to be lightweight.

### 6.6 Breaking changes welcome

v1 → v2 is a refoundation. There is no data migration. Config migration only. v1 customers who want v2 install fresh and reconfigure. This was a deliberate decision; the alternative — preserving v1's data model and config schema — would have prevented v2 from fixing the architectural mistakes that caused v2 in the first place.

### 6.7 Function abstraction as data model, function configuration as opt-in

Every call to the gateway is an `Inference`. Internally, every Inference belongs to a function — the function is "passthrough to provider X" by default for direct model calls. Customers who define explicit functions get the v1 power: variants, prompt templates, fallbacks via routing, A/B tests, evaluations. Customers who don't never have to. v1 already supported direct model calls (`model_name="openai::gpt-4o-mini"`); v2's job is to make the docs, examples, and first-touch experience reflect this clearly. The function configuration is an escalation, not a gate.

### 6.8 Testability and dogfooding as architectural commitments

Every component in §7.1 declares how it's tested and how we dogfood it. Both columns are non-optional.

**Testability** means a component can be exercised in isolation with deterministic inputs and outputs. Pure functions are unit-tested; stateful subsystems boot in test fixtures with mocked dependencies; integration paths are property-tested. The plugin chain itself is the most aggressively tested component: composition order, hot reload semantics, error propagation, and backpressure are all property-tested because every plugin assumes them.

**Dogfooding** means we use the component ourselves in production for our own work. Stronger than testing: we feel the pain when something is bad. The canonical example is C-VCR — TensorZero's CI uses TensorZero VCR. If our own LLM tests aren't deterministic, we can't ship; that pressure is what made v1's CI failure visible and what makes v2's VCR a real product. The same logic applies to every other component: our gateway runs in front of our own LLM calls, our admin UI shows our own usage, our budgets enforce our own spend, our SDKs are imported by our own internal projects.

Components that we *can't* dogfood (air-gap deployment for example) get extra attention in CI and customer validation, because we can't catch the bugs ourselves. Those components are flagged explicitly in §7.1.

**Discipline check.** When evaluating any new component or feature, ask: "Can we use this ourselves day one?" If no, ask why and whether the design can change to make dogfooding possible. Components that can't be dogfooded by us are probably also opaque to customers — they're failing the same usability test from a different direction.


---

## 7. Proposed architecture

Given the requirements derived in §5, this section proposes a concrete architecture. Every commitment here traces back to specific requirements: when reviewing this section, ask "which §5 requirement does this satisfy?" — if the answer isn't clear, the commitment is unmotivated and should be cut or justified.

### 7.1 Component map

The architecture is a closed set of components, each with a stable ID. Phases of the roadmap deliver specific components. Reordering components reorders the roadmap. Every story tag in §4 maps to one or more components here; every component traces back to specific stories and §5 requirements.

This is the bridge between "we have a story catalog" and "phase N delivers what." Without it, phases are abstract; with it, "phase 1 delivers C-INGRESS, C-PCHAIN, C-IDENTITY, C-CFG, C-TELE, C-PG, C-CH, C-SDK-PY" is a contract.

#### Component classification

Every component has a tier:

- **Tier 1 (core)** — compile-time, mandatory, in the request path. The foundation. Cannot be disabled.
- **Tier 2 (in-tree plugin)** — compile-time, config-toggleable. Most v2.0 features ship here.
- **Tier 3 (dynamic plugin)** — runtime-loadable, signed artifacts (Tier 3a) or WASM (Tier 3b). v2.x.
- **Tier 0 (external dependency)** — not ours, but part of the system (Postgres, ClickHouse, KMS, IdP).
- **Tier S (shared / cross-cutting)** — subsystems that span multiple tiers (audit, identity).

#### The components

Each component lists ID, name, tier, tags it serves, dependencies, and how it's tested and dogfooded.

##### Data plane components (in the request path)

| ID | Name | Tier | Tags | Depends on | Testability |
|----|------|------|------|------------|-------------|
| **C-INGRESS** | Ingress (TLS, HTTP/2 framing, listener) | 1 | `DP` | — | Unit + load-tested at p99 sub-ms; **dogfood**: gateway in front of all our own LLM calls. |
| **C-PCHAIN** | Plugin chain (tower-based composition, ordering, hot-reload) | 1 | all `DP` tags | C-CFG | Property-tested for plugin composition correctness; **dogfood**: all internal plugins use this surface. |
| **C-IDENTITY** | Identity resolution for *authentication* — virtual key → org/team/user via fixed hierarchy (R-A4). Does NOT handle attribution metadata; that's C-TAGS. | 1 | `IDENTITY` | C-PG, C-CACHE | Unit-tested per auth method (JWT, mTLS, API key, JWT-claim mapping); **dogfood**: our team uses workspace-scoped keys via SSO. |
| **C-TAGS** | Attribution metadata — tag taxonomy storage, validation, enforcement (R-M2 to R-M4). Tags merge from virtual-key, request, and server-side sources onto every Inference row. | 2 (plugin) | `ATTRIBUTION,COST` | C-CFG, C-CH | Tag-merge correctness property-tested; cardinality-explosion tests; **dogfood**: our spend reports rely on our own tag taxonomy. |
| **C-AUTHZ** | Real-time authorization (model access, revocation) | 2 (plugin) | `ACCESS` | C-IDENTITY, C-CP | CP-RT cache invalidation explicitly tested; **dogfood**: revoke our own dev keys to verify. |
| **C-RATE** | Rate limiting (tokens, dollars, requests, time windows) | 2 (plugin) | `COST,POLICY` | C-IDENTITY, C-FAST | Property-tested under concurrent load; **dogfood**: our internal usage is rate-limited by this. |
| **C-BUDGET** | Hierarchical budget enforcement | 2 (plugin) | `COST,POLICY,SESSION` | C-RATE, C-FAST, C-CP | Threshold semantics property-tested; **dogfood**: our team has a real budget enforced by this. |
| **C-ROUTE** | Routing (provider/model selection, allow/deny lists) | 1 | `ROUTING` | C-CFG | Unit-tested per routing rule type; **dogfood**: our calls are routed via this. |
| **C-XLATE** | Schema translation (passthrough, native, translation modes) | 1 | `ROUTING` | C-ROUTE | Property-tested with provider response corpora; **dogfood**: our CI tests translation pairs end-to-end. |
| **C-FAIL** | Fallback and retry logic, circuit breaker state | 2 (plugin) | `RELIABILITY` | C-XLATE, C-POOL | Chaos-tested with simulated upstream failures; **dogfood**: our prod calls survive provider outages via this. |
| **C-POOL** | Upstream connection pool (per-provider, per-key health-aware) | 1 | `ROUTING,PERF` | — | Load-tested for connection reuse; **dogfood**: every outbound LLM call uses this. |
| **C-REWRITE** | Request/response rewrite (header injection, model rewrite, system prompt) | 2 (plugin) | `POLICY` | C-PCHAIN | Unit-tested with golden inputs/outputs; **dogfood**: we use it for our own internal header policies. |
| **C-GUARD** | Guardrails (PII, output filter, streaming inspection) | 2 (plugin) | `SAFETY` | C-PCHAIN | Streaming-window correctness property-tested; **dogfood**: applied to our own developer LLM calls. |
| **C-CALLOUT** | External HTTP callout (ext_authz pattern for guardrails/policy) | 2 (plugin) | `SAFETY,POLICY` | C-PCHAIN | Timeout and fail-mode semantics tested; **dogfood**: we run a Lakera-equivalent against our calls. |
| **C-CACHE** | Exact-match cache, streaming-aware replay | 2 (plugin) | `PERF` | C-FAST | Cache-key normalization property-tested; **dogfood**: our CI exploits cache for repeated test runs. |
| **C-VCR** | VCR record/replay mode handling | 2 (plugin) | `DEVX` | C-PCHAIN, C-CASS | Mode dispatch property-tested; **dogfood**: TensorZero CI uses TensorZero VCR. This is the canonical dogfood story. |
| **C-SESSION** | Session identification, real-time session state | 2 (plugin) | `SESSION` | C-IDENTITY, C-FAST | Session boundary correctness tested; **dogfood**: agent runs in our internal tools tracked by this. |
| **C-TELE** | Telemetry emission (OTel spans, metrics, structured logs) | 1 | `OBS` | C-CH | Span-shape property-tested against OTel GenAI conventions; **dogfood**: our own observability stack consumes this. |
| **C-AUDIT** | Audit log emitter (tamper-evident, hash-chained) | 1 | `OBS,COMPLIANCE` | C-PG | Tamper-evidence integrity tested; **dogfood**: our admin actions are audited by this. |

##### Control plane components (out of request path, async)

| ID | Name | Tier | Tags | Depends on | Testability |
|----|------|------|------|------------|-------------|
| **C-CFG** | Config service (Git reconciliation, hot reload, three-tier source-of-truth) | 1 | `OPS` | C-PG | Reconciliation logic property-tested; **dogfood**: our gateway config lives in our own GitOps repo. |
| **C-CP** | Control plane API (decisions for CP-RT plugins, async ops) | 1 | `IDENTITY,ACCESS,COST,SESSION` | C-PG, C-CH | Latency budget < 5ms p99 enforced in CI; **dogfood**: our gateway pods consume our own control plane. |
| **C-VAULT** | Credential vault (provider keys, virtual keys, rotation) | 1 | `IDENTITY` | C-PG, C-KMS | Access patterns audited; **dogfood**: our provider keys are stored here. |
| **C-IDP** | IdP integration (SCIM provisioning, SAML/OIDC SSO) | 2 (plugin) | `IDENTITY` | C-VAULT | Mock IdP integration tests; **dogfood**: our team's identity comes from our own IdP via SCIM. |
| **C-RBAC** | RBAC engine (admin operations, role hierarchy) | 1 | `ACCESS` | C-IDENTITY | Permission decision matrix exhaustively tested; **dogfood**: our admin team uses RBAC for itself. |
| **C-SPEND** | Spend ledger (cost calculation, attribution, rollup) | 1 | `COST,OBS` | C-CH | Pricing-version replay correctness tested; **dogfood**: our billing dashboard reads this. |
| **C-PRICING** | Pricing config (versioned, hot-reloadable) | 1 | `COST` | C-CFG | Version timestamp semantics tested; **dogfood**: pricing for our own calls calculated from this. |
| **C-CASS** | Cassette storage (recording, lookup, replay reconstruction) | 1 | `DEVX` | C-CH (or local FS) | Roundtrip property-tested for streaming responses; **dogfood**: our CI cassettes live here. |
| **C-PREG** | Plugin registry (compile-time chain assembly, dynamic load) | 1 | (cross-cutting) | C-CFG | Plugin compatibility ABI tested; **dogfood**: every plugin loaded through this. |
| **C-RETN** | Retention enforcer (data deletion per policy and compliance) | 2 (plugin) | `COMPLIANCE` | C-CH, C-PG | Deletion correctness tested with fixture data; **dogfood**: our own data subject to retention. |

##### Storage and infrastructure (Tier 0 + Tier S)

| ID | Name | Tier | Tags | Depends on | Testability |
|----|------|------|------------|------------|-------------|
| **C-PG** | Postgres (config, identity, audit, hierarchical entities) | 0 | (foundational) | — | Schema migrations tested in CI; **dogfood**: our internal deployment uses PG. |
| **C-CH** | ClickHouse (telemetry, spend ledger, traces, cassettes if shared) | 0 | (foundational) | — | Schema and query patterns tested in CI; **dogfood**: our own CH cluster consumes telemetry. |
| **C-FAST** | Fast in-memory store (Redis/Valkey or in-pod LRU) for budgets, sessions, cache | 0 | (foundational) | — | Concurrency correctness tested; **dogfood**: our own gateway pods use this. |
| **C-KMS** | KMS / Vault integration (secrets at rest) | 0 | `COMPLIANCE` | — | Backend abstraction tested with multiple impls; **dogfood**: our own keys in our own KMS. |

##### Customer-facing components (outside the gateway process)

| ID | Name | Tier | Tags | Depends on | Testability |
|----|------|------|------------|------------|-------------|
| **C-SDK-PY** | Python SDK (passthrough, VCR, runs, app credentials) | 1 | `DEVX,SDK` | C-INGRESS | SDK behavior tested against gateway; **dogfood**: every TensorZero internal Python project uses this SDK. |
| **C-SDK-TS** | TypeScript SDK (parity with Python) | 1 | `DEVX,SDK` | C-INGRESS | Same as Python; **dogfood**: our internal TS code uses this. |
| **C-ADMIN** | Admin UI (FinOps dashboards, app registration, audit search) | 1 | `OPS,DEVX` | C-CP | Component-tested with mocked CP; **dogfood**: our team uses the admin UI for our own usage. |
| **C-HELM** | Helm chart (Kubernetes deployment, all-in-one + production variants) | 1 | `OPS` | (all gateway components) | CI deploys to ephemeral cluster on every PR; **dogfood**: our internal deployment uses our own Helm chart. |
| **C-AGAP** | Air-gap deployment artifacts (mirrored images, offline docs) | 1 | `OPS,COMPLIANCE` | C-HELM | Air-gap install tested in disconnected environment; **dogfood**: at least one internal env runs air-gapped. |

#### Component count

- **Tier 1 (core, mandatory)**: 18 components
- **Tier 2 (in-tree plugins)**: 11 components
- **Tier 3 (dynamic plugins)**: 0 in v2.0 (architecture supports them)
- **Tier 0 (external)**: 4
- **Tier S / cross-cutting**: implicit (audit, identity span tiers)

Roughly 35 named components for v2.0. Every story in §4 traces to one or more. Every requirement in §5 traces to one or more. Every phase in §9 is defined as "deliver these component IDs."

### 7.2 C4 component diagrams

Two diagrams. The first is the system context (what TensorZero looks like in the customer's environment). The second is the gateway's internal component layout. Both render in mermaid; both should be in the doc inline so they're updated alongside changes.

#### System context (C4 Container)

```mermaid
C4Context
    title TensorZero v2 — System Context

    Person(dev, "Developer", "Writes apps that call LLMs<br/>via TensorZero SDK")
    Person(platform, "Platform Engineer", "Configures gateway,<br/>monitors usage")
    Person(finance, "Finance / FinOps", "Reads dashboards,<br/>sets budgets")

    System_Boundary(tz, "TensorZero v2 Deployment") {
        Container(gw, "Data Plane", "Rust, N≥2 replicas", "Request path: routes,<br/>authenticates, governs.<br/>Stateless except local caches.")
        Container(cp, "Control Plane", "Rust, multi-replica", "Config, identity, budgets,<br/>plugin registry,<br/>CP-RT decisions via gRPC")
        Container(ui, "Admin UI", "TypeScript", "FinOps dashboards,<br/>app registration, audit")
        ContainerDb(pg, "Postgres (HA)", "PG", "Config, identity, audit log,<br/>hierarchical entities.<br/>Customer-managed HA.")
        ContainerDb(ch, "ClickHouse (HA)", "CH", "Telemetry, spend ledger,<br/>traces, cassettes.<br/>Customer-managed HA.")
        ContainerDb(fast, "Fast Store (HA)", "Redis/Valkey", "Budgets, sessions, cache.<br/>Customer-managed HA.")
    }

    System_Ext(idp, "Customer IdP", "Okta / Entra / Workspace")
    System_Ext(kms, "Customer KMS", "AWS KMS / Vault / etc.")
    System_Ext(otel, "Customer OTel Stack", "Datadog / Grafana / Honeycomb")
    System_Ext(prov, "LLM Providers", "Anthropic, OpenAI, Bedrock, Vertex,<br/>self-hosted models")

    Rel(dev, gw, "LLM API calls", "HTTPS, OpenAI/Anthropic/native shapes")
    Rel(platform, ui, "Configures, monitors")
    Rel(finance, ui, "Reads dashboards")

    Rel(gw, prov, "Forwards LLM requests", "HTTPS")
    Rel(gw, pg, "Reads config", "SQL")
    Rel(gw, ch, "Writes telemetry", "TCP")
    Rel(gw, fast, "Budgets, sessions")
    Rel(gw, cp, "CP-RT decisions (cached)", "gRPC")

    Rel(cp, idp, "SCIM, SAML/OIDC")
    Rel(cp, kms, "Secrets at rest")
    Rel(cp, pg, "Config, identity")
    Rel(ui, cp, "Admin API", "HTTPS")
    Rel(gw, otel, "Spans + metrics", "OTLP")

    UpdateLayoutConfig($c4ShapeInRow="3", $c4BoundaryInRow="2")
```

#### Gateway internals (C4 Component)

```mermaid
C4Component
    title TensorZero v2 — Gateway Internal Components

    Container_Boundary(gw, "Gateway Process") {
        Component(ingress, "C-INGRESS", "Rust / hyper", "TLS termination,<br/>HTTP/2 framing")
        Component(pchain, "C-PCHAIN", "Rust / tower", "Plugin chain composition,<br/>ordering, hot reload")

        Component_Boundary(t1, "Tier 1 — Core (mandatory)") {
            Component(identity, "C-IDENTITY", "Rust", "Virtual key →<br/>tenant/app/user")
            Component(route, "C-ROUTE", "Rust", "Provider/model selection,<br/>allow/deny lists")
            Component(xlate, "C-XLATE", "Rust", "Passthrough / native /<br/>translation modes")
            Component(pool, "C-POOL", "Rust / deadpool", "Upstream connection pool,<br/>health-aware")
            Component(tele, "C-TELE", "Rust / OTel", "Span and metric emission")
            Component(audit, "C-AUDIT", "Rust", "Tamper-evident audit log")
        }

        Component_Boundary(t2, "Tier 2 — In-tree plugins (config-toggleable)") {
            Component(authz, "C-AUTHZ", "Rust", "Real-time authorization,<br/>revocation")
            Component(rate, "C-RATE", "Rust", "Rate limiting<br/>(tokens, $, requests)")
            Component(budget, "C-BUDGET", "Rust", "Hierarchical budget<br/>enforcement")
            Component(fail, "C-FAIL", "Rust", "Fallback, retry,<br/>circuit breaker")
            Component(rewrite, "C-REWRITE", "Rust", "Request/response<br/>manipulation")
            Component(guard, "C-GUARD", "Rust", "Streaming-aware<br/>guardrails")
            Component(callout, "C-CALLOUT", "Rust", "External HTTP callout<br/>(ext_authz)")
            Component(cache, "C-CACHE", "Rust", "Exact-match cache,<br/>streaming replay")
            Component(vcr, "C-VCR", "Rust", "Record/replay mode")
            Component(session, "C-SESSION", "Rust", "Session identification,<br/>real-time state")
        }
    }

    ContainerDb_Ext(pg, "Postgres")
    ContainerDb_Ext(ch, "ClickHouse")
    ContainerDb_Ext(fast, "Fast Store")
    Container_Ext(cp, "Control Plane")
    System_Ext(prov, "Upstream LLM Providers")

    Rel(ingress, pchain, "request")
    Rel(pchain, identity, "")
    Rel(pchain, authz, "")
    Rel(pchain, rate, "")
    Rel(pchain, budget, "")
    Rel(pchain, route, "")
    Rel(pchain, xlate, "")
    Rel(pchain, fail, "")
    Rel(pchain, rewrite, "")
    Rel(pchain, guard, "")
    Rel(pchain, callout, "")
    Rel(pchain, cache, "")
    Rel(pchain, vcr, "")
    Rel(pchain, session, "")
    Rel(pchain, pool, "")
    Rel(pool, prov, "HTTPS")
    Rel(pchain, tele, "spans, metrics")
    Rel(pchain, audit, "audit events")

    Rel(identity, pg, "")
    Rel(identity, fast, "cache")
    Rel(authz, cp, "CP-RT")
    Rel(rate, fast, "")
    Rel(budget, fast, "")
    Rel(budget, cp, "CP-RT")
    Rel(session, fast, "")
    Rel(callout, prov, "ext_authz<br/>HTTPS")
    Rel(tele, ch, "OTLP")
    Rel(audit, pg, "")
```

The two diagrams together show the full structure. The first answers "what does the customer deploy?"; the second answers "what's inside the gateway?". Together they're the structural map that the rest of the doc references.

The four flow diagrams in §10 (D1-D4) reference these components by ID. When a story or flow says "C-XLATE handles this," the meaning is unambiguous.

### 7.3 Data plane

**hyper + tokio direct, in Rust.** No Pingora (CDN-shaped, body-aware streaming awkward). No Envoy (heavy, Wasm filter ABI awkward for streaming SSE). No agentgateway fork (LF project we don't control, commercial conflict with Solo Enterprise, OSS pace). Direct hyper/tokio with `tower` for middleware, `deadpool` for pooling, `rustls` for TLS, `wasmtime` for the Wasm escape hatch, `cel-rust` for declarative policy expressions.

Rationale recap: gateway request latency is dominated by upstream LLM inference (200ms–30s). Pingora's ~70% CPU savings are largely invisible at this latency profile. Pingora's framework opinions partially conflict with AI-shaped traffic. agentgateway team made the same call (hyper/tokio direct) and they're not idiots.

### 7.4 Resilience, HA, and graceful degradation

This section is non-negotiable. Multi-tenancy, hierarchical identity, and resilience are the three classic categories of "if you don't anticipate this, you can't bolt it on later." We anticipate it.

The commitments below shape every component in §7.1. Each component declares its HA characteristics (state location, replica safety, fail-mode under partition) as part of its design — not as a follow-up.

#### 7.4.1 Process boundary: data plane and control plane are separate

The gateway ships as **two processes** from day one. Folding them into a single binary is operationally simpler in week one and structurally wrong by month three.

**Data plane** — the request-path process. Stateless except for hot caches (identity decisions, budget snapshots, plugin chain config). Runs as N≥2 replicas behind a load balancer. Designed to lose any single replica during normal operation. Pod death during a streaming response drops that response; the client retries; nothing else is affected.

**Control plane** — the configuration, identity, audit, and decision-coordination process. Stateful (PG is its source of truth). Also multi-replica with leader election for the small set of operations that require it (config reconciliation, audit log compaction). The control plane is consulted by the data plane for CP-RT decisions (auth, budgets) via gRPC; data plane caches aggressively and degrades gracefully when the control plane is slow or unreachable.

This is the standard pattern (Envoy + Istio control plane, agentgateway + control loop, Linkerd2-proxy + linkerd2-controller). It costs a small amount of operational complexity in v2.0 in exchange for clean failure isolation: control plane outages don't kill request serving.

#### 7.4.2 Stateless-by-default principle

Every component in §7.1 declares its state classification:

- **Stateless** — no state at all. Pure transformation. Examples: C-INGRESS, C-ROUTE, C-XLATE, C-REWRITE, C-GUARD, C-PCHAIN.
- **Cached state** — local cache of authoritative data held elsewhere. Survives pod death by being rebuilt from source. Examples: C-IDENTITY (caches identity decisions), C-AUTHZ (caches RBAC decisions), C-BUDGET (caches budget snapshots), C-CFG (caches resolved config).
- **Fast-store state** — state in C-FAST (Redis/Valkey or equivalent), shared across pods. Examples: C-RATE (rate limit counters), C-SESSION (session totals).
- **Durable state** — state in C-PG or C-CH. Examples: C-VAULT (PG), C-AUDIT (PG), C-SPEND (CH), C-CASS (CH if shared).
- **Local-only-acceptable** — state that lives on a single pod and is genuinely OK to lose. Examples: C-CACHE in v2.0 (per-pod LRU; we accept lower hit rate for simpler ops). Explicitly flagged as such in §7.1 so it's a conscious choice, not a leak.

The discipline: **no component accumulates state in process memory that it can't either rebuild or lose**. Reviewing a component, the first question is "what state does it own, and what happens to that state when this pod dies?" If the answer is "it's lost and the system breaks," the component is wrongly designed.

#### 7.4.3 Multi-zone deployment is the default

The Helm chart ships with `topologySpreadConstraints` configured so data plane replicas spread across availability zones by default. Customers running in a single zone explicitly opt in to that; customers running multi-zone get the right behavior without configuration.

Components are zone-affinity-free: any pod in any zone can serve any request. The cache miss rate goes up slightly when a request crosses zones (the receiving pod may not have the identity/budget/config cached yet), but correctness is unaffected. The fast store (C-FAST) is the only component that meaningfully cares about zone topology, and that's a customer's storage-layer concern (they run Redis Cluster or ElastiCache Multi-AZ or equivalent).

Multi-region is **v2.x**, not v2.0. Multi-region introduces problems v2.0 doesn't solve: cross-region config consistency, latency-aware routing across regions, replicated audit log, regional spend ledgers. Each is real engineering. Not phase-1.

#### 7.4.4 Storage HA is delegated to the customer

We don't ship Postgres HA or ClickHouse HA. Customers run RDS Multi-AZ, Cloud SQL, ClickHouse Cloud, or their own operator-managed deployments. Our commitment: **we don't break under their HA setup**. Specifically:

- No queries that depend on a specific replica being current
- No assumption that writes are immediately readable (eventual-consistency tolerance for non-critical reads)
- Connection pools that handle replica failover gracefully
- No `LISTEN`/`NOTIFY` or other PG features that don't replicate cleanly

This is a discipline, enforced by code review and tested with chaos. The Helm chart accepts external connection strings; the all-in-one variant ships single-node PG and CH for evaluation only and is documented as not-for-production.

#### 7.4.5 Graceful degradation under failure

Every failure mode has a defined behavior. The table below is the contract; each component's design honors its row.

| Failure | Data plane behavior | Why |
|---------|---------------------|-----|
| **PG slow or unreachable** | Continue serving with cached config and cached identity decisions; reject admin operations; alert. | Config and identity are read-mostly; cache TTL bounded so stale-but-recent is acceptable. |
| **CH slow or unreachable** | Continue serving; buffer telemetry locally per pod (bounded queue, drop-oldest on overflow); replay when CH recovers; alert. | Telemetry must not block request path. Some loss under sustained outage is acceptable; document the bound. |
| **Fast store (Redis) unreachable** | Per-component fail-mode, configurable: rate-limit fails-open (let requests through, alert) or fails-closed (block, alert). Sessions degrade to per-pod tracking with a clear staleness warning. | Rate limit fail-mode is the customer's choice; defaults are documented per plugin. |
| **Control plane slow** | Use cached CP-RT decisions; refresh in background; if cache is stale beyond bound, configurable fail-mode per decision type. | Cache bound (typically 30 seconds for budgets, 10 seconds for revocations) is the upper bound on stale enforcement. |
| **Control plane unreachable** | Continue serving with stale-but-recent decisions until cache TTL expires; then per-component fail-mode. | Critical security decisions (revocation, hard budget block) fail closed; advisory decisions (soft thresholds, warnings) fail open. |
| **Single upstream provider down** | Circuit breaker trips for that provider; routes either fail (no fallback) or fall through to configured fallback (B7). | Per-route circuit-breaker state in C-FAIL. |
| **All upstream providers down** | Return 502 with informative error; do not retry until circuit breaker permits. | The gateway can't manufacture LLM responses. Fast failure is the right behavior. |
| **Gateway pod dies mid-stream** | Client sees TCP/HTTP-level disconnect; retries via SDK. | We don't promise stream-resumption across pods in v2.0; SDK-level retry covers the common case. |
| **Network partition (zone isolation)** | Each side continues serving with its own cached state; on heal, control plane reconciles config; spend ledger merges via append-only semantics. | Eventual consistency over availability for telemetry and spend. Strong consistency only for security-critical writes (audit log, credential changes). |

This table is the contract every component honors. New components must declare their row before merging.

#### 7.4.6 Per-component HA characteristics

Updating §7.1's tables: every component declares its **state classification** (per §7.4.2) and its **fail-mode** (what it does when its dependencies are unreachable). These are added as columns in the component map. Examples of how this changes specific components:

- **C-AUTHZ** — cached state (RBAC decisions), fail-closed (security-critical; deny on stale cache beyond bound)
- **C-BUDGET** — cached state (budget snapshots), fail-mode configurable per tenant (default: hard limits fail-closed, soft thresholds fail-open)
- **C-RATE** — fast-store state, fail-mode configurable (default: fail-open with alert)
- **C-CACHE** — local-only-acceptable in v2.0 (per-pod LRU); cache miss is acceptable, never blocks
- **C-VCR** — local-only-acceptable for record mode (cassette files on developer's filesystem); shared in v2.x via C-CASS in CH

The §7.1 component tables now have these columns implicitly; they should be added explicitly in a follow-up edit when component IDs stabilize.

#### 7.4.7 What this rules out

Naming the trap explicitly: certain things become impossible if we ship them, and we're not shipping them.

- **Stateful sticky sessions.** No "user X always routes to pod Y." Sessions are identified by ID and any pod can serve any request in any session. The fast store holds session state.
- **Single-replica deployments in production.** The all-in-one Helm chart variant runs single replicas for evaluation only. Production Helm chart enforces N≥2 via PodDisruptionBudget.
- **In-process secrets.** Secrets live in C-VAULT (backed by C-KMS), fetched on demand with caching. No secrets baked into pods at startup that can't be rotated without restart.
- **Hot data plane upgrades that share state.** Rolling upgrade replaces pods; new pods cold-start their caches; some cache miss latency is the cost. We don't pretend pods can hand off state to each other in-process.
- **Cross-pod consistency for non-critical state.** Two pods may have slightly different views of "current spend" within the cache TTL. We accept this; the bound is documented; the customer-visible behavior is "we may allow up to N seconds of over-spend at thresholds."

#### 7.4.8 Testing the resilience claims

Every claim in this section is a testable assertion. CI includes:

- **Chaos tests** that kill data plane pods mid-request and assert the load balancer routes around the failure within SLA.
- **Partition tests** that simulate control-plane unreachability and assert each CP-RT decision behaves per its fail-mode.
- **Storage degradation tests** that throttle PG and CH responses and assert the data plane continues serving with the documented degradations.
- **Multi-zone load tests** that verify spread constraints actually distribute traffic and that cross-zone cache misses don't violate latency budgets.

These are part of the standard CI matrix, not a separate "HA test suite" run rarely. If they regress, the build is broken.

### 7.5 Hybrid passthrough/native/translation

Three modes, configurable per route:

- **Passthrough**: bytes in, bytes out, no parsing. Application uses provider's native SDK. Gateway authenticates, routes, observes by header inspection only. The default for v2.0.
- **Native**: gateway has full understanding of the provider API and the provider supports it natively. Parses what's needed for routing/observability/policy; passes through unknown fields unchanged. New provider features ride along without breaking.
- **Translation**: gateway translates between API shapes. Three pairs in v2.0: Anthropic ↔ Bedrock (priority — explicit fallback story), OpenAI ↔ Azure OpenAI, Anthropic ↔ Vertex AI. Translation only supports fields the gateway knows about; new provider features need code changes.

Passthrough is the day-one customer experience. Translation enables fallback (B3) and provider-swap. Native sits between when we need to parse for observability or policy without losing forward-compatibility.

### 7.6 Streaming, done right

LLM streaming is the request shape that breaks naive proxies. The traps:

- No buffering — TTFT matters, buffer-then-forward defeats streaming.
- No blocking on policy decisions — partial-content reasoning required.
- Per-chunk overhead matters — 2ms × 400 chunks adds a second.
- Provider event framing is per-provider — OpenAI SSE deltas, Anthropic named events, Bedrock binary AWS event-stream. Tool calls arrive as deltas of a JSON arg string being built character-by-character.
- Backpressure has to propagate end-to-end — bounded channels at every task boundary. Observability tasks with unbounded inboxes become the leak. HTTP/2 head-of-line blocking with shared connections needs per-stream memory accounting.

The build order for streaming correctness:

1. Single-provider passthrough byte streaming. Get flow control right. Load test.
2. Schema translator as a streaming transformer. Anthropic ↔ OpenAI first, focus on tool calls. Property-test.
3. Add the second pair. Translator abstractions get tested.
4. Observability via bounded channels with drop policies. Load test again.
5. Policy hooks. Verify they can't break flow control.

Failure modes are known. Not a research project. Careful engineering with a small set of well-understood traps.

### 7.7 Data model

The single most important architectural decision in v2. Get this right; v1's reporting, billing, and observability headaches don't repeat.

**Inference is the parent.** It represents the customer's logical call — the thing they wait for, get billed for, want observability on. One Inference per `/v1/messages` or `/v1/chat/completions` request, regardless of how many provider invocations happen underneath.

**ModelInference is the child.** It represents an actual provider invocation. A single Inference may have:

- One ModelInference (the simple case)
- Two ModelInferences (a fallback — first one failed or slow, second one succeeded)
- N ModelInferences (a best-of-N — all run, aggregate or pick at the end)
- N+1 ModelInferences (a first-of-N — N+1 raced, first to return wins; cancelled others may or may not be billed)
- Multiple ModelInferences from retries

Cost, latency, token counts, status, model used — all reported at *both* levels. Inference rolls up its children automatically. Customer-facing bills, dashboards, and budgets read from Inference. Engineering-facing debugging reads from ModelInference. v1 has the names right; v2's job is making the rollup the load-bearing path that every reporting surface depends on, instead of an aggregation done ad-hoc per query.

### 7.8 Storage — PG and CH, properly layered

**Postgres** owns: configuration, identity, applications, credentials, policies, budgets-as-rules, audit log of admin actions, function definitions, plugin configurations. Relational, transactional, low-volume, schema-evolving-with-care, must-be-correct. The control plane's persistent state.

**ClickHouse** owns: Inference and ModelInference rows, token usage time series, cost ledger, observability events, request/response payloads (with retention policy), trace spans. Append-mostly, high-volume, analytical queries, tolerates eventual consistency. The data plane's emission target.

**The data plane never reads from ClickHouse on the request path.** It emits events to a fast write path (a bounded channel, drained by an ingestion task that batches into CH). It reads config from PG, cached locally with hot-reload. CH outage does not affect request serving.

**The data plane never writes to PG on the request path either.** Config is read-only at request time. Writes happen out-of-band: admin actions (PG), telemetry emission (CH ingestion path).

This is the layering that keeps the data plane stateless-ish, fast, and resilient to storage backend issues. v1's mixing of these concerns is what produced the "one too many layers" feeling.

### 7.9 Configuration model

Three-tier source-of-truth:

1. **Git is source of truth for** static infra config (provider endpoints, TLS, deployment topology), policy templates and defaults, role definitions, the *shape* of what's allowed.
2. **The runtime control plane is source of truth for** identities synced from IdP, dynamic budget adjustments within Git-defined ranges, kill-switches, ephemeral overrides with TTL, runtime state.
3. **External systems are source of truth for** secrets (Vault/KMS), users (Okta/Entra/Google Workspace).

The gateway reconciles these and presents a unified view via UI and API. Drift between Git and runtime is observable and resolvable — Git wins on next reconciliation, with explicit "pinned" overrides that survive reconciliation when an operator needs them to.

**Hot reload for everything operational.** Adding a route, changing a budget, rotating a key, flipping a kill switch — all without restart, without in-flight request loss. xDS-style underlying mechanism (Git → reconciler → control plane → data plane via streaming config), even if the user-facing surface is GitOps + UI.

**Restart only for** deployment-shape changes — binding a new port, changing storage backends, changing the gateway binary itself.

### 7.10 Plugin model (overview)

Plugins are how v2 stays small at the core and rich at the edges. Three tiers — compile-time core, in-tree plugins (compile-time, config-toggleable), and dynamic plugins (runtime-loadable) — share a single `Plugin` trait so the implementation surface is unified. Customer-supplied logic uses WASM via proxy-wasm for sandboxing.

The motivation: customers own their deployment, so adding new behavior at runtime is a major win. We can ship a new fallback strategy or translation pair as a signed `.so` artifact; customers update a `ConfigMap` reference; the gateway hot-loads the plugin on next reload. No binary upgrade, no Kubernetes rolling update, no application downtime.

The full implementation model is in §8.

### 7.11 SDK strategy

**Python first, TypeScript second.** Python because that's where the LLM dev work happens. TS because the next-largest cohort. Go and Rust as v2.x.

**Lightweight, idiomatic, transparent over the underlying provider SDKs.** The TensorZero Python SDK does not replace `anthropic` or `openai` — it wraps the call site so VCR mode, run management, app credentials, and (later) eval submission work. A developer using `anthropic.Anthropic()` should be able to swap to `tensorzero.with_provider(anthropic.Anthropic())` and get the gateway features without rewriting their code.

SDKs are notorious time sinks. SDK work is a sibling track to the gateway work in the build plan, not a side project. v1's SDKs were uneven; v2 cannot afford that.

---

## 8. Plugin implementation model

The plugin system is load-bearing. Most of v2.0 ships as plugins; the long tail of customer-specific behavior also ships as plugins. The system must therefore be both *fast enough for the hot path* and *flexible enough for runtime extension* without compromising either. This section is the concrete design.

### 8.1 The three tiers

Plugins live in three tiers. All three implement the same `Plugin` trait so the surface is unified.

**Tier 1 — Core (compile-time, mandatory, `tower::Layer`).** The foundation: identity resolution, authentication, basic routing, telemetry emission, hot config reload, audit log writes. Composed at build time into the request pipeline. Zero overhead, type-safe, cannot be disabled. Customers cannot remove these — they're "the gateway."

**Tier 2 — In-tree plugins (compile-time, config-toggleable, `tower::Layer`).** Features we ship in the v2.0 binary that customers enable/disable via config: hierarchical budgets, semantic caching, guardrail callouts, fallback routing, VCR mode, translation pairs, rate limiters. They're in our binary, statically type-checked, fast. The config decides which are added to the chain at startup. Same trait as core, just conditionally included.

**Tier 3 — Dynamic plugins (runtime, hot-loadable).** Two sub-tiers serving different audiences:

*Tier 3a — Native dynamic libraries (`libloading` + `abi_stable`).* Compiled Rust shipped as `.so` (`.dll` on Windows). Used by **us** to ship new features without forcing customers to upgrade their gateway binary. Customer pulls a signed, versioned artifact; gateway hot-loads on next config reload. Native performance, no sandbox overhead. Rust-only.

*Tier 3b — WASM via proxy-wasm (wasmtime).* Sandboxed, polyglot. Used by **customers** for their own logic — bespoke guardrails, custom routing rules, integrations with their internal services. Microseconds of overhead per call, capability-restricted host calls, panics contained. Rust SDK first-class, Go via TinyGo, AssemblyScript supported.

### 8.2 Why this split

The two-axis design ("compile-time vs runtime" and "core vs optional") solves two different problems. Tower-style compile-time composition gives us zero-overhead correctness for the hot path. Dynamic loading gives us release-cadence decoupling — we ship features, customers consume them, neither blocks the other. WASM gives customers safe extensibility without exposing them to Rust's lack of stable ABI or to memory-safety footguns.

Most production gateways pick one or two of these. Picking all three means strictly more capability with the cost of one more abstraction in the design. Worth it because the strategic win is real: **customers running on Kubernetes can update a `ConfigMap` reference to a new plugin artifact and get a major feature on their next reload — no binary rebuild, no rolling deploy, no application-level coordination**. Bifrost, LiteLLM, agentgateway all require binary upgrades for new features. v2 doesn't.

### 8.3 The unified `Plugin` trait

All three tiers share a single trait. Code shape (illustrative, not final):

```rust
pub trait Plugin: Send + Sync + 'static {
    /// Stable identifier for this plugin (e.g., "budgets.hierarchical").
    fn id(&self) -> &'static str;

    /// Plugin lifecycle phases: where in the request flow it runs.
    fn phases(&self) -> &[Phase];

    /// Called when the gateway is processing a request at a phase
    /// this plugin subscribes to. Returns a Decision: continue, short-circuit
    /// with a response, or fail.
    async fn on_request(&self, ctx: &mut RequestCtx, phase: Phase) -> Decision;

    /// Called when a response is flowing back, for plugins that observe/mutate.
    async fn on_response(&self, ctx: &mut ResponseCtx, phase: Phase) -> Decision;

    /// Plugin configuration is parsed from the gateway config.
    fn configure(&mut self, cfg: &PluginConfig) -> Result<(), ConfigError>;
}
```

`Phase` is an enum: `PreAuth`, `PostAuth`, `PreRoute`, `PostRoute`, `PreUpstream`, `OnStreamChunk`, `PostUpstream`, etc. Plugins declare which phases they participate in; the chain builder orders them deterministically based on dependencies.

For Tier 1 and 2 plugins, this trait is implemented directly. For Tier 3a, the dynamic library exposes a `register()` C-ABI function that returns a `Box<dyn Plugin>`. For Tier 3b, the WASM module implements the proxy-wasm callbacks, and a host-side adapter wraps them in this trait.

### 8.4 Tower integration

Plugins compose into a tower `Service` chain. Each plugin becomes a `tower::Layer<S>` that wraps the inner service:

```rust
let chain = ServiceBuilder::new()
    .layer(Layer::from(plugin_registry.get("auth.jwt")?))
    .layer(Layer::from(plugin_registry.get("budgets.hierarchical")?))
    .layer(Layer::from(plugin_registry.get("cache.exact_match")?))
    .layer(Layer::from(plugin_registry.get("guardrails.lakera")?))
    .service(upstream_service);
```

The chain builder reads config at startup, resolves the plugin set (from Tier 1 mandatory + Tier 2 enabled + Tier 3 loaded), validates dependencies, and builds the chain. Reload reuses the same machinery.

### 8.5 Hot reload semantics

When config changes:

1. New chain is built in parallel using the new config and current plugin registry.
2. Listener swap is atomic: new requests route through new chain; in-flight requests finish on the old chain.
3. Plugins removed from the new chain are dropped after their last in-flight reference is released (Arc<Plugin>).
4. Plugins added to the new chain are initialized via `configure()` before being inserted.
5. For Tier 3a dynamic plugins, the `.so` is loaded once and reused across reloads unless the artifact path changes; replaced artifacts trigger a new load in a fresh address space, validated via `abi_stable` compatibility check.

This is the same pattern Linkerd2-proxy uses for its tap mechanism. It's well-understood and well-trodden.

### 8.6 Tier 3a foot-guns and mitigations

Dynamic loading in Rust has known hazards. We address each explicitly:

- **No stable ABI.** Mitigation: use `abi_stable` for cross-boundary types; every plugin embeds a compatibility hash; refuse to load mismatches; fail loudly with actionable error.
- **Allocator mismatches.** Mitigation: enforce `system_allocator` in plugin SDK template; verified at load time via a sentinel check.
- **Panic safety.** Mitigation: `catch_unwind` boundary at every plugin entry point; on panic, log the panic, mark plugin disabled, fall through to next plugin in chain (or fail closed for security-critical plugins).
- **Versioning sprawl.** Mitigation: strict semver on the plugin ABI; deprecation policy with at least one minor version of overlap; CI compatibility matrix that tests every supported plugin against every supported gateway version.
- **Trust on artifact source.** Mitigation: signed artifacts, signature verification on load, optional pinning to a customer-trusted registry. We provide the signing infra; customers can also self-sign for fully air-gapped deployments.

These are real costs but bounded. The payoff (release-cadence decoupling) is large enough to justify them.

### 8.7 Tier 3b (WASM) scope

WASM plugins ship in v2.1 — designed for in v2.0 but not implemented. The plugin trait already accommodates them; the v2.0 work is the host runtime (wasmtime integration, proxy-wasm ABI compliance, capability host calls). Customer-facing in v2.1 with a Rust SDK template for writing filters.

Why defer: customer demand for bespoke WASM filters is small in the v2.0 window. CEL expressions and HTTP callouts (both Tier 2 plugins) cover the 90% case. WASM is the long-tail escape hatch and earns its place once customers ask.

### 8.8 Configuration surface

Plugin configuration in YAML is uniform across tiers:

```yaml
plugins:
  # Tier 2 — in-tree
  budgets.hierarchical:
    enabled: true
    org_budgets:
      acme: { monthly_usd: 50000, soft_threshold: 0.8 }

  # Tier 2 — in-tree, with HTTP callout
  guardrails.http_callout:
    enabled: true
    endpoint: https://lakera.internal.acme.com/check
    timeout_ms: 200
    fail_mode: open

  # Tier 3a — dynamic, loaded from artifact
  routing.acme_internal:
    artifact: oci://registry.acme.com/tz-plugins/routing@v0.3.1
    config:
      regional_preference: us-east

  # Tier 3b — WASM (v2.1)
  custom.acme_pii_redactor:
    wasm: file:///etc/tensorzero/plugins/pii_redactor.wasm
    config: { strictness: high }
```

Same surface, different loading strategy. Config schema is versioned; plugin schemas are namespaced by plugin ID; validation happens at load time.

### 8.9 Governance of the plugin ecosystem

Three plugin sources:

- **First-party (us)** — shipped in-tree (Tier 2) or as signed artifacts (Tier 3a). Tested in our CI, supported, documented.
- **First-party-extended** — Tier 3a artifacts shipped post-v2.0 launch as part of the platform. Same support level.
- **Third-party (eventually)** — customer-built or community-built. Tier 3b (WASM) by default for safety. Tier 3a allowed for customers who specifically want native performance and accept the operational burden.

We don't ship a public "plugin marketplace" in v2.0. The architecture supports one in v3, but the discipline question (who tests, who supports, who handles security advisories on community plugins) is meaningful and not v2.0-critical.

---

## 9. Story-driven roadmap

The roadmap is defined by which story IDs close at each milestone. Reordering or re-prioritizing stories in §4 mechanically reorders this section. Six phases total. Pace is gated by component delivery, not calendar; we move as fast as the components close. Five parallel tracks. Design partners gate each phase.

### 9.1 Tracks

Each track owns a set of components from §7.1. Stories close as components ship. The component IDs are the unit of work; story IDs are the unit of accountability to customers.

| Track | Components owned | Story families |
|-------|------------------|----------------|
| **T1 — Gateway core** | C-INGRESS, C-PCHAIN, C-ROUTE, C-XLATE, C-POOL, C-TELE | A2, A9, B1, B2, B11, F2, F7, G1, G2, G3, G4, H1, H2, H12, H13 |
| **T2 — Data model and storage** | C-PG, C-CH, C-AUDIT, C-SPEND, C-RETN | G5, G8, G9, K1, K3, K4 |
| **T3 — Policy plane** | C-IDENTITY, C-VAULT, C-AUTHZ, C-RATE, C-BUDGET, C-FAIL, C-REWRITE, C-CALLOUT, C-CFG, C-CP, C-RBAC, C-IDP, C-PRICING, C-KMS | A1, A3-A8, A10, C1-C12, D1-D5, I2, I3, I5, I7, I8, I10, I11, I13 |
| **T4 — Plugin system + SDK + VCR** | C-PREG, C-VCR, C-CASS, C-SDK-PY, C-SDK-TS | H3, H4, H7, H8, H9, H11, H14 |
| **T5 — Operator surface** | C-ADMIN, C-HELM, C-AGAP | I1, I4, I6, C10, G7, G11 |
| **T6 — Plugins** (cross-cutting) | C-GUARD, C-CACHE, C-SESSION (each owned by domain expert) | B3-B10, B13, B15, E1-E4, E6, F1, F3, F4, F6, G6, J1, J2, J4, K2 |

T6 is conceptually a track but staffed across T1-T5 — every team that owns a domain ships its plugins. The plugin infra is owned by T4 (C-PREG, the registry and chain assembly); the plugin implementations live with the domain experts.

### 9.2 Phases (component- and story-defined)

Each phase is "the v2 deliverable ships these components and closes these stories." Phases are gated by component delivery and design-partner validation, not by calendar dates.

#### Phase 1 — Skeleton

Foundations for everything else. Goal: a request can flow through the gateway end-to-end with auth, basic routing, telemetry, **deployed as the data-plane / control-plane split with multi-replica HA from day one**. The plugin foundation is the priority of phase 1 — every later component is a plugin built on this scaffold, so getting the foundation right matters more than checking off feature stories.

**The non-negotiable phase-1 commitments** (per §7.4 resilience):

- Data plane and control plane are separate processes from the first deploy. Not "we'll split them later." They start separate.
- Data plane runs as N≥2 replicas behind a load balancer in CI from day one. A pod death doesn't take the gateway down.
- Helm chart includes `topologySpreadConstraints` from the first commit. Multi-zone deployment is the default, not a stretch.
- The CP-RT pattern (data plane caches control plane decisions, fail-modes per component) is the only auth/policy mechanism. No "we'll add caching later" — caching is the design.
- Chaos test in CI: kill a data plane pod during a test request, assert the load balancer routes around it within SLA.

**Components delivered**: C-INGRESS, C-PCHAIN, C-IDENTITY, C-ROUTE, C-XLATE (passthrough only), C-POOL, C-TELE, C-CFG (config service with hot reload), C-CP (control plane API skeleton with gRPC), C-PG (schema), C-CH (schema), C-SDK-PY (skeleton with passthrough), C-PREG (plugin registry), C-VAULT (basic credential vault), C-HELM (multi-replica chart with HA defaults).

**Stories closed**: A1, A2, A9, A10, B1, B2, B11, F7, G1, G2, G3, G4, H1, H2, H8, H12, H13, I10.

**Outcome**: a skeleton gateway that authenticates apps, forwards to providers, emits OTel, returns raw upstream errors. Python SDK with basic passthrough. Health endpoints. <1ms p99 baseline established. **Plugin chain is the critical path** — three trivial plugins (identity, basic routing, OTel) prove composition, hot reload, and observability work end-to-end. Data plane and control plane already split. HA already present.

**Dogfooding milestone**: our own LLM calls flow through the v2 gateway by end of phase, deployed multi-replica in our own internal Kubernetes. If we can't run our team's traffic through it under realistic deployment topology, the foundation isn't ready.

#### Phase 2 — End-to-end gateway

The gateway works for a real workload. Plugin foundation proven; first set of in-tree plugins shipping. Multiple providers; first translation pair.

**Components delivered**: C-AUTHZ (real-time access control), C-RATE (rate limiting), C-XLATE (extended to native + Anthropic↔Bedrock translation), C-FAIL (basic fallback + circuit breaker), C-REWRITE (header/model rewrite), C-AUDIT (audit log emission), C-CP (control plane API), C-PRICING (pricing config with hot reload), C-RBAC (admin operations), C-SPEND (cost calculation, no aggregation yet), C-ADMIN (skeleton admin UI: app registration page).

**Stories closed**: A5, A6, A7, B3, B4, B7, B8, B10, B13, C1, C9, D1, D2, D4, F2, G5, G8, H7, H11, H14, I7, I11.

**Outcome**: passthrough across major providers, first translation pair, basic per-app budgets, audit log writing, app self-registration. First design partner running v2 alpha against staging traffic.

**Dogfooding milestone**: our team has workspace-scoped keys, our budgets are tracked, our spend dashboard reads C-SPEND.

#### Phase 3 — Alpha

The core v2 thesis is testable end-to-end. Hierarchical budgets, VCR, full guardrail surface, dev wedge functional.

**Components delivered**: C-IDP (SCIM provisioning, SAML/OIDC SSO), C-BUDGET (hierarchical budgets with thresholds and downgrade), C-GUARD (PII redaction, output filter, regex packs), C-CALLOUT (HTTP guardrail callout), C-CACHE (exact-match cache + streaming replay), C-VCR (record/replay mode handling), C-CASS (cassette storage, local FS), C-SDK-TS (TypeScript SDK at parity with Python), C-ADMIN (FinOps dashboards, hierarchical budget editor).

**Stories closed**: A3, A4, B15, C2, C3, C4, C5, C7, C8, C10, E1, E2, E3, E6, F1, F3, F4, F6, H3, H9, I2, I3.

**Outcome**: hierarchical budgets with thresholds and downgrade, FinOps dashboards, exact-match cache, Python and TypeScript SDKs with VCR cassettes. All design partners running alpha. Hot config reload validated under in-flight traffic.

**Dogfooding milestone**: TensorZero's CI uses TensorZero VCR for our own LLM-touching tests. **This is the canonical dogfood checkpoint of v2.0** — if we don't reach it, the developer wedge isn't real.

#### Phase 4 — Hardening

Performance, reliability, security review. Component scope is mostly extension and hardening of existing components, plus session-aware features.

**Components delivered / extended**: C-SESSION (session identification, real-time state in C-FAST), C-BUDGET (per-session budgets), C-GUARD (streaming-aware inspection), C-AUDIT (tamper-evident hash chaining), C-KMS (KMS integration with multiple backends), C-PREG (plugin signing infrastructure), C-VCR (multi-cassette runs), C-FAIL (chaos-tested under simulated outages), C-SDK-PY/TS (runs support).

**Stories closed**: B11 (final hardening), C6, E4, G6, G7, G9, H4, I5, I8, I13, I14, J1, J2.

**Outcome**: streaming correctness under load, backpressure verified, audit log tamper-evident, multi-tenancy validated, KMS integration, plugin signing, sessions and per-session budgets working. First design partner cutting over to production. Other partners queued.

**Dogfooding milestone**: at least one of our internal agentic systems has its session budget enforced by C-BUDGET + C-SESSION. We feel the kill-switch ourselves before customers do.

#### Phase 5 — Beta

Operational hardening. Deployment-quality. Compliance posture.

**Components delivered**: C-HELM (production Helm chart, plus all-in-one variant), C-AGAP (air-gap deployment artifacts), C-RETN (retention enforcer for compliance), C-ADMIN (audit log search, polished dashboards). Extensions: C-AUDIT (SIEM export formats), C-XLATE (data residency-aware routing).

**Stories closed**: G11, I1, I4, I6, J4, K1, K2, K3, K4, L1, L2.

**Outcome**: Helm chart polished, air-gap mode validated, admin console at functional minimum, EU AI Act and SOC 2 controls in place, migration playbook drafted, all design partners in production or imminently. GA candidate.

**Dogfooding milestone**: at least one internal environment runs air-gapped against C-AGAP. Compliance documentation matches reality because we've operated to it ourselves.

#### Phase 6 — GA

Public launch. Reference customers ready.

**Components delivered**: no new components; all existing components reach 1.0 quality bar (documented APIs, semver guarantees, migration paths from earlier phases). Release artifacts: signed images, signed plugin artifacts, public Helm chart, SDK 1.0 versions.

**Stories closed**: L3, L4, plus formal v2.0 release artifacts.

**Outcome**: SDK 1.0 in PyPI/npm, Helm chart in artifacthub, container images public, documentation site, public-facing positioning, customer references on stage.

**Dogfooding milestone**: our entire engineering team uses v2 in our own day-to-day work, end-to-end. If anything is still painful for us, it ships in v2.0.x patches before we ask customers to live with it.

#### Cumulative V2.0 closure: 81 stories, ~33 components

Matches the V2.0 story count in §4.3 and the component count in §7.1. If either drifts, the roadmap drifts. The catalog (§4) and component map (§7.1) are canonical; this section is derived.

### 9.3 What's V2.x and not V2.0

These ship after launch, in customer-driven order. The architecture is designed for them in v2.0 but they're not on the launch critical path.

**Plugin-driven feature additions**: A8, B5, B9, B12, B14, C11, C12, D3, E5, E7, E8, F5, G10, H5, H6, H10, I9, I12, I15, J3, J5, K5, K6, K7.

These can ship as Tier 3a dynamic plugins to existing customers without binary upgrades — that's the strategic payoff of the plugin architecture.

### 9.4 Re-prioritization workflow

When priorities change (customer demand, competitive move, internal capacity):

1. Update the `Status` column in §4 for the affected stories.
2. The §9.2 milestone closures recompute mechanically based on new statuses.
3. Cumulative closure count must stay ≤ V2.0 capacity (~81 stories, give or take 10%).
4. Track loads must stay roughly balanced (no track gets >35% of the work in any month).
5. Dependencies in §4 must be respected — story X can only close after stories Y, Z it depends on.

This is the discipline that makes the roadmap responsive to real signal without reverting to vibes-based prioritization.

### 9.5 Staffing implication

Five tracks, six months, big-enterprise quality bar. Realistic team:

- T1 (gateway core): 3 engineers
- T2 (data model and storage): 2 engineers
- T3 (policy plane): 3 engineers (largest scope by story count)
- T4 (plugin system, SDK, VCR): 3 engineers (2 SDK + 1 plugin infra)
- T5 (operator surface): 2 engineers (1 backend + 1 frontend)
- Cross-cutting: 1 SRE/ops, 1 security/compliance (shared with T3), 1 technical writer

Total ~14 engineers. Up from the ~12 estimate in v3 because the plugin infrastructure is a real workstream, not a side effect.

### 9.6 What gets cut if we slip

In priority order from "cut first" to "cut last":

1. **A8** (just-in-time access) — defer to v2.1; manual elevation works.
2. **B5** (Anthropic ↔ Vertex AI translation) — defer; Anthropic↔Bedrock and OpenAI↔Azure cover most.
3. **C11, C12** (forecast and anomaly detection) — defer; raw dashboards cover MVP.
4. **G10** (trace replay) — defer to v2.x; traces are captured, replay UI ships later.
5. **K5, K6, K7** (advanced compliance instruments) — defer; baseline compliance (K1-K4) is enough for v2.0 procurement.
6. **I12** (multi-cluster federation) — defer; single-cluster is enough for v2.0 customers.
7. **UI polish beyond functional minimum** — operators can use API.

What never gets cut: streaming correctness (F7), hot reload (I2), hierarchical budgets (C2), VCR cassettes (H3, H4), Inference rollup (G5), audit log (G8, G9), the plugin infrastructure itself. These are the v2 thesis. Cutting them defeats the launch.

---

## 10. Diagrams

The architecture in §7 and the plugin model in §8 are abstract until visualized. The diagrams provide the visual contract between stories and architectural decisions.

### 10.1 The diagram set

A small, deliberate set. Four total. Maximum surface coverage from minimum diagrams.

| # | Name | Type | Tool | Purpose |
|---|------|------|------|---------|
| D1 | Reference architecture | Static (boxes + connections) | Excalidraw | Canonical picture of the system. Every other diagram references this one. |
| D2 | Streaming passthrough with budget enforcement | Sequence | Mermaid | The 80% case. Auth, policy, streaming, telemetry. |
| D3 | Translation with mid-stream fallback | Sequence | Mermaid | The hardest routing path. Translation, circuit breaking, failover, honest substitution. |
| D4 | VCR record-and-replay | Sequence | Mermaid | The developer wedge made architectural. Two operating modes. |

### 10.2 Coverage matrix

The diagrams collectively exercise every concern category in §4:

| Concern | D1 | D2 | D3 | D4 |
|---------|----|----|----|----|
| IDENTITY | ✓ | ✓ | — | — |
| ACCESS | ✓ | ✓ | — | — |
| ROUTING | ✓ | ✓ | ✓ | ✓ |
| POLICY | ✓ | ✓ | ✓ | — |
| SAFETY | ✓ | (note) | — | — |
| RELIABILITY | ✓ | — | ✓ | — |
| COST | ✓ | ✓ | ✓ | — |
| PERF | ✓ | (note) | — | — |
| OBS | ✓ | ✓ | ✓ | — |
| DEVX | ✓ | — | — | ✓ |
| OPS | ✓ | — | — | — |
| SESSION | ✓ | — | — | — |
| COMPLIANCE | ✓ | ✓ | — | — |

(Note) means the concern is annotated on a diagram rather than being its primary subject.

### 10.3 Story-to-diagram mapping

The §4 story catalog has a `Diagrams` annotation for each story (e.g., `D2, D3` for stories that appear in those flows). This is the bidirectional traceability that prevents drift: when stories change, their diagrams need updating; when diagrams change, their stories need re-validation.

### 10.4 Production instructions

The detailed instructions for producing each diagram — layout, components, story annotations, Mermaid skeletons — are in the companion document `tensorzero-v2-diagrams.md`. Hand that to whoever produces the diagrams.

### 10.5 What the diagrams deliberately omit

Saying explicitly: not every story gets its own diagram. Concerns like guardrails, caching, sessions, hot reload, and compliance are covered as annotations on the four core diagrams or as separate state diagrams in operational documentation. The discipline of stopping at four diagrams forces the architecture to be coherent enough that everything fits.

---

## 11. What v2 explicitly is not

Saying what we're not building is as important as saying what we are. The v1 trap was scope creep into interesting AI infrastructure before the gateway basics worked. v2 is disciplined about its perimeter.

- **Not a managed offering in v2.0.** Self-host only. Managed control plane is a future product.
- **Not multi-deployment-mode.** No SQLite, no DuckDB, no embedded backend, no "single binary for evaluation." Production install only, PG + CH required.
- **Not SOC 2 certified within v2.0.** We ship the controls; the customer's deployment certifies. SOC 2 the entity comes when managed comes.
- **Not template-led.** Templates won't be the dominant surface in v2.0 docs and examples. Customers who want them get them via function configuration; they're not the first thing the buyer sees.
- **Not RL-vocabulary.** Eval sets, A/B tests, canaries — not rollouts, experiments, policies.
- **Not eval infrastructure in v2.0.** Designed-for, not implemented as a v2.0 launch surface. Ships as additive capability in v2.x.
- **Not an experimentation framework in v2.0.** Same.
- **Not an optimization platform in v2.0.** v1's optimization recipes can continue to work for existing v1 customers during transition; v2.0 doesn't lead with them.
- **Not a generic API gateway.** We do AI traffic well. We will not chase HTTP-API-gateway features that compete with Kong/Apigee/Traefik.
- **Not framework-coupled.** No LangChain integration, no LlamaIndex integration as required surface. The gateway speaks provider APIs; frameworks that emit those APIs work transparently.
- **Not an MCP server / A2A gateway.** agentgateway covers this; we don't compete on protocol breadth. If customer demand emerges in v2.x we revisit.
- **Not a prompt management product.** Customers manage their prompts in their codebase. The gateway logs and replays them.
- **Not a public plugin marketplace in v2.0.** The architecture supports one; the operational discipline (testing, supporting, security advisories on community plugins) is v3 work.

---

## 12. Open questions

Narrow set. Most strategic questions are now closed.

1. **The first three design partners.** Names, when they sign, what their minimum requirements are. Drives early prioritization within the build plan.
2. **The branding/positioning move.** v1's public framing is the five-pillar LLMOps stack (gateway, observability, evaluation, optimization, experimentation), with strong technical credibility (~1% of global LLM API spend per the README, Fortune 10 customers). v2 leads more sharply with the gateway story. Whether the launch is "TensorZero v2: the gateway, sharpened" or a more substantive repositioning is a decision that affects website, docs, conference talks. Not engineering-critical but should be decided by month 4.
3. **Public narrative timing.** Stealth until GA, or selectively de-stealth at beta to recruit reference customers and warm up the market? Different communications strategies.
4. **Hiring shape over the six months.** The team needs to grow into the build plan. Sequencing of hires matters — gateway core engineers first, SDK engineers by month 2, frontend by month 3.
5. **Pricing for v2 enterprise.** Per-token, per-seat, per-environment, flat? The user-stories analysis suggests something hierarchical (per-app or per-workspace metered) but the commercial model is its own design exercise.
6. **What happens to v1 customers.** Deprecation timeline, migration support level, continued security patches for some window. Operationally important and customer-facing.

---

## 13. Appendices

### Appendix A — Why we chose hyper/tokio over Pingora and agentgateway-fork

Pingora is excellent at CDN-shaped workloads where request latency is dominated by the proxy itself. AI gateway requests are 200ms–30s end-to-end, dominated by upstream model inference. Pingora's connection-pool and CPU-saving optimizations are largely invisible at this latency profile. Pingora's framework opinions (ProxyHttp trait, Server/Service split, lifecycle hooks) partially conflict with AI-specific needs — particularly streaming SSE with provider-specific event parsing. Cache module is experimental. No xDS, no Kubernetes Gateway API.

agentgateway is technically credible (Solo.io, LF, Microsoft/AWS contributors) and the architecture is correct (hyper/tokio direct, hybrid passthrough/native/translation). Forking means: carry a fork of an LF project forever, re-merge from upstream, bound to their architectural choices, compete with Solo Enterprise while depending on Solo's velocity. The cost-tracking PR (#1689 from April 2026) is symptomatic — basic features land slowly because of OSS pace plus Solo's commercial conflict with community contributions in that area. Not a path we want.

hyper/tokio direct gives full control with less framework overhead. Same substrate agentgateway is built on. Rust experts are productive. Claude Code accelerates the schema translation, middleware, and instrumentation work meaningfully.

### Appendix B — The agentgateway cost-tracking PR, summarized

PR #1689 by ericcurtin, April 2026. Adds:

- `UsageStore`: thread-safe in-memory store with optional JSON-file persistence
- `PricingConfig`: YAML map of model → input/output/cache_read/cache_write prices
- JWT-sub attribution, falling back to "anonymous"
- `GET /usage` admin endpoint with filters
- 10 unit tests

Status: open with 17 comments after several months. Not merged. Implementation is intentionally minimal; production needs (Postgres backend, multi-region, RBAC, cross-team chargeback, real attribution hierarchies) are far more substantial.

The diagnostic value: marketing claims around fine-grained budget enforcement and real-time consumption dashboards exceed implementation reality. Solo's commercial product (Solo Enterprise) has incentive not to merge community work that overlaps with its paid features. This is normal open-core dynamics, not bad faith — but it's why we don't fork or depend on agentgateway for things load-bearing in our product.

### Appendix C — Streaming hard parts (reference)

Why LLM streaming breaks naive proxies:

- TTFT matters more than total latency. Cannot buffer. Must inspect partial chunks for any policy decision.
- Per-chunk overhead at scale: 2ms per chunk × 400 chunks × thousands of concurrent streams = real numbers.
- Provider event framing differs: OpenAI SSE deltas, Anthropic named events, Bedrock binary AWS event-stream. Tool calls arrive as deltas of a JSON arg string being concatenated character-by-character.
- Translation while streaming: track block-index mapping, ID emission state, function name folding, partial JSON accumulation across chunk boundaries. Translation must complete its output stream when input stream completes, even on upstream drops mid-tool-call.
- Backpressure end-to-end: every task boundary needs a bounded channel. Observability tasks with unbounded inboxes become the leak. HTTP/2 head-of-line blocking with shared connections needs per-stream memory accounting. Slowloris-style abuse needs idle stream timeouts beyond just backpressure.

The traps are well-known. Build order: byte-streaming passthrough first → schema translator → second pair → observability with bounded channels → policy hooks. Each step testable, each failure mode known. Not research; engineering.

### Appendix D — Plugin architecture references

The reference implementations worth studying:

- **tower** (Rust) — middleware composition over `Service` trait. Closest to what we're building internally. Supports both async-aware composition and shared state.
- **Express middleware** (Node) — original `next()` chain pattern. Simpler model, useful for thinking about ordering.
- **Envoy filter chain** — the production-scale reference for a high-performance proxy with composable filters. xDS as the dynamic config protocol.
- **Linkerd2-proxy** — Rust, hyper/tokio-based, similar architectural choices. Worth reading their middleware composition code.
- **proxy-wasm ABI** — the standard for sandboxed user code in proxies. We adopt this for the Wasm tier of our plugin model.

The architectural commitment: shared request context object that plugins read and write, with explicit ordering, backed by tower's `Service` trait composition for async correctness.

---

*End of document. Living artifact. Update as decisions are made.*
