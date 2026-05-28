# TensorZero v2 — How We're Proceeding

## The problem we're trying not to repeat

v1 didn't fail from too few features. The foundation underneath couldn't carry the weight: data-model rollup wasn't load-bearing, the gateway pillar was thin, store assumptions calcified before we knew what we'd need. Every feature on weak spots either got rewritten or made things worse.

Today's MVP code is heading the same way. The audit found five places where current shapes don't compose with v2:
- Flat workspaces (no hierarchy)
- Counter-store rate limits (no budget tree)
- No plugin seam (everything ends in `proxy.rs`)
- OTel-as-data-model (no Inference rollup)
- PG-or-Redis (not PG-and-CH split)

These are the asymmetric-cost decisions: cheap to make right early, very expensive to fix later. Same character as multi-tenancy or sharding.

## The approach

We need both a strong foundation and a roadmap that lets us move fast on top of it. They compose through the **reference document**, which works backwards from product to code:

- Stories at the top → architecture below → implementation below that
- Every architectural decision exists because a story demands it
- Every line of code exists because an architectural decision demands it
- If something doesn't trace back to a story, it shouldn't be there

This is the defense against v1's failure mode (building things customers didn't need). The discipline keeps prioritization honest.

## How the reference works

A layer cake. Top to bottom:

- **Stories** — what customers need, current and future. Stable IDs, tag-driven.
- **Category requirements** — what stories collectively demand of the architecture.
- **Architecture** — the design that satisfies the requirements. Components with stable IDs.
- **Plugin model** — how the architecture stays small at the core and rich at the edges.
- **Roadmap** — phases gated by component delivery and story closure.

**Story tags** make the catalog re-orderable and queryable:
- *Wedge* — `CFO` (governance buyer), `DEV` (CI/dev experience), `BOTH`, `ENT` (cross-cutting)
- *Concern* — identity, routing, cost, attribution, observability, compliance, etc.
- *Layer* — data plane, control plane, real-time control plane, SDK
- *Classification* — core (mandatory), in-tree plugin, dynamic plugin, infrastructure
- *Status* — v2.0 / v2.x / later

**Direction matters.** Stories drive architecture, not the reverse. New customer signal enters as a story-layer change; layers below adjust. Editing architecture without a story behind it is the v1 trap.

## Where to focus now — the five foundation areas

Ordered by how much each shapes everything downstream. One to two weeks of focused design produces locked specs across all five.

### 1. Plugin foundation
- **Why first**: prevents v1's accretion problem. If most of v2.0 ships as plugins on a small core, adding the 100th feature is as cheap as the 3rd.
- **Spec covers**: plugin trait, lifecycle phases, ordering rules, request-context object, error propagation, streaming-vs-request-direction split, composition mechanism (tower-based compile-time + dynamic loading + WASM as planned)
- **Output**: any engineer can implement a plugin without further design discussion; any feature can be scoped as "is this a plugin or core?" with no ambiguity.

### 2. Data model
- **Why second**: every component writes to it, and schema decisions propagate fastest into code that's hardest to change.
- **Spec covers**: PG and CH schemas, Inference / ModelInference rollup mechanics, write path (when rows open, when finalized, how fallbacks attach), read path (queries don't re-aggregate), separation between fixed-hierarchy identity columns and free-form attribution tags.
- **Output**: schema diagrams every plugin uses unmodified. v1's rollup mistake doesn't recur.

### 3. Identity and attribution
- **Why third**: v1-class trap if conflated. Identity-for-auth (who's calling) and identity-for-attribution (where spend rolls up) are different concerns. Single overloaded `tenant_id` field is irreversible.
- **Spec covers**:
  - Fixed identity hierarchy: org → team → user/app. Three to four levels max. Drives RBAC and budgets.
  - Tag layer: flexible, customer-defined, attached at virtual-key level / request level / server-side. Drives reports and chargeback.
  - Virtual key format, JWT-claim-to-virtual-key mapping (for SSO-fronted Claude Code), tag taxonomy with required-tag enforcement, cardinality limits, tag storage shape in PG and CH.
- **Output**: schema makes it impossible to accidentally conflate the two concerns. Customers asking for "5-level org hierarchies" get directed to tags.

### 4. Control plane and HA
- **Why fourth**: shapes deployment topology, fail modes, gRPC contract. Same character as multi-tenancy — bake in early or pay forever.
- **Spec covers**:
  - Two processes from day one (data plane stateless, multi-replica; control plane separate with PG as source of truth)
  - Multi-zone via Kubernetes topology constraints, default in Helm
  - gRPC contract data plane ↔ control plane, caching strategy, TTLs per decision class
  - Fail-mode classification per CP-RT decision, leader election where needed
  - Hot reload mechanism including streaming-in-flight case
- **Output**: deployment topology of phase 1, not retrofitted in phase 4.

### 5. Configuration model
- **Why last**: depends on the four above. Customers tune all of them via config.
- **Spec covers**: YAML schema, Git/runtime/external three-tier source-of-truth, reconciliation rules, drift detection, override semantics, per-plugin schema validation registered against the plugin registry.
- **Output**: clean GitOps with runtime overrides where needed.

**Sequencing**: 1 and 2 in parallel (load-bearing, independent). 3 depends on 2's schema. 4 depends on 1's plugin trait. 5 depends on all of the above.

## Blind spots — name them so they don't bite

- **Identity-for-auth vs identity-for-attribution conflation** — the most expensive trap; lock the schema in spec 3 before code writes Inference rows.
- **Tag cardinality** — customers will set tags like `request_id` per request, creating millions of unique values; need soft cap with alerting and storage shape (CH `Map(String, String)` or PG JSONB) in spec 3.
- **Backpressure end-to-end** — mentioned in architecture, not proven; phase 1 needs a load-test fixture (slow client + fast upstream, bounded memory).
- **Provider streaming quirks** — Anthropic, OpenAI, Bedrock each have edge cases in tool-call streaming; capture a real-response corpus early as test fixtures.
- **Hot reload under network partition** — two pods, different config versions, partition heals — what's the resolution? Spec 4 must answer.
- **Cassette format compatibility forever** — versioning in SDK from day one with stated change policy.
- **Cross-tenant isolation** — shared caches, pools, metric labels are where leakage happens; CI needs adversarial cross-tenant tests from phase 1.
- **Self-hosted-model heterogeneity** — vLLM, llama.cpp, Ollama less standardized than major providers; provider abstraction needs explicit flexibility.

## What good looks like

Foundation work is done when the team can point at any v2.0 feature and answer, without further design discussion:

- Is it a plugin or core?
- Where does it sit in the plugin chain?
- What data does it write?
- What identity does it use?
- How is it configured?
- How does it survive a control plane outage?
- How is it tested? How do we dogfood it?

If any answer requires more design, the spec is incomplete.

## Phase 1, then

Once specs are locked:

- Audit existing MVP code against locked specs → keep / reshape / discard per file.
- Phase 1 starts with **data plane / control plane split** + **multi-replica HA** + **plugin chain skeleton** in place from the first commit.
- Three trivial plugins (identity, routing, OTel) prove the foundation end-to-end.
- Our own LLM calls flow through the gateway by end of phase 1.
- Rest of v2.0 ships as plugins on the foundation, in the order the catalog dictates.

The disciplines that make this work, restated for reference:

- Foundation before features. Five specs first.
- No code that doesn't trace to a locked spec.
- Story changes propagate; architecture changes don't. Edit the top of the stack.
- Dogfood from phase 1.
- Phases gated by component delivery, not calendar.
