# Cost & Usage — how usage is grouped and rolled up

← [Back to README](README.md) · Sibling: [Auth](auth.md) · [Targets](targets.md) · [Work](work.md) · [Behavior](behavior.md)

The Cost & Usage domain defines *the nouns that usage data is sliced by* for analysis, billing, and dashboards: Tag and Cost Category. The verb "attribution" — actually applying these to a call, accumulating into rollup buckets — lives in the [Behavior](behavior.md) domain. Distinct from [Auth](auth.md) (which is about who's authorized): Cost & Usage is about how to count and roll up, possibly across dimensions that don't match the org tree.

## Tag

A declarative key-value label attached to a call, a [Task](work.md#task), a [Session](work.md#session), or other entity by the client. Advisory, not enforced.

Tags are how customers express grouping dimensions the auth-context structure (Tenant / Group / Workspace) doesn't capture. Examples: `project=mobile-app`, `environment=staging`, `cost_center=engineering`, `feature=summarizer-v2`, `experiment=A`. The gateway records them but doesn't verify their truth — a call claiming `environment=prod` is the client's claim, not an authoritative fact.

Modeled after AWS Cost Allocation Tags. Same pattern: arbitrary keys, propagate to all usage and cost data, used for downstream analysis without affecting access decisions.

*Open:* Some Tags are organizationally meaningful enough that customers will want to enforce them (only calls with `cost_center=X` can use Workspace Y). At that point a Tag graduates to an attribute on a real auth-context concept. The framework should admit both modes (declarative and enforced) on the same Tag key when configured.

## Cost Category

A custom rollup definition over Tags and memberships. Lets the analytical view diverge from the org hierarchy.

Modeled after AWS Cost Categories. A customer defines a Cost Category like "AI Workload Type" with rules: "if Tag `workload=inference` then category=Inference; if Workspace ∈ {ml-research-*} then category=Research; else category=Other." Dashboards can then group by this category instead of by Tenant / Org / Team / Workspace.

This matters because the analytical view (what finance wants to see) often doesn't match the access view (who the gateway authenticates as). Without Cost Categories, customers have to choose between distorting their org hierarchy for reporting or accepting that reports don't match how they think about their business.

Cost Categories are themselves owned by a Tenant. They're scoped to that Tenant's data.

## The trust line connection

Tags are *advisory* — the client can lie or omit them. A Cost Category that combines auth-context dimensions with Tags has the same trust ceiling as the Tag underneath it. *Customers who want strict enforcement model their dimensions as [Workspace](auth.md#workspace) trees and configure their auth integration to populate them; customers who want flexibility use Tags.* See [the trust line](auth.md#the-trust-line--enforced-vs-advisory) in the Auth doc for the full framing.

## Worked examples

Three customers exercise different cross-sections of the Cost & Usage model:

**Startup — flat Cost Category, all Tag-based.** Alice's company runs everything as one Tenant, one Workspace tree (Project). Their cost question is "how much did each feature cost last month?" Their client SDK attaches `feature=summarizer-v2` etc. on every call. Cost Category rule: `category = tag.feature ?? "untagged"`. Dashboards group by feature. Trust ceiling is *advisory* — engineering knows they have to keep the tag set clean; finance can't enforce that any caller actually tagged. Good enough for the startup; would not be good enough for a public-company finance team.

**Mid-size — Cost Categories crossing Workspace and Tag.** BigCorp runs Project + Environment + Compliance Workspace trees. Their cost question is "what does each business unit cost, regardless of which engineering team owns the workload?" Their Cost Category rule: `category = derive_business_unit(workspace.Project, tag.product_line)`. The BU mapping is in framework config, not in client code. Trust ceiling is the *lower* of (Project = enforced) and (`product_line` Tag = advisory) — so the BU rollup is advisory. Finance gets the right answer when callers tag correctly; uncategorized traffic is visible as "uncategorized BU."

**Regulated enterprise — promote Tag to Workspace.** Acme-Health's finance team needs cost-per-business-unit *enforced* (audited cross-charge to the right cost center). They model `BusinessUnit` as a [custom Workspace tree](auth.md#workspace) and configure their auth integration to populate the current node from IdP claims. The Tag-based rule from the mid-size example becomes a Workspace-membership lookup; trust ceiling is enforced. **A Tag graduated to an attribute on a real auth-context concept.** This is exactly the pattern flagged in the Tag open question — and the model admits it without inventing new machinery.

## Where Cost & Usage meets the other domains

- **Auth — trust ceiling.** Tags inherit the trust ceiling of their *source* (client-supplied = advisory). Cost Categories inherit the lowest trust ceiling of their inputs. Workspace memberships used as Cost Category inputs are *enforced* and can ground the rollup.
- **Targets — per-Deployment cost.** [Model Deployment](targets.md#model-deployment) is the natural per-Deployment rollup dimension — cost varies by Provider and Wire Format for the same Model. Cost Categories often cross Deployment with Workspace or Tag.
- **Work — rollup grain.** Cost rolls up at Task level (the business-goal rollup unit, see [Work → Task](work.md#task)) or Session level (the execution-graph node). Tags can attach at either.
- **Behavior — attribution Stage.** Attribution runs as a Middleware at Stage 10 (per [Behavior](behavior.md)), after dispatch + response-stream + observability accumulation. The attribution row is finalized and the Cost Category Policy fires; the result lands in the audit envelope.

## Peer terminology

- **AWS Cost Allocation Tags + Cost Categories** — the direct precedent. We use the same conceptual shape, applied to AI traffic instead of cloud resources.
- **GCP Labels + Billing Reports** — same idea, less expressive than AWS Cost Categories.
- **Datadog Custom Tags** — observability-side, but the cost-rollup pattern is similar: tags attach to spans, queries group by tag.
- **LiteLLM `metadata` field** — declarative tags on calls, no Cost Category equivalent. We promote tag-grouping to first-class.
- **Portkey `metadata` + cost analytics** — similar declarative tag model with built-in rollup; no enforcement story across the trust line.

## Open questions

- **Tag-graduation-to-attribute.** The regulated-enterprise example above is the pattern: when a customer wants to enforce a Tag's truth, the framework should make graduating it to a Workspace tree (or Identity attribute, or Tenant attribute) low-friction. Concrete mechanism is open — config flip? Tooling? Both?
- **Cost Category audit and versioning.** A Cost Category rule can change; historical rollups should remain reproducible against the rule that was active at the time. Versioned reads of Cost Category definitions, parallel to versioned reads of Workspace state, is implementation but worth noting as a structural commitment.
- **Cross-Tenant cost rollup.** Multi-Tenant customers (jurisdictional Tenant split) want consolidated cost views. This is the same question raised in [Auth's Tenant section](auth.md#tenant) under "consolidated billing semantics" — it lives there structurally; Cost & Usage just consumes the answer.
- **Cost prediction.** Phase 3's auto-routing depends on *predicting* cost per Model per workload, not just measuring it. Capability matrices ([Targets → Model](targets.md#model)) carry pricing data; the prediction Policy lives in [Behavior](behavior.md). Where the cost-prediction *model* lives (in this domain or in Behavior) is open.
