# Identity & authorization — workload identity, agent identity, policy languages

← [Back to competition index](README.md) · Related: [MCP layer](mcp-layer.md) · [Auth](../abstractions-v3/auth.md) · [What an `authorization.md` would commit to](../abstractions-v3/auth.md)

The technical substrate the v3 docs' [Auth domain](../abstractions-v3/auth.md) commits to — and the gap an `authorization.md` doc would close. **Authentication (*who is this?*) and authorization (*what can they do?*) are different problems with different vendor ecosystems**, and the v3 docs currently lean heavily on the first. This file surveys what's available on both sides.

## What defines this category

Products and standards that solve some specific piece of *"how does an agent prove who it is, on whose behalf it's acting, and what it's allowed to do."* Not LLM-specific — workload identity has been an enterprise problem for a decade; agents inherit the patterns.

## Standards (the substrate)

### RFC 8693 — OAuth 2.0 Token Exchange (the *attenuation* primitive)

[RFC 8693](https://www.rfc-editor.org/rfc/rfc8693). The OAuth standard for token exchange — converting one token into another, optionally with **downscoped permissions** (this is the load-bearing property), optionally with a different identity in the `act` (actor) claim. **The IETF-blessed way to express "agent acting on behalf of user, with strictly narrower scope than the user holds."** Token structure:

```json
{ "sub": "alice@example.com", "act": { "sub": "coding-agent" } }
```

This is exactly the Principal+Actor shape our `auth.md` commitment #1 describes (OBO-only, Principal immutable, Actor list grows). RFC 8693 is the wire format; the semantics are the model.

**The architectural property worth elevating: *authority shrinks monotonically along the delegation chain.*** Each step in the chain — spawn, OBO-call, sub-agent invocation — produces a *strictly narrower* token than its parent. Never broader. This is the [capability-attenuation pattern](https://en.wikipedia.org/wiki/Capability-based_security): authority can be passed but only ever weakened, never amplified. RFC 8693 makes this explicit at the wire level via `scope` constraints + `audience` narrowing + custom `actor_token` claims. Combined with our commitment #4 (*authority from Principal slot only*), this is what makes long delegation chains safe — an Actor 6 hops deep cannot exceed the union of its ancestors' scopes, and in practice has strictly less than each ancestor.

Deployed in: Microsoft Entra On-Behalf-Of, AWS STS `AssumeRole` with session policies, Google Cloud Identity Token Exchange, ToolHive's embedded auth server (full RFC 8693), Macaroons / biscuits (cryptographic attenuation, an alternative to OAuth tokens with the same monotonic-narrowing property).

This attenuation property is the strongest available structural answer to *"how do we keep agents from being over-permissioned"* (78% of 2025-26 breach analyses, per the [indirect landscape](../abstractions-v3/indirect-landscape.md)). The current code has nothing that admits this; an `authorization.md` doc has to commit to it.

### SPIFFE / SPIRE — Workload identity

[SPIFFE](https://spiffe.io/) (CNCF). The standard for cryptographic workload identity — every workload gets a SPIFFE ID (`spiffe://trust-domain/workload`), short-lived SVIDs (X.509 or JWT), automatic rotation, federation across trust domains. **The workload-identity equivalent of TLS for workloads.**

Deployed in: Tornjak, ArgoCD, Crossplane, Pulumi, Terraform (loosely), service meshes (Istio, Linkerd). Stacklok ToolHive is exploring SPIFFE for agent identity ([issue #5194](https://github.com/stacklok/toolhive/issues/5194)).

Relevance to nanogateway: the [authorship chain commitment](../abstractions-v3/auth.md#authorship-chain--the-static-side-of-identity) names SPIFFE as a precedent for the GitOps-as-authorship-surface pattern. If we want cryptographic agent identity at the wire level (vs. relying on bearer tokens issued by an IdP), SPIFFE is the precedent.

### Cedar — Policy language

[Cedar](https://www.cedarpolicy.com/) (AWS, Apache 2.0). A policy language designed for fine-grained authorization with provable properties (decisions are deterministic, analyzable, formally verifiable). Cedar policies look like:

```cedar
permit(
  principal in Role::"Engineering",
  action == Action::"read",
  resource in Workspace::"foo"
) when {
  resource.compliance != "phi" || principal.clearance == "phi"
};
```

Deployed in: AWS Verified Permissions, ToolHive (for MCP server authorization), increasing adoption across agent-platform startups. **The leading candidate for "the policy language an authorization layer in nanogateway might reuse rather than invent."**

Alternatives: OPA / Rego (more general, harder to analyze formally), AuthZed / Zanzibar / SpiceDB (ReBAC, graph-based — different paradigm), Permify, Topaz. Cedar's advantage is formal verification and a clean type system; OPA's is generality.

### OAuth 2.1 + MCP authorization

[MCP Authorization spec (draft, 2025)](https://modelcontextprotocol.io/specification/draft/basic/authorization). MCP's authorization model is built on OAuth 2.1 resource-server pattern with explicit *"MUST NOT pass through"* rule for tokens. The gateway re-authenticates downstream — referenced in our [lifecycle.md Step 7](../abstractions-v3/lifecycle.md). Important: MCP authorization currently focuses on resource-server posture; *delegation chain semantics inside the protocol* are still undefined.

### Verifiable Credentials (W3C)

[VC spec](https://www.w3.org/TR/vc-data-model-2.0/). The W3C alternative to OAuth-shaped identity tokens — cryptographically signed claims, decentralized issuers, holder-presents-to-verifier pattern. Adoption in agent ecosystems is early but growing; some agent-identity frameworks (KILT, Verida) build on VC.

## Vendor implementations

### Stacklok ToolHive — *the sharpest reference*

Already covered in [MCP layer](mcp-layer.md#stacklok-toolhive--most-architecturally-aligned-with-our-v3-framing). Reproduced here for completeness:

- **RFC 8693 token exchange** for Principal+Actor.
- **Cedar** as the policy language.
- **OIDC integration** for external IdP.
- **SPIFFE / mTLS workload identity** on the roadmap.
- **Per-tool rate limiting + claim-based authorization** shipped April 2026.

Worth a deep read: the [secure-by-default authz blog post](https://dev.to/stacklok/secure-by-default-authorization-for-mcp-servers-powered-by-toolhive-1hp6) and the [embedded auth server issue](https://github.com/stacklok/toolhive/issues/5194). This is the architectural reference for what we'd commit to in an `authorization.md` doc — RFC 8693 + Cedar + SPIFFE is a credible standards-based stack.

### Microsoft Entra Agent ID

[Entra Agent ID GA](https://www.bighatgroup.com/blog/entra-agent-id-ga-deep-dive/) (April 2026, $15/user/month in Agent 365). Microsoft's bet: **agent identity is a first-class IAM primitive, governed alongside user identities and service principals**. Strong integration with the rest of Entra (Conditional Access, audit logs, lifecycle management). Weakness: ties agent governance to Microsoft's IAM stack.

### AWS Verified Permissions

[Verified Permissions](https://aws.amazon.com/verified-permissions/). Managed Cedar-policy service. AWS-native, integrates with Cognito and AWS IAM Identity Center. The "PolicyBaaS" play.

### AuthZed SpiceDB

[AuthZed](https://authzed.com/) / [SpiceDB](https://github.com/authzed/spicedb). ReBAC (relationship-based access control) implementing Google's Zanzibar model. Different paradigm from RBAC/ABAC — useful when authorization decisions depend on relationships in a graph (e.g., *"can this agent read the document its owner shared with the requester's team"*). Used by Notion, Carta, others.

### Permify, Topaz

OPA-adjacent open-source authz platforms. Permify is OPA + ReBAC; Topaz is OPA + relationship store.

### Okta / Auth0 / WorkOS / Microsoft Entra (the IdP layer)

The identity providers themselves. All four are extending their models to handle agent identities — Auth0 has *"M2M for AI agents,"* WorkOS has *"AgentKit,"* Entra has Agent ID. The IdP is where authentication is solved; authorization is increasingly an adjacent product these vendors are building or partnering for.

### Cisco / CrowdStrike / Palo Alto / Cato

[5 agent-identity frameworks at RSAC 2026](../abstractions-v3/indirect-landscape.md#trend-1--observability-is-becoming-table-stakes-for-managed-agents). Security-vendor takes on agent identity — usually focused on detection (compromised agent identification, anomaly detection) rather than first-class IAM. Adjacent to the authorization layer rather than central to it.

## Where nanogateway should sit

The v3 docs' [Auth commitment #4](../abstractions-v3/auth.md#delegation-chain--the-dynamic-side-of-identity) (*authority from Principal slot only*) is structurally compatible with RFC 8693 + Cedar — the same shape ToolHive is implementing. The gap in our docs isn't conceptual; it's that **authorization specifics aren't worked yet.** When we write `authorization.md` it should commit to:

1. **RFC 8693 as the token shape** for delegation. The Principal+Actor split is already in our model; standardizing on the wire format unifies us with the IETF-blessed pattern + every system that already implements OBO (Entra, ToolHive, Google).
2. **A Cedar-compatible policy language** for customer-authored authorization Policies. Either reuse Cedar directly (low friction, formal verification properties, AWS's ecosystem) or define a Cedar-shape DSL that compiles to Cedar. The cost of inventing a policy language from scratch is high; the benefit is small.
3. **SPIFFE as a future workload-identity option.** Not Phase 1 — bearer tokens + IdP-issued credentials are enough. But the architecture should admit SPIFFE-issued SVIDs as a credential type so customers running SPIRE can plug it in. ToolHive's roadmap is the proof that this matters.
4. **MCP's *"MUST NOT pass through"* rule as a hard architectural commitment.** Already in [lifecycle.md](../abstractions-v3/lifecycle.md#7--dispatch--the-action-plane-fires). The gateway re-authenticates downstream; downstream tokens are gateway-minted, not customer-passed. Non-negotiable.

The opening: **no vendor in the survey above holds the full delegated-control + per-Action delegation-source + audit-replay framing.** ToolHive is the closest on identity rigor; Entra is closest on enterprise-IAM integration; Cedar is the policy-language consensus. Combining all three into the v3-shaped architecture — with the customer-authorization-model + simulator-driven scenarios from `properties.md` — is open territory.

## Sources

- [RFC 8693 — OAuth 2.0 Token Exchange](https://www.rfc-editor.org/rfc/rfc8693)
- [SPIFFE / SPIRE](https://spiffe.io/)
- [Cedar Policy Language](https://www.cedarpolicy.com/)
- [Stacklok ToolHive — Secure-by-Default Authorization for MCP](https://dev.to/stacklok/secure-by-default-authorization-for-mcp-servers-powered-by-toolhive-1hp6)
- [Microsoft Entra Agent ID GA Deep Dive](https://www.bighatgroup.com/blog/entra-agent-id-ga-deep-dive/)
- [MCP Authorization spec (draft)](https://modelcontextprotocol.io/specification/draft/basic/authorization)
- [AWS Verified Permissions](https://aws.amazon.com/verified-permissions/)
- [AuthZed / SpiceDB / Zanzibar](https://authzed.com/)
