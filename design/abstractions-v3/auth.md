# Auth — tenancy, grouping, identity

← [Back to README](README.md) · Sibling: [Targets](targets.md) · [Work](work.md) · [Cost & Usage](cost-and-usage.md) · [Behavior](behavior.md)

The Auth domain answers two questions: **whose authority is a call operating under** (Identity), and **what boundaries does it operate in** (Tenant plus the categorization concepts attached to it). Everything here comes from *the trusted auth context* — established by the customer's auth integration at call entry, verifiable, enforceable. Declarative client claims are handled separately under [Cost & Usage](cost-and-usage.md).

*(Throughout this document, "call" means whatever the gateway is invoked with — a direct LLM inference, a tool invocation, or an Agent-API orchestration request. Auth attaches to the logical unit, not the wire-level HTTP request. See [Work](work.md) for the Task / Session distinction.)*

The domain has two anchors:

- **Tenant** — the structural root. Hard outer boundary; every other concept lives inside one.
- **Identity** — the functional center. The gateway exists to serve Identities; everything else is *how* an Identity's authority is structured and scoped.

Within a Tenant, scope is carried by **three flavors** of categorization — WHO, WHERE, WHAT. The three flavors look superficially similar (each is a hierarchical tree, each is M:N with Identities, each attaches policies to nodes) but we treat them as **three separate concepts**, not one parameterized concept. The differences along provenance, change rate, mutation surface, and enforcement defaults are load-bearing — they shape what defaults the framework ships, how caching has to work, and what enforcement the gateway can guarantee.

| Flavor | Question | Concept | Provenance |
| --- | --- | --- | --- |
| **WHO** | Who an Identity is in the org | **Group** — one tree per Tenant | IdP (Okta, Entra, Google Workspace, …) |
| **WHERE** | Where the data is allowed to flow | **Data Boundary** — typically one tree per Tenant (a shared region namespace) | Gateway-owned topology; node references populated by auth context |
| **WHAT** | What the work is for | **Workspace** — one or more trees per Tenant (Project, Environment, Criticality, Compliance, custom) | Gateway-owned |

**The Data Boundary tree** is a namespace of jurisdictional regions — `global > {us > {us-east, us-west}, eu > {eu-west, eu-central}, apac}`. It's referenced at two layers, with materially different trust profiles:

| Sense | Where it attaches | Example | Trust profile |
| --- | --- | --- | --- |
| **Jurisdictional Boundary** | **Tenant** | `bigcorp-eu` is incorporated in the EU; that whole Tenant is anchored to `eu` | Contract-time. Hard boundary. Settled at Tenant creation. |
| **Processing Boundary** | **Workspace** node and/or per-call scope | "This Workspace requires routing to a Deployment in `eu` or below" | Per-call runtime constraint. Soft policy enforcement — denies dispatch to non-conforming Deployments. |

A call can operate in `bigcorp-eu` Tenant (Jurisdictional Boundary = `eu`) on a Workspace requiring processing in `eu-central` (Processing Boundary) — the Tenant sets the outer legal envelope; the Workspace sets the specific runtime routing constraint. Physical geolocation of the caller is a network/WAF concern, not part of the logical auth model.

What the three-flavor split implies:

| Axis | WHO (Group) | WHERE (Data Boundary) | WHAT (Workspace) |
| --- | --- | --- | --- |
| Provenance | IdP-sourced | Gateway-owned topology; attachments from auth context | Gateway-owned (admin/IaC) |
| Trees per Tenant | Exactly 1 | Typically 1 | Many (one per axis) |
| Structure change rate | Slow (HR cycle) | Very stable (geography) | Wide-band per kind |
| Membership change rate | Slow for humans; per-session possible for agents | Slow (deployment-rollout cadence) | Wide-band (per-tree) |

A custom Workspace tree like `BusinessUnit` may smell like *who* but belongs in WHAT: it's the customer's view of "what work is this for" (e.g. `customer-facing > {beta, ga}`), not the IdP's view of who's behind the work. If the customer wants the IdP's hierarchy, that's Group; if they want a business-facing rollup independent of it, that's a Workspace tree.

Cross-cutting policies attach to nodes in the relevant tree; no predicate or selector machinery needed — multi-tree membership *across the three flavors* is the cross-cutting mechanism.

## Diagram 1: structural shape — what's under a Tenant

```mermaid
graph TD
    T["<b>Tenant</b><br/><i>jurisdictional anchor</i>"]

    T --> GT["<b>Group tree</b> *<br/><i>WHO • IdP-sourced • one per Tenant</i>"]
    T --> LT["<b>Data Boundary tree</b><br/><i>WHERE • gateway-owned • typically one per Tenant<br/>referenced by Tenant / scope</i>"]
    T --> WS["<b>Workspace trees</b><br/><i>WHAT • gateway-owned • many per Tenant</i>"]

    GT -.- GTEx["Org → BU → ... → Team<br/>arbitrary depth"]
    LT -.- LTEx["global → us → us-east, us-west<br/>global → eu → eu-west, eu-central<br/>global → apac"]

    WS --> P["<b>Project</b><br/><i>reserved</i>"]
    WS --> E["<b>Environment</b><br/><i>reserved</i>"]
    WS --> Cm["<b>Compliance</b><br/><i>reserved</i>"]
    WS --> Cr["<b>Criticality</b><br/><i>reserved</i>"]
    WS --> Cu["<b>...</b><br/><i>+ custom kinds</i>"]

    P  -.- PEx["foo, bar<br/>foo > foo-mobile, foo-web"]
    E  -.- EEx["dev / staging / prod"]
    Cm -.- CmEx["none < pii < phi < hipaa"]
    Cr -.- CrEx["non-customer-facing,<br/>customer-facing > {beta, ga}"]
```

The asterisk in Diagram 1 marks trees the gateway treats as **always required** — every authenticated call must resolve a current node or be rejected. The Group tree alone has this status structurally (every Identity sits somewhere in the org chart by IdP contract). Data Boundary and Workspace trees are *configurably* mandatory — disabled or optional by default, flipped on per dimension when the customer wants every call classified along it. See [Workspace trees](#workspace-trees) for the configuration mechanism, including conditional cases (e.g., "Compliance must resolve when the Provider is AWS Bedrock").

Cardinality across the three flavors:

- **WHO** — exactly one Group tree per Tenant (the IdP's org chart; the gateway reflects, doesn't invent).
- **WHERE** — typically one Data Boundary tree per Tenant. A single shared region namespace is enough; the multi-attachment (Tenant / scope) lives in the *referencing relationships*, not in multiple trees.
- **WHAT** — many Workspace trees per Tenant, one per dimensional axis the customer cares about (Project, Environment, Compliance, Criticality, plus custom kinds).

## Diagram 2: Identity relationships

```mermaid
graph LR
    I(["<b>Identity</b>"])

    I -. M:N .-> Tenants["<b>Tenants</b><br/>may belong to many"]
    I -. M:N .-> GNodes["<b>Group nodes</b><br/>(WHO)<br/>memberships in Teams, etc.<br/>within each Tenant"]
    I -. M:N .-> WNodes["<b>Workspace nodes</b><br/>(WHAT)<br/>memberships across many trees<br/>Project + Environment + Compliance + ..."]
```

A scope of execution (Task or Session) always carries **one Identity** (possibly a delegation chain) and **always sits somewhere in the Group tree** (org membership is mandatory — the IdP imposes it). For each Data Boundary and Workspace tree the Tenant has enabled, the scope may have **zero or one current node**:

- A tree configured as **optional** (the default): the scope can have a current node or not. A call that doesn't touch the Compliance tree has no Compliance node, even though the tree exists.
- A tree configured as **required**: the scope **must** have a current node; calls that can't resolve one are rejected at auth time. Useful when a customer wants to force every call to be classified along that dimension (e.g. "every call MUST declare an Environment — no call sits outside the dev / staging / prod model").

Typical scopes carry one Data Boundary reference plus a small set of Workspace memberships, e.g. `(Data Boundary = us-east, Project = foo, Environment = dev)`.

Cardinalities:

All three trees are hierarchical with arbitrary depth; the cardinalities below are the ones that aren't self-evident.

| Relationship | Cardinality |
| --- | --- |
| Tenant → Group tree | **1:1** (one Org tree per Tenant) |
| Tenant → Data Boundary tree | **1:1** typical (one shared region namespace; multi-tree case deferred) |
| Tenant → Workspace tree | **1:N** (one per dimensional axis — Project, Environment, Compliance, Criticality, custom) |
| Tenant ↔ Identity | **M:N** (contractors, shared agents, cross-org Identities) |
| Group ↔ Identity, Workspace ↔ Identity | **M:N** within a Tenant (Workspace: per tree) |
| Tenant → Data Boundary node | **0..1** (Jurisdictional Boundary) |
| Workspace node → Data Boundary node | **0..1** (Processing Boundary) |
| Scope of execution (Task / Session) ↔ Identity | **1:1** (one Identity per scope, possibly chained via delegation) |
| Scope of execution ↔ Workspace tree | **0..1** per tree (**1..1** if the tree is configured *required*) |

**Cardinality is load-bearing for observability, not bookkeeping.** Two senses, both matter:

- *Relationship cardinality* (the table above) decides what's reachable from what — whether a dimension can be a metric label, a budget dimension, a join key. 1:1 lets you collapse columns; M:N forces a separate index. Get it wrong and observability queries either don't run or return wrong rollups.
- *Per-dimension cardinality* (distinct values per dimension) decides whether a dimension can be a metric label at all. In our model: Tenant *low* (hundreds), Group node *low–medium* (thousands/Tenant), Workspace node per tree *medium* (hundreds–thousands), Identity *medium–high*, Session/Task ID **unbounded** (one per execution). First four can be metric labels; the last has to live in traces and event streams.

Observability is one of the three personas Phase 1 serves. The shape of Auth therefore answers half the "AI observability" question at the same time as the access-control one.

## Tenant

The top-level customer boundary — the unit of contract, billing, accountability, and audit. Each Tenant is one customer (or one customer-owned legal entity). **Hard boundary:** objects don't cross between Tenants by default; cross-Tenant interactions go through explicit Identity memberships or delegation, never implicit visibility. (AWS Organizations, Microsoft Entra, Okta, Auth0 all converge on this.)

**Identity ↔ Tenant is many-to-many from day one.** A contractor, shared service account, or cross-org agent may belong to multiple Tenants. Each call carries a *current-Tenant context* — the Tenant the caller is acting on behalf of for this call. (A single customer can also own multiple Tenants for jurisdictional isolation; consolidated billing rolls them up.)

**What the Tenant carries** (auth context, enforceable): a contractual **service tier** (gates feature access and aggregate quotas); a **compliance baseline** — the floor that Workspace nodes may go higher than but never lower; an optional **jurisdiction**, a Data Boundary node reference anchoring the Tenant's legal home (when set, no Processing Boundary inside can escape it; customers without jurisdictional constraints leave it unset); plus an open attribute bag policies can reference.

**Tenant is the Jurisdictional Boundary.** A customer wanting multi-jurisdiction isolation owns multiple Tenants — `bigcorp-us`, `bigcorp-eu`, `bigcorp-apac` — each anchored to a different Data Boundary node via `jurisdiction`. Contract-time, rare to change. The runtime "where work must process" concern is the *Processing Boundary* (a Workspace-level constraint), which is a different question at a different layer. See [Data Boundary](#data-boundary) for the two senses.

**Tenant is the thinnest concept on purpose.** It carries only what must live at the outer boundary — the structural hard line, the jurisdictional anchor, the contractual tier, the compliance floor. Categorization, identity, work, cost all live *inside*, where they can vary. Rare to change, rare to query, so it holds few fields and decides little.

*Examples.* Startup: one Tenant, `service_tier = "pro"`. Multinational: one Tenant per region (`bigcorp-us / -eu / -apac`), consolidated billing aggregates. Consulting firm: contractor Alice has memberships in `acme-inc` and `bigcorp` Tenants; per-call current-Tenant context decides which client she's billing.

*Peer terminology:* AWS Organizations / Management Account, Microsoft Entra Tenant, Okta Org, Auth0 Tenant, LiteLLM Organization (single-Tenant), Portkey (no equivalent above Workspace).

## Group

A hierarchical grouping primitive scoped within a Tenant, **sourced from the customer's identity provider** (Entra, Okta, Google Workspace, Auth0). Arbitrary depth. The gateway reflects the IdP's authoritative org structure; it does not invent it.

**Provenance is the load-bearing distinction.** Group memberships come from IdP claims (SAML / OIDC / SCIM); the IdP is authoritative, the gateway is downstream. Memberships are *received*, not authored — small mutation surface, eventually consistent with IdP sync, slowly-varying with the employment cycle.

Gateway-managed Groups exist as a fallback for customers without a structured IdP, but that's the exception, not the natural shape.

**Authority comes from the Principal slot, not the Actor.** Per Identity commitment #4 (in [Delegation chain](#delegation-chain--the-dynamic-side-of-identity) below), Group memberships grant authority only when the Identity holding them is the chain's Principal. When the same Identity sits in the Actor slot of some other chain, its Group memberships are ignored for authorization. This is what prevents agent identities from being a bypass route: a Claude-Code agent placed in Engineering doesn't give Engineering's authority to whoever invokes it.

**Conventional named positions.** Specific positions in the Group hierarchy get reserved names by convention. They are not separate concepts — they are *Groups* occupying conventional positions:

- **Org** — the top-of-tree Group within a Tenant. Org-chart-aligned (a department, a BU at the top level).
- **Team** — leaf-level Group of Identities. The most common scope for work-policy attachment.

Anything between Org and Team — Sub-org, BU, Department, Section — is just "Group" with whatever name the customer's IdP gives it. The framework recognizes Org and Team specifically because they appear in most enterprises; deeper or differently-named positions are valid but uninterpreted by default.

**What a Group carries** (mapped from IdP claims): the canonical IdP-emitted fields most IdPs ship — department, cost-center code, role label — that default policies can key on; plus an open attribute bag for anything else the IdP emits.

*Examples.*
- Flat: a startup has Tenant → "ACME" Org → "Engineering" Team. Two levels.
- Mid: BigCorp has Tenant → "Engineering" Org → "Platform" BU → "Infra" Team and "Data" Team. Four levels.
- Deep: a regulated enterprise has Tenant → "ML-Platform" Org → "Federated-Learning" Sub-org → "EU-Region" Sub-org → "Health-Records" Team. Five+ levels.

*Peer terminology:* AWS Organizational Units (OUs), Microsoft Entra Administrative Units, Okta groups (mostly flat), Auth0 Organizations (B2B model).

## Data Boundary

A hierarchical, **gateway-owned** namespace of jurisdictional regions, scoped within a Tenant. Typically one tree per Tenant — a single shared region namespace is enough. What makes Data Boundary distinct from Group (WHO) and Workspace (WHAT) is that **two different concepts attach to it** — Tenant and scope of execution — each with its own meaning. The tree itself is just the naming layer.

**The two attachments, in one place.** This is the structural distinction from the other Auth concepts:

| Attachment | Meaning | Example | Cardinality |
| --- | --- | --- | --- |
| Tenant → Data Boundary | Jurisdictional anchor (legal home of the entity) | `bigcorp-eu` anchored to `eu` | 0..1 per Tenant |
| Workspace node → Data Boundary | Processing Boundary — runtime constraint on where work must run | A Workspace requires processing in `eu` or below | 0..1 per Workspace node |

Reconciliation at call time: Jurisdictional Boundary is the outermost envelope (no inner attachment can escape it); Processing Boundary drives Deployment selection. Conflicts (Workspace requires `us` but Tenant jurisdiction is `eu`) are resolved by Policy in the Behavior domain — typically rejected, as the jurisdiction provides a hard limit.

**Provenance.** Tree topology is gateway-owned (admin / IaC). The two attachments come from different sources: Tenant → Data Boundary at Tenant creation (`jurisdiction`); Workspace → Data Boundary declared in gateway config on the node. Topology is strongly consistent and very stable (geography rarely changes); attachments are eventually consistent and slowly-varying (deployment-rollout / data-migration / employee-relocation cadence).

**Default tree.** Cloud-region-aligned, recognized out of the box: `global → {us, eu, apac, …} → cloud-provider sub-regions`. Parent-as-cap subtree semantics — a Workspace requiring `eu` accepts any descendant.

**What a Data Boundary node carries**: tree position, a set of coarse **regulatory zones** the region falls under (`hipaa-eligible`, `gdpr`, `pci-dss`, …) — the key cross-flavor policies use to link Compliance to Data Boundary — and the same operational **state** machine as Workspace nodes (useful when a region is under incident response or being drained), plus a metadata bag.

**Required-ness.** Per-Tenant configuration like the WHAT trees: **disabled** (default for customers without geographic concerns), **optional** (enabled but not enforced), or **required** (every authenticated call must resolve a Processing Boundary — typically combined with `compliance_baseline ≥ pii`). Like Workspace required-ness, this can be conditional on what the call addresses ("Processing Boundary required when the resolved Provider is AWS Bedrock").

*Examples.*
- **No-geography customer.** Data Boundary tree disabled. No attachments anywhere.
- **Multi-region SaaS, observability-only.** Data Boundary tree enabled, optional. Workspaces don't enforce; the data is there for dashboards and cost-by-region rollup.
- **HIPAA tenant.** `bigcorp-hipaa` Tenant anchored (`jurisdiction`) to `us`. Every Workspace requires Processing Boundary in `us-east-1` or `us-west-2` (HIPAA-eligible regions per `regulatory_zones`). 
- **EU data residency.** `bigcorp-eu` Tenant anchored to `eu`. The Processing Boundary forces work onto `eu` Deployments — data residency follows the Tenant, not the caller.

*Peer terminology:* AWS Region as runtime constraint, Azure tenant region, Google Workspace data region, Cloudflare data localization. All cover the runtime-locus question. Okta tenant region and Entra tenant region carry a Tenant-level boundary distinct from per-user attributes — closest peer to the Jurisdictional Boundary concept.

## Workspace

The **WHAT** flavor of categorization. A node in a hierarchical, **gateway-owned** dimensional tree scoped within a Tenant. A Tenant has *one or more* Workspace trees, each representing a different dimensional axis (Project, Environment, Compliance, Criticality, plus custom kinds). Workspace nodes within a tree are arbitrary, dynamic, and mutable.

Data Boundary is *not* a Workspace tree — it's the [WHERE flavor](#data-boundary), a separate concept with its own multi-attachment story. The reserved Workspace kinds below are the WHAT-flavor axes only.

**Provenance.** Gateway is the source of truth — admin API / UI / IaC, strongly consistent, rich mutation surface (create / rename / archive / reparent / state transitions / overrides, all audited). **Change rate is wide-band:** a production Workspace lasts years, an ephemeral feature-branch Workspace lasts days. This is the key contrast with Group (narrow-band slow) — caching must admit both ends.

### Workspace trees

A Tenant has **one or more Workspace trees**, each representing a different dimensional axis. Each tree is independent: independent hierarchy, independent nodes, independent memberships. A scope of execution is in *one node per tree* it belongs to.

**Reserved tree kinds.** The framework recognizes a handful of canonical Workspace tree *kinds* (parallel to Group's named positions). Reserved kinds get framework-level support: default node sets, default policies, cross-tree policy rules.

Each tree has three configurable states: **disabled** (tree not enabled at all), **optional** (enabled; calls may or may not have a current node), or **required** (enabled; calls must resolve a current node or be rejected).

**Required-ness is conditional, not just global.** Base case is per-Tenant ("this Tenant requires every call to declare an Environment"). But required-ness can additionally be conditioned on what the call addresses — the resolved Provider, Model, or Deployment:

- *Per Provider:* "when routing to AWS Bedrock, the Compliance tree is required."
- *Per Model:* "when using a frontier-tier Model, the Project tree is required for cost attribution."
- *Per Deployment:* "when using `claude-opus-4-7@bedrock-hipaa-region`, the Compliance tree is required at level `phi` or above."

Required-ness is a function of (Tree × optional Provider/Model/Deployment), not a single flag. Enforcement is a Behavior Policy (Deny/Reject when missing); configuration lives on the Workspace tree definition.

| Reserved kind | Typical node structure | Default state |
| --- | --- | --- |
| **Project** | `foo > {foo-mobile, foo-web}, bar` | Enabled, optional |
| **Environment** | `non-production > {dev, staging, experimental}`, `production > {prod-canary, prod}` | Enabled with `dev / staging / prod`, optional (often flipped to required) |
| **Compliance** | `none < pii < phi < hipaa` (lattice-shaped; tree for simple cases) | Disabled (auto-enabled when Tenant `compliance_baseline` is set; required when enabled) |
| **Criticality** | `non-customer-facing`, `customer-facing > {beta, ga}` | Disabled (opt-in); optional or required depending on customer |

The framework does not prescribe *how* the current node for each tree gets populated on a call — that's the customer's auth integration's job. See [Membership and selection](#membership-and-selection) below.

**Custom tree kinds.** Customers can define their own Workspace tree kinds — `BusinessUnit`, `ServiceCategory`, `Tier`, `FeatureArea`, whatever fits the customer's dimensional needs. Custom kinds get the generic Workspace primitive (hierarchy, M:N membership, state, overrides) but no kind-specific defaults or cross-tree relationships.

**What framework recognition buys.** A reserved kind gets three things custom kinds don't: (1) **default node sets** (Environment ships `dev / staging / prod`, Compliance ships `none / pii / phi / hipaa / sox`); (2) **default policies** (a call in `prod` gets stricter retry / rate-limit / audit by default); (3) **cross-tree policy rules** within the WHAT flavor (high Criticality + prod Environment triggers specific routing). Cross-*flavor* rules like Compliance ↔ Data Boundary are a separate mechanism (see Data Boundary section + open questions).

Custom kinds get hierarchy + membership + policy attachment, but no kind-specific defaults or cross-tree rules. Selection — how the current node gets populated on a call — is **never** the framework's job, reserved or custom; always the customer's auth integration.

### What's on a Workspace node

With dimensional structure absorbed into trees, what remains on an individual Workspace node:

| Field | Meaning |
| --- | --- |
| `id`, `name`, `parent`, `children` | Position in the tree |
| `tree_kind` | Which tree this node belongs to (Project, Environment, …) |
| `state` | Operational state — `provisional`, `active`, `incident`, `throttled`, `frozen`, `archived` |
| `overrides` | TTL-bound dynamic mutations on otherwise-static fields |
| `metadata` | Open `string` → `string` map for non-policy attributes (description, owner email, alert channel) |

Note what *is not* a per-node attribute anymore: `environment`, `criticality`, `compliance_scope`. These previously appeared as typed Workspace attributes; in the multi-tree model they *are* trees of their own. The Workspace node's *position* in the Environment tree determines its environment value; no need for a separate attribute. `region` is also gone, but it didn't move into a Workspace tree — it became its own concept (see [Data Boundary](#data-boundary)).

A Workspace node *may* reference a Data Boundary node — that's the Processing-Boundary attachment (e.g., a `foo-prod` Workspace requires processing in `eu`). That reference is a cross-flavor link, not a typed attribute on the Workspace node itself.

**Hierarchy semantics within a tree.** Workspaces nest within a tree, arbitrary depth. Policies attached to a parent node apply to all descendants; **budgets compose** parent-as-cap-of-subtree (parent's budget caps the sum of children's). Mirrors AWS Organizations consolidated billing applied per Workspace tree.

### State and overrides

**State** is the operational mode of a Workspace node — orthogonal to tree position. Six values, applicable to any node regardless of tree:

| State | Meaning | Typical policy effect |
| --- | --- | --- |
| `provisional` | Just created, not yet finalized | Traffic admitted at minimum levels or not at all |
| `active` | Normal operation | Default policies apply |
| `incident` | Operational mode triggered by an active incident | Limits relaxed or removed; audit heightened; alerts escalated |
| `throttled` | Reduced capacity | Rate limits tightened |
| `frozen` | Read-only — budgets exceeded or admin-imposed pause | Traffic denied; state preserved |
| `archived` | Preserved for audit but inactive | All traffic denied; data retained for compliance period |

State transitions and overrides are the same category — imperative, audited mutations — at different granularities. **State** is coarse: one of six values on the node. **Overrides** are fine: temporary mutations on any policy-relevant field (rate limits, daily budgets, etc.), with an audit envelope and a TTL. Override wins over static; **TTLs are mandatory for risky overrides** (lifting limits, downgrading compliance) and auto-revert on expiry. The full data model for the envelope (who issued, when, reason, expiry) is implementation; conceptually, every mutation carries enough provenance to reconstruct and replay any policy decision later.

### Membership and selection

An Identity has memberships across zero or more nodes per Workspace tree. A scope of execution (Task or Session) may carry one current node per enabled tree, established by authentication.

**The auth context is the single source of truth.** The gateway reads what the customer's auth integration delivered — it doesn't declare, infer, or derive. How the integration populates Project / Environment / Processing Boundary / etc. is the customer's problem (IdP claims, service-account provisioning, auth-flow pickers — all valid, none preferred).

Per-tree behavior when no node is in the auth context:

- **Required tree** → call rejected. Deployment bug, not recoverable.
- **Optional tree** → tree doesn't apply; policies on its nodes don't fire.
- **Disabled tree** → not in the picture.

Gateway responsibilities stay narrow: enforce policy over a trusted context, audit, attribute. Not an identity provider, not a context resolver, not a debugger for the customer's auth deployment.

### Examples

- **Small customer, simple setup.** One Tenant, Project tree (`engineering`), Environment tree (`dev / staging / prod`). No Compliance, no Criticality, Data Boundary tree disabled. Three or four Workspace nodes total.
- **BigCorp.** Project tree (`engineering > platform-work > {foo, bar, baz}`), Environment tree (`dev / staging / prod`), Compliance tree (`none / pii / phi`). Data Boundary tree (the WHERE flavor, separate concept) enabled with `us / eu`. A call whose scope is `(foo + dev + none)` with Processing Boundary = `us` hits an intersection across three Workspace nodes and one Data Boundary node — policies on any of them apply.
- **Cross-functional project.** A Project node `ai-platform-launch` includes Identities from multiple Group trees (Engineering, Product, Marketing). The Project tree is gateway-owned and does not have to match the IdP-sourced Group hierarchy.
- **Regulated workload.** A Workspace node in the Compliance tree at `phi` references a Data Boundary subtree marked `hipaa-eligible` (via `regulatory_zones`) as its Processing Boundary. The cross-flavor link (Workspace ↔ Data Boundary) enforces that only HIPAA-compliant Deployments serve calls in this Workspace.
- **Incident mode (matches "upgrade Foo-prod to critical, no limits"):** `foo-prod` (Project tree node) transitions to state `incident` for 2 hours; rate limits lifted, alerts escalated. After 2 hours, auto-revert to `active`. The state is on the node, independent of any tree it is in.

### Peer terminology

AWS comes closest with the Organizations-OU + Cost-Categories pattern: one structural hierarchy plus orthogonal analytical dimensions. Our model promotes the analytical dimensions to also be hierarchical and enforced. Microsoft Entra has Administrative Units + Groups but no parallel concept for project/environment dimensions. Portkey, Auth0, and LiteLLM all use a single flat or shallow Workspace concept — none admits multiple orthogonal trees per Tenant.

## Identity

**TL;DR.** Identity carries *two chains* and a *pointer*. **Authorship** records who created the Identity (static, immutable, traces to a human). **Delegation** records who's invoking it for this call (dynamic, OBO-only, authority anchored to the Principal). **Stewardship** points at who's currently responsible (mutable, typically Team-level). **Spawn-authority** is a separate gate that runs before any delegation chain can exist. Skim the subsections below if you want the depth; the [worked scenarios](#worked-scenarios--pushing-the-concepts-end-to-end) at the end of the doc are the falsification tests.

The interface to an authenticated subject. The gateway needs four things from an Identity:

- **A subject claim** — who's calling. Single Principal *or* a delegation chain.
- **Memberships** — Tenant memberships (M:N), Group memberships within those Tenants (the WHO flavor), Workspace memberships across many Workspace trees (Project, Environment, Compliance, Criticality, custom — the WHAT flavor). All from the auth context.
- **Attributes** — `account_type` ∈ {`user`, `service_account`, `agent`}, locale, role, contractor flag, anything relevant for policy that isn't membership. *(Properties like "where the principal was authenticated from" — when needed for anomaly detection or audit annotation — live here as typed attributes, not as a structural Data Boundary attachment. The two senses of WHERE that are structural — jurisdictional and processing — attach to Tenant and Workspace respectively, not to Identity.)*
- **Authority context** — derived: what budgets, ACLs, quotas, and policies apply.

Identity is an *interface*, not a fixed shape. The concrete realization — IdP-issued vs cloud-IAM vs gateway-issued, JWT vs opaque token vs mTLS — is implementation. The doc layer sees only the interface.

**Scope: this is logical identity.** The physical layer — client IP, ASN, mTLS certificate, TLS session — is a separate concern with different policies (DDoS protection, geo-blocking, network rate limits, abuse detection). It's governed at the network edge *before* logical identity is even established; logical identity governs everything downstream. The two don't share a vocabulary or a decision pipeline.

**Three first-class kinds of Identity.** All three share the same interface (subject + memberships + attributes + authority); they differ in *where the identity comes from*:

| Kind | Provenance (today) | Maturity |
| --- | --- | --- |
| `user` | IdP (Okta, WorkOS, Microsoft Entra, Google Workspace, Auth0). SAML / OIDC / SCIM. | Mature; the industry has solved this. |
| `service_account` | Cloud IAM (AWS IAM Role, GCP Service Account, Azure Managed Identity), IdP service-principal features, or gateway-managed credentials. | Semi-mature; multiple competing standards. |
| `agent` | No standard. Currently: customer-wired (a control-plane the customer runs to provision agent credentials), vendor-issued (Anthropic's harness presents its own credential to us), or gateway-minted (the gateway acts as the IdP for agents it knows about). | **Active design question.** |

The gateway needs an answer for all three from day one, even though the agent answer is the most fluid — agent traffic is already material today (Claude Code, Codex CLI, custom agent runtimes), and the architecture has to admit it without retrofitting.

**Agents need extra treatment.** Service accounts and agents differ on five axes that matter for the model:

| Axis | Service account | Agent |
| --- | --- | --- |
| Credential lifetime | Long-lived, named | Often short-lived, dynamically spawned |
| Provisioning | Ahead of time | Sometimes per-user-session, at runtime |
| Acts on whose behalf | Itself | Usually a different Principal |
| Authority scope | Its own | Bounded by the Principal's |
| Spawn authority | Implicit in provisioning | A separate authorization at spawn time, before any chain can exist |

These differences show up at audit, policy, and cost time. Keeping `agent` as a distinct `account_type` makes them addressable.

**Behind any agent action sit three distinct identity roles** — separating them is what makes the audit story honest. Don't confuse this with the three *account kinds* above; these are roles in a single agent's lifecycle, all played by Identities of varying kinds:

- **The agent identity itself** — what it *is* (credential, attestation). E.g., `claude-code-v2.3`.
- **The author** — *who created* the agent identity. Static, immutable, part of the [authorship chain](#authorship-chain--the-static-side-of-identity) below.
- **The spawner** — *who's allowed* to bring this agent into being for a given call. Per-call check, separate from per-call OBO. Alice spawning Claude Code → Alice is the spawner and becomes the chain's Principal.

The three roles are independent and close the lifecycle: the spawner-check prevents the chain from being *created* without authorization; the author makes the creation *traceable*; commitment #4 (below) prevents the agent (Actor) from *expanding* authority once a chain runs.

**Uniformity.** All three kinds share the Identity interface and can occupy Principal or Actor slots. Kind is metadata, not a separate concept.

### Authorship chain — the static side of Identity

The Auth domain runs two chains, not one. The **delegation chain** (next subsection) answers *"whose authority is invoked for this call?"* — per-call, dynamic. The **authorship chain** answers *"who brought this Identity into being?"* — per-Identity, static, immutable. Together they deliver what mission control needs from Auth: **complete auditability and control.** Every action is traceable through delegation to its Principal; every non-human Identity in the chain is traceable through authorship to a human gate. No action ever lacks both a delegation account and an authorship account.

**The mechanism.** Every Identity carries an immutable `created_by` reference to the Identity that created it. Chained, this forms an *authorship tree rooted at humans*: a human has no `created_by` (root); a service or agent has the Identity that provisioned it. Cross-Tenant case (Claude Code from Anthropic): the chain crosses the Tenant boundary and bottoms out at a human in Anthropic's Tenant — recorded, verifiable, but external to ours.

**Three interface commitments on authorship.** These close the concept-level model. Implementation behind them is open.

1. **Every non-human Identity has a `created_by`; chains bottom out at humans.** No exceptions. An Identity with no creator must itself be a human (`account_type = user`). Anything else is a structural error — an Identity that came into being with no human gate behind it cannot exist in the model.

2. **Authorship is immutable.** Set at Identity creation; never changes. Transfers (Alice's ownership passes to Bob) are modeled as a *new Identity with explicit transfer-event metadata referencing the old one*, not as an in-place authorship rewrite. This is what makes the chain replay-able: historical actions are always traced through the authorship that existed at action time, not whatever the chain looks like today.

3. **Blueprint-and-instance is a first-class distinction.** Some Identities are **blueprints** — the credential-holder, often vendor-issued or IT-provisioned, persists across many calls. Others are **instances** — per-session, per-spawn, derived from a blueprint. Blueprints have authorship in the usual sense (created by an admin or vendor). Instances have authorship in *two parts*: the blueprint they derive from + the spawning Identity at the moment of instantiation. This adopts the pattern Microsoft Entra Agent ID shipped May 2026 and addresses the recursive-autonomy problem traditional service-account models can't (where chain length is bounded by org-chart depth).

**Why each commitment matters:**

- **#1** is the audit invariant. Without it, an agent could exist with no human gate behind it — and there's no answer to *"who's accountable?"* when it goes wrong. NIST's emerging non-repudiation work for AI agents (NCCoE concept paper, Feb 2026) names this directly.
- **#2** keeps the audit replay-able. Mutable authorship means action-time trace ≠ audit-time trace — the same failure mode as impersonation in the delegation chain.
- **#3** is the structural fix for the "shared credential, many instances" pattern vendors are converging on. Without the split, blueprint compromise blast-radius is unbounded; with the split, it's observable and per-instance attenuated tokens (RFC 8693-style downscoping at spawn) bound it.

**Precedents.** Each commitment has deployed precedent: per-resource `created_by` (Entra Agent ID's `parentAgentId`, GCP service accounts' `creator` — AWS IAM is the cautionary case, creator only in CloudTrail, which is why every team bolts on a `created-by` tag); per-instance attenuated tokens at spawn (AWS STS session policies, Entra Federated Identity Credentials, OAuth Token Exchange [RFC 8693](https://www.rfc-editor.org/rfc/rfc8693) — same downscoping pattern in three ecosystems); GitOps as authorship surface (SPIFFE/SPIRE, Crossplane, Pulumi, Terraform — PR approval is the human gate, `git blame` is the audit trail); two-chain separation in audit records (GitHub Actions OIDC splits `actor` from `workflow_ref`, cloud trust policies key on each independently); cross-Tenant attestation at the boundary (App Store Team IDs, OAuth `software_statement` [RFC 7591](https://datatracker.ietf.org/doc/html/rfc7591#section-2.3), SPIFFE federation — the chain bottoms out at "we accept this issuer" rather than following into the foreign domain).

### Stewardship — current responsibility for an Identity

Authorship is *historical and immutable* — "who created this Identity, on what date." That's load-bearing for audit replay (an action by Bob's agent in 2024 is attributable to Bob-of-2024 even if Bob has since left the company). But the same chain that's perfect for replay is wrong for *current operations*: when `research-agent-v3` misbehaves today, the answer to "who do we page?" cannot be "Bob, who left in 2026."

**Stewardship is the parallel, current, mutable side.** Same Identity carries both. Authorship records *origin*; Stewardship records *current responsibility*. Different audit invariants, different cardinality at the leaf.

**The asymmetry with authorship — different cardinality, different purpose:**

| Concept | At the leaf must be | Why |
|---|---|---|
| **Authorship** | Exactly **one** human | Origin story — one person clicked "create" at one moment. Audit replay needs that single link to be replay-able. "Bob and Carol jointly created this" isn't a real event shape. |
| **Stewardship** | A **non-empty set** of active humans (typically via a Team / Group) | Current responsibility — most ops resources are team-owned in practice. Forcing a single human invents fake single-points-of-failure ("least-junior person who got stuck with it"). |

**Three interface commitments on stewardship:**

1. **Every non-human Identity has a current steward that resolves transitively to at least one active human.** "Resolves to" follows Group membership — a Team-steward resolves to the Team's current active members. *Orphaned state = the steward resolves to an empty set*: a Team with no active members, or a User whose Identity is deactivated. Orphan is a structural error; the framework detects and fires reassignment policy.

2. **Stewardship transitions are Imperative Actions, audited.** Each transfer carries a full audit envelope — who triggered it, when, why, prior steward. Same shape as Workspace overrides. Mutable but never silent.

3. **Stewardship defaults to authorship-or-authorship's-Team at creation; diverges via explicit transfer.** When Bob creates `research-agent-v3`, the initial steward defaults to either Bob himself or Bob's Team (per-Tenant config choice, with Team as the likely default for most customers — see open questions). Over time, the stewardship may shift while authorship stays frozen at Bob.

An Identity therefore carries both the immutable authorship reference (set once at creation) and a separately-tracked current-steward reference with a transition history. Authorship records who created the Identity and when; stewardship records who is responsible *today*, plus how it got that way.

**Why Team-as-steward is the natural default.** If Bob's stewardships are all held at the Team level, Bob leaving the Team removes him from the Team's active members automatically — the Team still has members, no orphan, no reassignment fires. Stewardship survives individual turnover gracefully. The model matches how customers actually operate; insisting on a single human steward would force fake assignments or constant churn.

The User-as-steward case is the explicit exception (e.g., regulated environments that mandate a single named accountable human). When that User's Identity deactivates, the orphan policy fires immediately.

**What happens when Bob leaves.** When the IdP signals that an Identity has been deactivated, the model needs only to detect the structural state change: for each Identity whose steward previously resolved to Bob, check whether it still resolves to at least one active human. Team-stewarded Identities usually still do (the Team has other members) — nothing fires. Individually-stewarded Identities become orphaned, and the per-Tenant reassignment policy fires. The *commitment* is that orphan detection fires structurally; *which* policy resolves the orphan is configuration.

**Stewardship is operational metadata, not per-call auth context.** The trust line still applies — stewardship is *not* read at request time for authorization. It's read at operational moments: orphan detection, alerting, admin UI, incident response. The per-call authorization model stays clean; stewardship lives alongside it as the "who do we contact" answer.

**Precedents and parallels.** The historical-vs-current split is universal in mature systems: Git (commit author immutable vs repo maintainers mutable); AWS IAM (CloudTrail creator immutable vs `Owner` tag mutable, bolted on by every enterprise); GitHub repos (creator vs Admin role); npm packages (`publisher` vs `owners`); Kubernetes (`creationTimestamp` + creator annotation vs `ownerReferences`). All five say the same thing: *both* concepts are needed. The model commits the same shape for nanogateway Identities.

### Delegation chain — the dynamic side of Identity

**Four interface commitments** close the concept-level model:

1. **OBO-only. Principal is immutable across the chain.** Delegation means "Actor acts *on behalf of* Principal" (RFC 8693 on-behalf-of semantics) — never "Actor *becomes* Principal" (impersonation). The Principal slot is fixed across any chain; only the Actor list grows. Impersonation is **not** in the model — it's a confused-deputy generator in a multi-agent context, and every deployed OBO system (Microsoft Entra, RFC 8693 in practice, Anthropic MCP) treats it as the dangerous mode. If a customer ever needs an admin "act-as" capability, it goes through a configuration-gated mechanism, not by mutating a normal chain's Principal.

2. **Policies attach to chain elements freely; the framework prescribes no canonical chain-keying.** When a rate-limit, budget, or ACL policy decides which slot of the chain to key on — Principal, current Actor, the whole chain as a compound key, or a Workspace node any of them reaches through — that's a policy-author decision. The framework exposes the chain in full to the policy layer and does not pre-collapse it. Same shape as how Workspace memberships work: policies attach to whatever node fits the customer's question. **The customer's Policies are the delegation surface** — what the customer authors here is *what control they extend to the gateway to exercise on their behalf.* Every Action the gateway takes traces back to the Policy that authorized it; see [Behavior → Action](behavior.md#action) for the delegation-source recording.

3. **One Principal per gateway call.** A gateway call resolves to *one* Principal and one ordered Actor chain. A batching agent that legitimately combines work from multiple users into one batch LLM call must split into multiple gateway calls — one per Principal. Multi-Principal chains are not in the model. This is a constraint on how callers compose with the gateway; the gateway itself stays simple.

4. **Authority comes from the Principal slot. Actors don't expand authority.** Group / Workspace / Tenant memberships that grant authority are taken from the Principal only. Actor memberships are tracked for audit but **not used for authorization**. Per-Actor policies may *attenuate* ("this agent never calls Bedrock") but never *expand*. Without this, a broadly-permissioned Actor invoked from a low-authority Principal would be a bypass vector — commitments #1 and #4 together make delegation safe. The rule is about *use* not *shape*: an Identity still carries its memberships in the data model, but they only count when that Identity is the chain's Principal.

*Design reference points (not couplings):* RFC 8693 OAuth 2.0 Token Exchange (the `act` chain shape); Microsoft Entra On-Behalf-Of (most-deployed enterprise OBO); Anthropic MCP (forbids token passthrough, OAuth 2.1 resource-server model); Google A2A (transport + discovery, identity propagation punted to auth scheme — confirms delegation must be modeled at the gateway, not at the wire protocol).

### Identity examples

(All three `account_type` values mixed to show the uniformity. Traffic shape noted in parens for context.)

- **One-shot LLM call.** *(LLM-call traffic.)* Alice logs in via SSO, or a CI runner authenticates with its own credential. Length-1 chain: `{Principal: Alice (User), Actor: Alice (User)}` or `{Principal: ci-runner (Service Account), Actor: ci-runner (Service Account)}`. The framework treats them identically.
- **Human via agent.** *(Customer-orchestrated agent loop.)* Alice uses Claude Code. The chain reads as **"Claude Code on behalf of Alice"**: `{Principal: Alice (User), Actor: claude-code (Agent)}`. Authority comes from Alice (commitment #4): Alice's Group / Workspace / Tenant memberships are what the gateway uses for authorization. The Claude-Code Identity is tracked for audit and may carry per-Actor attenuation policies ("never call Bedrock" / "Workspace `dev` only"), but its own memberships, if any, do not expand the chain's authority.
- **Service driving an agent.** *(Customer-orchestrated agent loop.)* A CI pipeline runs a coding agent against a repository: `{Principal: ci-runner (Service Account), Actor: claude-code-in-ci (Agent)}`. Non-human Principal, agent Actor — the framework treats the same shape as the previous case.
- **Agent-initiated.** *(Autonomous customer-orchestrated agent.)* A long-running research agent, provisioned by the platform team, kicks off scheduled work on its own: `{Principal: research-agent (Agent), Actor: research-agent (Agent)}`. No human in the chain. Authority comes from the agent's own memberships and overrides. **This is the case current frameworks handle worst** and the one our model has to admit cleanly.
- **Vendor agent.** *(Vendor-managed sessioned runtime.)* Alice uses Anthropic Managed Agents; the vendor's harness makes inner LLM calls. For calls visible to us: `{Principal: Alice (User), Actor: anthropic-managed-agent (Agent, cross-Tenant)}`. Cross-Tenant Actor — the agent lives outside our Tenants but presents an identity we accept by contract. Multi-hop chains (sub-agent invokes sub-sub-agent) extend the Actor side; the Principal stays at the root.

*Peer terminology:* AWS IAM User / Role / Service Account (the User-vs-Service-Account split, plus IAM Role for assumed identities), Microsoft Entra User + Service Principal, OAuth `sub` + `act` claims (RFC 8693), Kerberos S4U2Self / S4U2Proxy.

## Execution Context — what a call resolves to

Everything above — Tenant, Group, Data Boundary, Workspace, Identity — is *structure*. The **Execution Context** is the **resolved, per-call bundle** of that structure: the one object a single call operates under, produced once at the call's start and read by everything downstream. It is the concrete noun for what the rest of this doc calls "the trusted auth context."

**An Execution Context binds, for one call:** the **Identity** (the delegation chain — Principal + Actors), the current **Tenant** context, the resolved current nodes in each enabled **Group / Workspace / Data Boundary** tree (the WHO / WHAT / WHERE), and the Identity's **attributes**. Authority is read from the Principal slot ([commitment #4](#delegation-chain--the-dynamic-side-of-identity)); the memberships and attributes are the gateway-authoritative WHAT/WHERE, not whatever a credential claimed.

**Auth is two phases over this object, and they are distinct:**

- **Authentication *resolves* it.** A credential (an API key, an IdP token, an mTLS cert) is turned into an Execution Context — **resolve-or-absent**: a missing or invalid credential leaves it unresolved, but authentication itself **never rejects**. *Who* established the credential (the authenticator) is separate from *what* the Context contains: the credential gives a subject; the gateway's **directory** is authoritative for the memberships/roles/attributes (the WHO→WHAT step) — for a *known* subject it **overrides** whatever the credential claimed. **Adapters vary in behavior here:** a *stored-credential* adapter (API key) only **looks the subject up**; an *external-assertion* adapter (IdP) may **JIT-provision** an unknown subject on first contact and **seed its initial memberships/roles from the assertion's claims** (the claim-mapping *is* a provisioning policy), after which the directory is authoritative. What's uniform is the *shape* produced and the authorization written over it — not what each adapter does to populate it.
- **Authorization *consumes* it.** Policy decides — per target, per endpoint — by reading the Execution Context. "Reject when absent" is one policy among many, not something baked into authentication. (See [Behavior → authentication resolves, authorization decides](behavior.md#plugin--capability).)

**Resolution is expensive, so the Execution Context is the cacheable unit.** Turning a subject into the full Context means a directory lookup (aggregating memberships across trees). It is cached keyed by the credential; because the directory is the single writer, a change to a user invalidates precisely. (Distributed deployments invalidate via the directory's change feed.)

**Implementation is open** — the realization (a struct carried in-process, a signed token, a row) is not the concept. What's load-bearing: a call resolves to *one* Execution Context, it is the trusted basis for every enforcement decision, and it grows as the model grows (today a single Identity; tomorrow the full delegation chain) without changing what consumes it.

## The trust line — enforced vs. advisory

The single most important rule in the Auth domain:

**Anything in the trusted auth context can be enforced. Client-supplied data on the call cannot.**

The *trusted auth context* — the **Execution Context** above — is the set of facts the gateway receives from the customer's auth integration when a credential authenticates: Tenant + typed attributes (incl. Jurisdictional Boundary anchor), Group memberships + IdP-mapped attributes (WHO), Processing Boundary if a Workspace declares one, Workspace memberships across all enabled trees (WHAT), Identity (including delegation chain). Plus the dispatch-side context the gateway resolves from configured Providers / Models / Deployments / Wire Formats. All of it is established before the gateway accepts a call and stays trustworthy for that call's lifetime.

The *call payload* — the client-supplied content (body, headers, Tags when over HTTP) — is exactly that, client-supplied. Useful for attribution, rollup, advisory policies, dashboards. Not for enforcement.

A Cost Category that combines auth-context dimensions with Tags has the same trust ceiling as the Tag underneath it. *Customers who want strict enforcement model their dimensions as Workspace trees and configure their auth integration to populate them; customers who want flexibility use Tags.*

## Diagram: where policies can attach

```mermaid
graph LR
    subgraph Enforced["<b>Enforced (auth context)</b>"]
        direction TB
        T["<b>Tenant</b><br/>+ service_tier<br/>+ compliance_baseline<br/>+ jurisdiction (Data Boundary ref)"]
        G["<b>Group</b> (IdP-sourced, WHO)<br/>hierarchical<br/>+ department / cost_center / role"]
        L["<b>Data Boundary</b> (gateway-owned, WHERE)<br/>region tree<br/>referenced by Tenant / Workspace"]
        W["<b>Workspace</b> (gateway-owned, WHAT)<br/>across multiple trees<br/>+ state + overrides"]
        I["<b>Identity</b><br/>+ memberships (Tenant / Group / Workspace)<br/>+ authorship chain (static)<br/>+ delegation chain (per call)"]
        R["<b>Dispatch side</b><br/>Provider / Model / Deployment /<br/>Wire Format"]
    end

    subgraph Advisory["<b>Advisory (declarative)</b>"]
        direction TB
        Tag["<b>Tag</b><br/>per-call, client-claimed"]
        CC["<b>Cost Category</b><br/>rollup over Tag / Workspace<br/><i>trust ceiling = lowest input</i>"]
    end
```

## User stories

| Story | Mechanism | Enforced? |
| --- | --- | --- |
| "Dev workloads capped at $100/mo, total across all engineering teams" | Budget Policy on `dev` node in Environment Workspace tree; cross-cutting via tree membership, no predicates | Enforced |
| "Contractors can only use Haiku-class models, never frontier" | Identity attribute `is_contractor` (IdP claim) → ACL Policy denying Deployments above a cost tier | Enforced |
| "HR data never touches non-EU Providers" | Compliance tree at `pii` + Processing Boundary = `eu` (Workspace → Data Boundary); ACL gates Deployment selection. Works for indirect/agent traffic — gate is on Deployment, not the LLM call | Enforced |
| "Free-tier 1k req/day, pro 100k, enterprise unlimited" | Tenant `service_tier` attribute → Throttle Policy keyed on attribute | Enforced at contract time |
| "Anything tagged `experiment = true` is rate-limited to 10/min" | Tag-based Throttle | **Advisory** — client could stop tagging |
| "Contractor Alice works for ACME and BigCorp; each sees only her work for them" | Identity ↔ Tenant M:N; per-call current-Tenant context drives audit and billing | Enforced |
| "Upgrade `foo-prod` to incident mode — no limits — for 2 hours" | State transition on `foo-prod` (Project tree): `state → incident`, `ttl=2h`, with audit envelope; auto-revert | Enforced via Workspace state |
| "For our `accounting` service that touches PII, route to Bedrock us-east, audit to a separate SIEM" | Workspace `(Project=accounting, Compliance=pii)` + Processing Boundary = `us-east-1`; three independent policies (routing / ACL / observability) intersect | Enforced across two Workspace trees + Data Boundary |
| "Bob who provisioned research-agent-v3 left the company — we want all his agents to keep working but to be owned by the team now" | **Authorship** stays at `bob@bigcorp` (immutable, replay-able audit). **Stewardship** transfers: if it was already Team-level (`research-engineering@bigcorp`), nothing happens — the Team still has members. If it was Bob-individually, the per-Tenant reassignment policy fires (default: parent Workspace owner; alternatives: manager-of-record / authorship's-Team / freeze). Transfer carries an audit envelope. | Enforced via Stewardship — Imperative Action on offboarding signal |

## Worked scenarios — pushing the concepts end-to-end

The user stories above show one mechanism each. The scenarios below put the *full model* through three concrete situations — multi-Tenant work, an autonomous agent gone wrong, and a HIPAA workflow. Each one is the falsification test: *does the model handle this without introducing new concepts?*

### Scenario 1: Contractor across two Tenants

Alice is a contractor for both ACME and BigCorp. Each customer must see only her work for them — no cross-leak.

**Setup.**

- Two Tenants: `acme-inc` (`jurisdiction = us`, `compliance_baseline = none`) and `bigcorp` (`jurisdiction = eu`, `compliance_baseline = pii`).
- Identity `alice` has `account_type = user`, memberships in both Tenants (Identity ↔ Tenant is M:N). Her authorship chain: `alice → null` — she's a human, the root.
- In `acme-inc`: alice is a member of Group `engineering > frontend-team`, Workspace `(Project = acme-portal, Environment = staging)`.
- In `bigcorp`: alice is a member of Group `consulting > external-partners`, Workspace `(Project = bigcorp-dashboard, Environment = prod, Compliance = pii)`.

**Per-call resolution.**

Alice authenticates with credentials her contracting agency federated into both Tenants. The auth flow she chose (or the subdomain / explicit header) tells the gateway which is the current Tenant for this call.

**Case A: Alice working on the BigCorp dashboard.** Current Tenant resolves to `bigcorp`; her Identity chain is length-1 (no delegation); within `bigcorp` her Group is `consulting > external-partners` and her Workspace scope is `(Project=bigcorp-dashboard, Environment=prod, Compliance=pii)`. The Jurisdictional Boundary is `eu` (from `bigcorp.jurisdiction`), and the Processing Boundary is `eu` (the `Compliance=pii` node references the eu subtree).

What the model does: the Jurisdictional Boundary is the outer envelope — no Processing Boundary can escape it. The Processing Boundary drives Deployment selection, so only `eu` Deployments serve this call. Authority comes from Alice (Principal): her `external-partners` Group memberships and her bigcorp Workspace memberships. Her ACME memberships are *not used* — different Tenant, different current-Tenant context. Billing rolls up to bigcorp; the audit log records `current_tenant = bigcorp`, `Identity = alice`, `Workspace = (bigcorp-dashboard, prod, pii)`.

**Case B: same Alice, immediately switches to working on ACME.** Current Tenant resolves to `acme-inc`; her Group becomes `engineering > frontend-team` (within ACME's tree); Workspace scope is `(Project=acme-portal, Environment=staging)`. Jurisdictional Boundary is `us` (from `acme-inc.jurisdiction`); no Processing Boundary (ACME doesn't declare one). Her engineering-team memberships apply, her bigcorp memberships are not used, billing rolls to acme-inc, audit is isolated. **No cross-Tenant leak** — the current-Tenant context decides everything.

**What this exercises.** Identity ↔ Tenant M:N; current-Tenant context per call; Jurisdictional Boundary as outer envelope over Processing Boundary; per-Tenant Group and Workspace memberships; Compliance ↔ Data Boundary cross-flavor link; audit isolation between Tenants.

**What would break this if we got the model wrong.** A single Identity directory across Tenants (would leak memberships). A single Workspace tree shared across Tenants (would leak project structure). Jurisdictional Boundary as a per-call selector instead of a hard envelope (the EU contract would be violable). A single audit log without current-Tenant scoping (would mix billing). The concept-level decisions we made early — Tenants as hard boundaries, M:N Identity↔Tenant, per-Tenant trees — are what make this scenario routine instead of a special-case feature.

### Scenario 2: Autonomous research agent goes wrong — full audit replay

A long-running research agent at BigCorp made 500 unexpected calls to expensive frontier models overnight. Cost: ~$8k. The CISO wants three things by morning: *who's accountable, what authorized this, can we contain it.*

**Setup (before the incident).**

- Identity `research-agent-v3` is a persistent agent (the **blueprint**), provisioned by IT a year ago.
- Authorship chain: `research-agent-v3 → bob (IT admin, account_type=user) → null`. Bob is the human gate, in `bigcorp` Tenant.
- Workspace memberships of `research-agent-v3`: `(Project = research-prod, Environment = prod)`. The `research-prod` Workspace has `daily_budget = $200`, `state = active`.
- Spawn-authority: at provisioning time, Bob authorized `research-agent-v3` to spawn `instance` Identities on a 6-hour schedule. Each instance derives from the blueprint (so it inherits authorship: `research-agent-instance-XXX → research-agent-v3 → bob → null`).
- The agent runs in autonomous mode: each instance's chain is `{Principal: research-agent-instance-XXX, Actor: research-agent-instance-XXX}` — agent-initiated case.

**What happened.** A prompt-injection vulnerability in the agent's task corpus caused it to interpret a paper title as a directive to "evaluate this against every model we have." It spawned its scheduled instance, started a chain of calls comparing outputs across frontier models, and looped through 500 of them before the schedule ended.

**The audit replay.**

What the CISO asks:

1. *Who's accountable?* → Trace the **authorship chain** of any of the offending instances. `research-agent-instance-1247 → research-agent-v3 → bob (human, bigcorp Tenant)`. Bob is accountable as the human gate. The blueprint is what's compromised; he's the one who provisioned it.

2. *What authorized this?* → Three records, all in the trusted auth context:
   - **Spawn-authority at provisioning:** Bob had `AgentIdentity.Create` permission and exercised it a year ago on `research-agent-v3`. Recorded with timestamp + Bob's Identity + the spawn parameters.
   - **Spawn at runtime:** `research-agent-v3` had spawn-authority for instances (granted at provisioning) and used it last night to spawn `research-agent-instance-1247`. Recorded.
   - **Per-call authority:** Each instance's calls drew authority from its own memberships (Principal = itself, the agent-initiated case). Its memberships were `Project = research-prod, Environment = prod`.

3. *Was this within scope?* → Workspace `research-prod` had `daily_budget = $200`, `state = active`. The 500 calls exceeded $200 around 12:30 AM. **The Workspace should have transitioned to `frozen` then.** That it didn't is either a Behavior-domain bug (budget enforcement) or evidence the budget was raised via override. Audit replay can answer: query `research-prod`'s state history + override history for the night. (If there's an override `daily_budget = $unlimited, ttl = 8h, issued_by = alice@bigcorp, reason = "monthly evaluation cycle"` from 6 PM, that's the cause — and Alice is the second human in the audit trail.)

4. *Can we contain it?* → Three containment options the model gives us, in order of severity:
   - **Revoke the blueprint** (`research-agent-v3.state = archived`). All current and future instances stop. Per the blueprint-vs-instance split, this is the structural panic button.
   - **Freeze the Workspace** (`research-prod.state = frozen`). Limits all traffic in this scope, regardless of which Identity submits it. Lighter touch — keeps the agent alive but stops the spend.
   - **Revoke Bob's spawn capability** (`bob.permissions ÷= AgentIdentity.Create`). Prevents future similar incidents but doesn't stop the current one.

**What this exercises.**

- **Authorship chain (autonomous case):** the agent's Principal slot is itself; the *human gate* is one hop away via authorship, not via delegation. This is exactly the case "current frameworks handle worst" — and the model handles it cleanly because authorship is a separate, mandatory chain.
- **Blueprint-vs-instance split:** offending calls are by instances; revocation operates at the blueprint level; blast radius is observably bounded.
- **Spawn-authority recorded at two layers:** Bob's `AgentIdentity.Create` capability at provisioning; the blueprint's spawn permission at instance creation. Both are queryable, both are in the trusted auth context.
- **Workspace state machine for containment:** `frozen` exists because incident response needs an instant "stop traffic in this scope" action that doesn't require revoking identities.
- **The trust line:** every claim above lives in the auth context. No part of this trace depends on client-supplied data.
- **Complete auditability:** the CISO's three questions all have answers in the model itself, not in some best-effort log scrape.

### Scenario 3: HIPAA workflow — Data Boundary at two layers

BigCorp's healthcare division processes PHI via a clinician using Claude Code. The model has to enforce: only HIPAA-eligible regions process the data, only Compliance-cleared identities can access it, only PHI-eligible Deployments serve the LLM calls, and the full chain is audited to the SIEM the compliance team owns.

**Setup.**

- Tenant: `bigcorp-health`. Attributes: `jurisdiction = us` (Jurisdictional Boundary — hard envelope), `compliance_baseline = hipaa`.
- Because `compliance_baseline = hipaa`, the Compliance Workspace tree is auto-enabled and required. The Data Boundary tree is enabled with Processing Boundary required.
- Identity: Dr. Smith (`account_type = user`). Authorship chain: `dr-smith → null` (she's a human). Group: `clinicians > pediatrics`. Workspace memberships: `Patient-A` (custom `Customer` Workspace tree node) and `Compliance = phi`.
- Compliance node `phi` references the `hipaa-eligible` Data Boundary subtree via the Processing Boundary attachment. `hipaa-eligible` = `us-east-1, us-west-2` (per the `regulatory_zones` attribute on each Data Boundary node).
- Available Deployments: `claude-opus-4-7@anthropic-us-east-1` (Anthropic-direct, HIPAA-eligible), `claude-opus-4-7@bedrock-us-west-2-hipaa` (Bedrock with BAA, HIPAA-eligible), `claude-opus-4-7@anthropic-eu-west-1` (EU, NOT HIPAA-eligible for US PHI). A routing Policy filters to the eligible set.

**The call.** Dr. Smith asks Claude Code to summarize Patient-A's medical record. The chain reads as "Claude Code on behalf of Dr. Smith" — Principal is Dr. Smith (User), Actor is an ephemeral Claude Code instance. The Claude Code instance's authorship chain traces back through its vendor blueprint to an Anthropic admin (cross-Tenant); Dr. Smith's authorship is trivial — she's a human, the root. Workspace scope is `(Customer=Patient-A, Compliance=phi)`. Jurisdictional Boundary is `us` (from `bigcorp-health.jurisdiction`). Processing Boundary is `hipaa-eligible` (the Compliance=phi node references that Data Boundary subtree).

**What the model does, in order.**

1. **Auth context resolution.** The customer's auth integration delivers: Identity = dr-smith, current-Tenant = bigcorp-health, Workspace memberships = (Patient-A, phi). Required trees that resolved: Group ✓, Compliance ✓ (auto-required by `compliance_baseline = hipaa`), Processing Boundary ✓ (required by HIPAA). Required-but-missing would reject; everything's here.

2. **Tenant envelope check.** `Jurisdictional Boundary = us`. The call must dispatch within `us`. Holds for all candidate Deployments except `anthropic-eu-west-1` — filtered out.

3. **Processing Boundary drives Deployment selection.** `hipaa-eligible` accepts `us-east-1, us-west-2`. The remaining Deployments are both eligible. The routing Policy picks one (say `claude-opus-4-7@anthropic-us-east-1`).

4. **Compliance Policy gates the call.** `Compliance = phi` triggers heightened audit: the call's audit envelope is routed to the compliance team's SIEM (the bigcorp-health audit destination policy uses the `Compliance` node for routing).

5. **Authority anchored to Principal.** Dr. Smith's memberships (pediatrics clinicians, Patient-A access, phi clearance) decide whether this call is allowed. The Claude-Code agent's memberships, if any, are *ignored* — commitment #4.

6. **Audit record carries both chains.** Delegation: claude-code on behalf of dr-smith. Authorship: dr-smith is a human (root), claude-code-instance traces to claude-code-blueprint to an Anthropic admin (cross-Tenant). The SIEM gets both, separately queryable.

7. **Spawn-authority was checked when Dr. Smith launched Claude Code.** Policy: "users in `clinicians` Group can spawn `claude-code` agents scoped to Patient-tree Workspaces where they have membership." The spawn happened cleanly; the audit envelope of the spawn event references the spawning Identity (Dr. Smith) and the Patient-A Workspace context.

**What this exercises.**

- **Both senses of WHERE working together:** Jurisdictional Boundary as the outer envelope (Tenant level); Processing Boundary driving Deployment selection (Workspace level). The same Data Boundary tree referenced at two distinct layers; both must agree.
- **Cross-flavor link (Compliance ↔ Data Boundary):** the Compliance=phi node references the hipaa-eligible Data Boundary subtree. This is exactly the open question we flagged about cross-flavor relationships — and it's solved here by the Workspace→Data Boundary attachment, no special predicate.
- **Required-ness composes:** Compliance is required because Tenant `compliance_baseline = hipaa`; Processing Boundary is required because we configured it. Both must resolve, or the call is rejected at auth time.
- **Authority from Principal + authorship from chain:** Dr. Smith's authority is what matters per #4; her authorship is trivial (she's human, root); the agent's authorship traces cross-Tenant to Anthropic — recorded but not in our Tenant's accountability chain.
- **The trust line:** every gate above is in the auth context. Body-level claims (the prompt text) are advisory; the gating decisions are enforced.
- **Audit destination chosen by Workspace.** Compliance team's SIEM is the destination because the Compliance node points there; the bigcorp-health team's regular audit destination is unaffected.

**Why each commitment in the model matters here, in one line each.**

- Tenant as hard envelope → US data residency isn't violable.
- Three flavors as three concepts → Compliance + Data Boundary + Identity all enforce independently; no conflation.
- Two senses of WHERE separated by layer → the Tenant-level envelope can't be violated by Workspace-level routing.
- Authority from Principal slot only (commitment #4) → the agent doesn't bring memberships that bypass Dr. Smith's clearance.
- Authorship chain → SIEM record traces every Identity to a human (Dr. Smith here, Anthropic-admin on the agent side).
- Spawn-authority separate → the spawn moment is recorded as its own event with its own audit envelope.

This is what we mean when we say the Auth domain delivers **complete auditability and control.** Six pieces of the model converged on one call, each enforcing one slice of the HIPAA contract, all in the trusted auth context. Nothing client-supplied. Nothing best-effort. The audit replay tomorrow morning is structurally complete — not a feature we shipped, the shape of the model.

## Open questions

What's still open at the concept level. Implementation behind settled interfaces is out of scope for this doc.

| Concept | Open question |
| --- | --- |
| Tenant | Consolidated billing semantics — what else crosses the Tenant boundary for multi-Tenant customers (audit, identity directory, configuration sharing)? |
| Data Boundary | Multi-tree per Tenant — regulatory zones vs. cloud regions vs. network zones as separate trees? |
| Workspace | Conditional required-ness scope — which of Provider / Model / Deployment can required-ness condition on? |
| Workspace | Cross-tree and cross-flavor relationships — which the framework ships; how do custom Workspace kinds participate? |
| Identity (stewardship) | Default at creation — creator-as-steward (User) vs creator's-Team-as-steward (Group)? Structural consequence: whether stewardship is naturally collective or single-human. |
| Naming | "Workspace" / "Stewardship" — keep or rename. |

## The thesis of the Auth domain

**Complete auditability and control.** Every action traceable through delegation to its Principal, every non-human Identity traceable through authorship to a human gate, every spawn explicitly authorized, every authority decision anchored to the Principal slot only, every Identity having a current steward reachable when something goes wrong. Three flavors as three concepts, WHERE attached at two layers, Identity carrying two chains plus a Stewardship pointer, trust line sharp between auth context and client-supplied data — these structural choices are what make complete auditability and control structural rather than best-effort. The three [worked scenarios](#worked-scenarios--pushing-the-concepts-end-to-end) above exercise different cross-sections end-to-end without inventing new concepts; that's the falsification test.
