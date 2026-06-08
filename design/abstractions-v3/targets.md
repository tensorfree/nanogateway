# Targets — what's being addressed

← [Back to README](README.md) · Sibling: [Auth](auth.md) · [Work](work.md) · [Cost & Usage](cost-and-usage.md) · [Behavior](behavior.md)

The nouns that name a downstream LLM call. **Four concepts: Model, Provider, Wire Format, Model Deployment** — plus **Translation** as the cross-cutting structural mechanism that makes the four composable across vendors. All transport-independent — what the caller asked for in the abstract, what the gateway eventually dispatches to. The verbs — "routing" (picking among Deployments) and "translating" (running the conversion) — live in the [Behavior](behavior.md) domain.

(No Route here. *How* a call reaches the gateway — URL pattern, queue topic, gRPC path — is transport-layer and varies by traffic shape; in managed-agent (Indirect) traffic the routes the gateway exposes have nothing to do with the LLM-call routes the vendor uses internally, which we never see. See [Ingress](#ingress-not-a-concept) at the end of this section.)

## Model

A model artifact — chat-completion, embedding, reranker, image, etc. — identified by its **intrinsic capabilities**, independent of where or how it runs. The *capability identity*: what the user wants to talk to.

Intrinsic capabilities (modalities, trained context window, max output, tool-call ability, vision, thinking) live here. **Not on Model:** pricing, prompt caching, streaming protocol, batch API support, regional availability, actually-exposed context window — those are Deployment-level (the serving stack determines them). Anthropic shipped prompt caching before Bedrock did for the same Claude.

**Capability matrix.** Intrinsic capabilities are *typed data*, not narrative — the framework reads them and so do [translation Policies](#translation). Per Model: modalities (text / image-in / image-out / audio-in / audio-out / etc.); tool-call surface (none / loose / strict-schema); structured output (none / json-best-effort / json-schema-enforced); thinking/reasoning surface (none / opaque / structured); max context (trained); max output. The matrix is what makes [cross-Model translation](#translation) (re-mapping a `gpt-5` call onto `claude-haiku`) something the system reasons about explicitly — fidelity gaps are derived from matrix diffs, not from anecdote.

Model is independent of Provider: same Model offered by Anthropic, Bedrock, and Vertex is the same Model. It's also the **comparison axis for the Phase 2 AI Partner** — when the gateway picks "the right Model for this task," it's comparing across Model artifacts; Deployment-level properties refine the comparison.

A Model may be unknown to the gateway on tier-3 managed-agent traffic where the vendor harness picks dynamically. That's a *visibility property* of the call, not a different concept.

*Examples.* `claude-opus-4-7` (chat, ~200k context, tool/vision/thinking, on Anthropic/Bedrock/Vertex); `text-embedding-3-large` (embedding, 8k context, configurable dim, OpenAI only); `gemini-2.5-pro` (chat, 2M context, native multimodal, Vertex/AI-Studio).

## Provider

A hosted upstream service that exposes some Models over some Wire Formats. Has a hostname, credential mechanism, and the set of Wire Formats it speaks. A Provider doesn't "have" a single Wire Format — most major Providers speak several (Bedrock alone speaks Converse + InvokeModel + several streaming variants).

**There is no `Region` domain noun — it was deliberately deleted for precision.** A cloud region is an *infra detail* of where a Deployment runs (it surfaces in a hostname like `bedrock-runtime.eu-west-1.amazonaws.com`), not a first-class domain concept. The concept that actually drives policy is **Data Boundary / legal location** (jurisdiction, residency) — which is more precise than "region" (a region isn't a legal boundary; data-residency rules are). So a compliance node requiring EU residency keys on a Deployment's **Data Boundary**, not a `Provider.region` predicate. Configuring `bedrock-eu-west-1` as a distinct Provider still captures *where the call goes*; Data Boundary captures *what's legally allowed*. Keeping these separate is the whole point.

A Provider is *separate from* the Model it hosts. Same Model on Anthropic and Bedrock is the same Model; the Providers differ in pricing, latency, Wire Formats, and feature availability.

*Examples.*
- Anthropic — `api.anthropic.com`, Anthropic Messages, Claude family.
- AWS Bedrock — `bedrock-runtime.{region}.amazonaws.com`, speaks Converse + InvokeModel + ConverseStream, hosts Claude / Llama / Mistral / Nova / etc.
- GCP Vertex — `{region}-aiplatform.googleapis.com`, GenerateContent v1/v1beta1, hosts Gemini / Claude / Llama.
- Self-hosted vLLM — operator hostname, OpenAI Chat Completions, whatever the operator deployed.

## Wire Format

The on-the-wire protocol shape of a request and response: how it's serialized, what fields it carries, what streaming semantics apply, what operations exist.

Wire Format is the *bridge* between **network primitives** (what the gateway sees on the wire) and **business-domain concepts** (Model, Session, Tool, etc.). Knowing the Wire Format lets the gateway parse the bytes and extract domain meaning: which Model, where to find tool calls, how to interpret the response stream, what session ID to track.

**Wire Format conversion.** When the inbound Wire Format (what the client sent) and the outbound Wire Format (what the picked Deployment speaks) differ, a **Converter** bridges them — parse on the inbound side, re-serialize on the outbound side, with semantic mapping for fields that don't translate one-for-one (tool-call shape, streaming framing, error envelopes). When the Wire Formats match, the body passes through unchanged. Same-Wire-Format is the fast path; cross-Wire-Format unlocks "OpenAI Chat Completions in, Bedrock Converse out" routing. (Converters are a [Behavior](behavior.md)-domain concern; the data model just has to admit that Deployment's Wire Format and the request's Wire Format can differ.)

Each Wire Format has a **kind** that tells the framework which business-domain concepts apply:

| Kind | What it carries |
| --- | --- |
| `LLM-call` | Direct invocation of a model. Model name in request; response is the model's output. |
| `Tool-call` | Invocation of a tool / function (MCP, function-call APIs). |
| `Agent-API` | Orchestration operation against a managed-agent service (create agent / create session / send event). |
| `A2A-message` | Agent-to-agent protocol message. |

*Examples.* `LLM-call` kinds: Anthropic Messages, OpenAI Chat Completions, Bedrock Converse, Bedrock InvokeModel (a vendor-native body wrapped in an InvokeModel envelope), Google GenerateContent. `Tool-call`: MCP (JSON-RPC over stdio / SSE / HTTP). `Agent-API`: Anthropic Managed Agents (`/v1/agents`, `/v1/sessions/{id}/events`, SSE), OpenAI Threads (`/v1/threads/{id}/runs`). `A2A-message`: A2A's JSON-RPC.

The Bedrock pair is the canonical case for the Wire-Format dimension: same Model, same Provider, different Wire Format — Converse and InvokeModel parse / serialize / price differently, so they're different Deployments.

**Registry over OpenAPI:** The gateway relies on a strict, internal **Wire Format Registry** rather than dynamically parsing vendor OpenAPI specs. Vendor specs are often inaccurate (especially around SSE streaming semantics) and fail to capture the semantic nuances the gateway needs (e.g., extracting tool calls, mapping error envelopes). The registry contains explicit parsers for the major protocols (OpenAI, Anthropic Messages, Bedrock Converse, GCP GenerateContent) and provides a generic `Pass-Through` wire format for everything else.

### Contract

A Wire Format adapter is the **single owner of every format-specific read or rewrite** of a call's bytes. Nothing else in the gateway may inspect a vendor body by guessing its JSON shape — a Middleware that needs a fact from the body asks the inbound format's adapter for it. The adapter exposes **two distinct classes of operation**, and conflating them is the recurring mistake this contract exists to prevent:

| Class | Operations (pseudo-signatures) | Cost | When it runs |
| --- | --- | --- | --- |
| **Reads** (cheap, partial, lossless) | `extract_model(request_bytes) -> Model?` · `extract_usage(response_bytes) -> Usage?` · `extract_session_id(bytes) -> SessionId?` · `locate_tool_calls(response_bytes) -> [ToolCall]` · `response_frames(stream) -> [Frame]` | Reads **one fact**; never materializes a `UnifiedCall`; bounded, not proportional to a full parse | Any Stage that needs the fact (model at ingress/resolve; usage/tool-calls at response-stream) — **on every call**, including pure passthrough |
| **Translation** (heavy, total) | `parse_request(bytes) -> UnifiedCall` · `serialize_request(call) -> bytes` · `parse_response(bytes) -> UnifiedResponse` · `serialize_response(resp) -> bytes` | Materializes the whole canonical call/response | **Only** at the `translate` Stage, **only** when inbound ≠ outbound Wire Format |

**Reads are not translation.** "Byte-blind passthrough" means *no translation runs* — it does **not** mean the gateway can't read. A read (`extract_model`) is allowed on a passthrough call; a `parse_request` is not. A Middleware on the hot path uses reads, never translation.

**Altitude — which format, when.** A call has up to two Wire Formats, resolved at different Stages and never assumed equal:

| Direction | Determined by | Resolved at | Used for |
| --- | --- | --- | --- |
| **Inbound** | the `(ingress route, Provider)` the call arrived on | Stage 0 / ingress | reads on the **request** (e.g. `extract_model`), and the inbound side of any translation |
| **Outbound** | the picked **Model Deployment** (its Wire Format) | Stage 6 / routing | reads on the **response**, and the outbound side of translation |

So a request's model is read via the **inbound** format *before* routing exists. A Middleware must never reach for "the provider's wire format" as if a Provider had one — a Provider speaks several ([Provider](#provider)); the binding is per **Deployment** (outbound) or per **ingress route** (inbound), never per Provider.

**One format = one request shape.** Each distinct request/response shape is its **own** Wire Format, even within one Provider: OpenAI Chat Completions, OpenAI Responses, and OpenAI **Embeddings** are three Wire Formats, not one (see the [Deployment examples](#model-deployment)). A read is defined per-format — `extract_model` on an Embeddings body is the Embeddings adapter's job, not the Chat adapter's, even though both happen to carry `model` at the top level today.

**Pass-Through** is the explicit "no modeled format" adapter: **every read returns `?` (unknown)**, and translation is unavailable. A Pass-Through call relays bytes verbatim and can still be governed by Identity/Workspace/Target-keyed Middlewares (which read no body), but never by body-reading ones.

**Invariants.**
- A read **never mutates** the bytes and **never fails the call** — `?` (unknown) is a normal result, not an error.
- A read **never requires a full parse** — if implementing one forces materializing the whole `UnifiedCall`, the operation is mis-placed (it's translation wearing a read's signature).
- The inbound and outbound formats are **independent**; code that assumes they're equal is a bug the moment cross-format routing is configured.

## Translation

Three senses, all first-class — they share machinery but the customer-visible product differs:

| Sense | What changes | Fidelity | Where it lives |
| --- | --- | --- | --- |
| **Wire Format conversion** *(lossless)* | Protocol shape only — same Model, different on-the-wire structure | None when Wire Formats cover the same capability set | A Converter Middleware. The (Model, Provider, Wire Format) split exists to admit this without retrofit. |
| **Cross-Model translation** *(lossy)* | The Model itself — `gpt-5` → `claude-haiku`. Capability surfaces don't perfectly align: tool-call shape, vision support, structured-output guarantees, thinking modes, context windows. | Variable — derived from a Model-pair *capability-matrix diff*. Honest accounting required. | A translation Middleware that reads the [Model capability matrix](#model) and consults a fidelity Policy. **AI Partner Phase-2 prerequisite.** |
| **Unified API surface** *(product DX)* | Customer integrates against *one* shape (typically OpenAI) and we translate to whichever vendor wins under the hood | Inherits from the layers below | A combination of Wire Format conversion and cross-Model translation, exposed at one customer endpoint. The OpenRouter pattern. |

**Cross-Model translation, modeled honestly.** This is the part nothing in the OSS gateway space does well, and it's the most important. Cross-Model is **lossy by construction** because Model capabilities don't line up — Claude Opus's thinking surface is shaped differently from o3-mini's; GPT-5 strict structured output isn't the same shape as Gemini's; tool-call envelopes vary across vendors. A capability-matrix diff between source-Model and target-Model produces a set of *fidelity gaps* (this feature is supported on the source but absent or weaker on the target, vice versa, or expressible differently). The framework's commitment is to compute the diff explicitly and surface it to Policy + audit, not hide it.

**Fidelity is a Policy input, not a hidden choice.** A translation Policy reads:

- The original call's *intent* (parsed from the inbound Wire Format — tool-call structure, structured-output declaration, modality use).
- The capability matrix of the source Model (what the caller asked for).
- The capability matrix of the candidate target Model.
- A customer-configured **fidelity stance**: `strict-reject-on-any-gap`, `accept-with-warning-on-soft-gaps`, `accept-silently-up-to-threshold-X`, or `customer-specified-per-feature`.

The Policy produces one of three verdicts: **proceed** (translation is acceptable under the customer's fidelity stance), **proceed-with-degradation-recorded** (translation drops some capability, audit envelope records what was lost), **reject-and-fall-back** (translation isn't acceptable, dispatch falls back to the original Model or a higher-fidelity candidate).

**Every translation is in the audit record.** Same shape as any other Imperative decision: which Policy fired, which input Models were compared, which gaps were detected, what verdict was reached, what the customer's fidelity stance allowed. *"Requested `gpt-5` with strict JSON-schema; routed to `claude-haiku-4-5@bedrock-converse`; fidelity gaps: [strict-structured-output unavailable, vision-not-required-by-call]; customer-policy: accept-with-warning; degradation: structured-output downgraded to JSON-best-effort."* Honest about what was lost; the customer can audit and decide whether to tighten the policy.

**What lives in this domain vs. [Behavior](behavior.md).** The *data* — Model capability matrices, Wire Format Registry parsers, the (Model, Provider, Wire Format) Deployment naming — is here in Targets. The *mechanism* — the Translation Middleware, fidelity Policies, translation-verdict Actions — is in Behavior. Targets says what shapes exist and how they compare; Behavior says how the conversion actually runs at request time.

*Open questions.*
- **Capability matrix authority.** Who maintains it — gateway team, customer-overridable, derived from vendor specs (poorly), community-curated? Likely framework-maintained with customer overrides.
- **Fidelity stance defaults.** What's the safe default — `strict-reject` (conservative, never silently lose) or `accept-with-warning` (works out of the box)? Likely strict for compliance Tenants, permissive for cost-sensitive ones.
- **Bidirectional translation.** Same matrix used for source → target as for target → source response, or asymmetric? Open.

## Model Deployment

The named `(Model, Provider, Wire Format)` triple — the specific addressable target the gateway dispatches to. **The operational primary** of the Targets domain. Routing picks Deployments; rate limits dimension on Deployments; cost is per-Deployment; the AI Partner (Phase 2) optimizer chooses among Deployments. Almost every interesting decision terminates in a Deployment selection.

Without a named Deployment, per-target policy (pricing, health, breakers, fallback ordering, regional availability, caching support) has nowhere to attach except ad-hoc tuples. Named is dramatically cleaner.

*Examples.*
- `claude-opus-4-7@anthropic` — direct Anthropic over Anthropic Messages, lowest latency, prompt caching available.
- `claude-opus-4-7@bedrock-converse` — same Model, Bedrock-hosted, many AWS regions, prompt caching delayed.
- `claude-opus-4-7@bedrock-invoke-model-anthropic` — same Model, same Provider as the previous one, *different Wire Format* (Anthropic Messages wrapped in Bedrock InvokeModel envelope). **Same Model + same Provider + different Wire Format = different Deployment.**
- `claude-opus-4-7@vertex`, `gpt-5@openai` (Chat Completions), `gpt-5@openai` (Responses API — same Model + Provider, different Wire Format), `text-embedding-3-large@openai` (Embeddings).

The two Bedrock Deployments of `claude-opus-4-7` (Converse vs. InvokeModel) is the cleanest demonstration of why the triple is necessary: same Model, same Provider, *different* Wire Format — they route differently, parse differently, sometimes price differently. (Provider, Model) alone doesn't distinguish them.

*Open:* For tier-3 managed-agent traffic the inner Model may be hidden. The Deployment still exists (it's the managed-agent service); the Model is a *visibility property* possibly resolved later from vendor markers.

## How the concepts relate

Two kinds of primacy, mirroring the [Auth](auth.md) domain: **Model is the capability primary** (what the caller wants to talk to); **Model Deployment is the operational primary** (what the gateway dispatches to — the named Model × Provider × Wire Format binding). Provider and Wire Format are the two independent dimensions Deployments differ along, and the load-bearing observation is that all four vary independently — same Model is offered by multiple Providers, same Provider speaks multiple Wire Formats, same Wire Format is spoken by multiple Providers. None is reducible to the others.

```mermaid
graph LR
    M["<b>Model</b><br/>capability identity"]
    P["<b>Provider</b><br/>hosted service<br/>(region-specific)"]
    WF["<b>Wire Format</b><br/>protocol shape"]

    M  --> MD["<b>Model Deployment</b><br/>named (Model, Provider, Wire Format) binding<br/>+ pricing, caching, breakers, fallback"]
    P  --> MD
    WF --> MD
```

Cardinalities:

| Relationship | Cardinality |
| --- | --- |
| Model ↔ Provider | M:N (a Model is offered by many Providers; a Provider hosts many Models) |
| Model ↔ Wire Format | M:N (a Model can be reached via several Wire Formats; a Wire Format carries many Models) |
| Provider ↔ Wire Format | M:N (a Provider speaks several Wire Formats; a Wire Format is spoken by several Providers) |
| (Model, Provider, Wire Format) → Model Deployment | 1:1 (one binding = one named Deployment) |

**Cardinality on the Targets side is observability-friendly.** All four concepts have *bounded, low-to-medium* cardinality and make excellent metric labels: typical deployments have tens of Providers, low-hundreds of Models, low-tens of Wire Formats, low-thousands of Deployments. Per-Deployment metrics (cost, tokens, latency, breaker state, fallback hits) work as first-class time-series — no sampling, no rollup-only constraints. This is the inverse of Session/Task on the Work side, which are unbounded and have to live in trace / event-stream context. The fact that Targets dimensions are cheap as labels is what makes per-Deployment SLOs, per-Wire-Format error budgets, and per-Provider cost dashboards actually tractable rather than aspirational.

## Ingress (not a concept)

*How* a call reaches the gateway is **always orthogonal to LLM dispatch.** Two different questions, two different layers:

- **Ingress** — how callers reach the gateway. In HTTP deployments, URL patterns (Routes). In a queue-driven deployment, queue topics. In a gRPC entrypoint, RPC methods. In an in-process binding, function calls. Implementation, never concept.
- **Dispatch** — what the gateway forwards to. The four nouns above.

In Direct traffic these two coincide visually (the route where the customer hits the gateway and the LLM call's address are both URL-shaped), which is what tempted earlier drafts to list Route as a peer of Model / Provider / Wire Format / Deployment. The coincidence isn't structural. Managed-agent traffic makes that obvious: the gateway exposes HTTP routes that serve agent-API endpoints (`POST /v1/agents/...`), while the actual LLM calls happen inside vendor infrastructure and the gateway never sees their routes. The four concepts above still describe what's being addressed; the ingress route the customer hits has nothing to do with the LLM call.

Route-shaped configuration (URL patterns, header forwarding rules, body-size limits, allow/deny lists) is implementation of the HTTP ingress. The [Behavior](behavior.md) domain will pick up routing-as-verb (selecting Deployments at dispatch time) once the data side is stable.

**Ingress implementation note — subtree ownership (passthrough).** In the HTTP deployment, a configured Provider OWNS a whole subtree: `/v1/proxy/<provider>/**`. The gateway forwards *every* path under it (stripping the `/v1/proxy/<provider>` prefix to recover the provider-native path) and never validates the sub-path — an unknown route is the *provider's* 404, not the gateway's (the only 404 the gateway itself makes is an unknown *provider*). Separately, a Provider *models* a few of those routes — the ones whose Wire Format it knows, so it can `extract_model`/`extract_usage` there; "modeled" is a read-capability map, **not** an allow-list of what's served. This is a transport-layer implementation choice (consistent with "Ingress is not a concept"), not a new domain noun.

**Ingress implementation note — two roots: data plane vs control plane.** Provider subtrees are the *data plane* — proxied LLM traffic the gateway forwards. A Plugin's **management surface** is the *control plane*, rooted at the mirror convention `/api/v1/plugins/<plugin>/**`. A Plugin OWNS its management subtree exactly as a Provider owns its proxy subtree; the server mounts it and answers it **locally** — the gateway *authors* the response (mint a key, list recordings), nothing is forwarded. The two roots never overlap, so routing stays unambiguous: anything under `/api/v1/plugins/**` is control plane; everything else falls to the proxy chain. The leading `/api` root is itself a signal — *the gateway's own surface* — distinct from `/v1/proxy/...`, *traffic it forwards*. Like provider subtree ownership, this is a transport-layer implementation choice, not a new domain noun. (See [Behavior → Plugin + Capability](behavior.md#plugin--capability) for the plugin-contribution model.)

## User stories the Targets domain has to support

1. **"Send my Claude traffic to Bedrock instead of Anthropic for the EU compliance."** Routing Policy redirects calls with Workspace `region=eu` from `claude-opus-4-7@anthropic` to `claude-opus-4-7@bedrock-converse` in an EU region.
2. **"Use the cheapest Deployment that handles my call."** Phase-2 routing — task fingerprint plus quality history picks the lowest-cost Deployment for the workload.
3. **"Rate-limit Claude-at-Bedrock separately from Claude-at-Anthropic."** Per-Deployment rate-limit Policy. Impossible with a (Provider, Model) tuple — need the Deployment name.
4. **"When my primary Provider is down, fall back to the same Model on a different Provider."** Fallback chain over Deployments of one Model — e.g. `[claude-opus-4-7@anthropic, claude-opus-4-7@bedrock-converse, claude-opus-4-7@vertex]`.
5. **"My customer sends OpenAI Chat Completions; route their traffic to Claude on Bedrock."** Wire-Format conversion: inbound Wire Format = OpenAI Chat Completions, outbound Deployment speaks Bedrock Converse, Converter in between. (Converter mechanics live in [Behavior](behavior.md); the data model just has to admit it.)
6. **"Track cost per Deployment, not per Provider."** Cost rolls up by Deployment because Bedrock pricing ≠ Anthropic pricing ≠ Vertex pricing for the same Model. Without per-Deployment cost attribution, finance can't allocate spend correctly.

## Worked scenarios — pushing the concepts end-to-end

Three scenarios that exercise the four concepts + Translation across different cross-sections. Each is the falsification test: *does the model handle this without inventing new concepts?*

### Scenario 1 — Wire-Format conversion, same Model

A SaaS customer's existing code is written against OpenAI Chat Completions. They want to use Claude Opus for some workloads but don't want to rewrite their SDK integration.

**Setup.** Two Model Deployments exist for `claude-opus-4-7`:
- `claude-opus-4-7@anthropic` — Wire Format = Anthropic Messages, native.
- `claude-opus-4-7@anthropic-chatcompat` — same Model, same Provider, *different Wire Format* (OpenAI Chat Completions, with a Converter Middleware between).

The customer's code sends an OpenAI Chat Completions request with `model=claude-opus-4-7`.

**What the model does.** Routing Policy reads `RequestedModel = claude-opus-4-7` + customer's configured Deployment menu. Picks `claude-opus-4-7@anthropic-chatcompat`. Wire Format mismatch (inbound = OpenAI Chat Completions, outbound = Anthropic Messages) triggers a Converter Middleware at Stage 7. The Converter parses the inbound shape, re-serializes to Anthropic Messages, sends; on response, reverses the conversion. **Lossless** — Anthropic Messages covers the same capability surface as OpenAI Chat Completions for this Model.

The customer's code never changes. The audit record shows: `RequestedWireFormat = OpenAI Chat Completions; PickedDeployment = claude-opus-4-7@anthropic-chatcompat; WireFormat.converted = true; FidelityGaps = []`.

**What this exercises.** The (Model, Provider, Wire Format) Deployment triple — same Model + same Provider + different Wire Format = different Deployment, exactly the case that makes the triple necessary. Converter Middleware operating mechanically when the capability surfaces align. No fidelity loss; no Policy decision needed.

**What would break this if the model were wrong.** If Wire Format were treated as a property of Provider rather than independent, this case would force the customer to use a different Provider (OpenAI) for what's structurally the same Model — losing prompt caching, regional availability, and so on. The Wire Format dimension being load-bearing is what admits this without compromise.

### Scenario 2 — Multi-Provider fallback, same Model

Acme runs frontier Claude workloads with strict SLA requirements. When Anthropic is degraded, traffic must fail over to Bedrock (same Model, different Provider) automatically; if Bedrock is also degraded, fail over to Vertex.

**Setup.** Three Model Deployments configured, all serving `claude-opus-4-7`:
- `claude-opus-4-7@anthropic` (Anthropic Messages, primary, lowest latency).
- `claude-opus-4-7@bedrock-converse` (Bedrock Converse Wire Format, secondary).
- `claude-opus-4-7@vertex` (Google GenerateContent Wire Format, tertiary).

A fallback Policy chains them in priority order. Per-Deployment health is tracked by a circuit-breaker Middleware.

**What the model does.** Routing Policy reads the fallback chain. First candidate is `claude-opus-4-7@anthropic`. Health check shows the circuit is open (Anthropic returning 5xx). Move to next: `claude-opus-4-7@bedrock-converse`. Health is good — picked. Wire Format converted from inbound (whatever the customer sent, say Anthropic Messages) to Bedrock Converse. Audit records: `RequestedDeployment = ...@anthropic (preferred); FallbackTriggered = true; PickedDeployment = ...@bedrock-converse; FallbackReason = "primary circuit open"`.

If Bedrock had also been down, the chain would have moved to Vertex — another Wire Format conversion, this time to Google GenerateContent.

**What this exercises.** Per-Deployment health as a first-class attribute (rate limits, circuit-breaker state, latency observation — all attaching to Deployment, not Provider or Model). The Model is the same throughout the fallback; what changes is Provider + Wire Format, *which is exactly the independent-variance the four-concept model commits to.* The customer's Identity, Workspace, and Policy decisions don't change as the fallback fires — only the Deployment selection.

**What would break this.** If Deployment weren't a named concept and the routing instead carried `(Model, Provider, Wire Format)` ad-hoc tuples, per-target health, breaker state, and SLA tracking would have nowhere to attach. With a named Deployment, the fallback chain is just an ordered list of Deployment identifiers; every Deployment has its own observability and policy attachment.

**Two halves, kept apart — selection vs dispatch.** This scenario is the *selection* half: a routing Choice Policy *proactively* preferring the first healthy Deployment from the chain. The *reactive* half — when an attempt actually fails at dispatch (a 5xx, a deadline, a fidelity reject the target can't express) — belongs to [Dispatch](dispatch.md), which **re-runs the whole governed pipeline** for the next target (its own credential, translation, timeout, accounting), not a side request to another URL. Fallback is therefore *not* merely "pick the next healthy Deployment"; the selected order is dispatched as governed re-dispatch, and each attempt is billed and audited as a distinct governed call. The spike implements the reactive half (`spike/tour/10-fallback.md`); proactive health-based selection is the routing Policy described here.

### Scenario 3 — Cross-Model translation with honest fidelity accounting

Acme runs cost-sensitive workloads via auto-routing in Phase 3 territory: a request to `gpt-5` for a structured-output task gets re-routed to `claude-haiku` based on task fingerprint and quality history. The translation has to handle capability mismatches honestly.

**Setup.** Customer policy:
- Fidelity stance: `accept-with-warning-on-soft-gaps`. Strict structured-output (JSON schema enforced) is a soft gap if the target Model supports JSON-best-effort; vision-modality required is a hard gap (reject and fall back).
- Routing Policy: auto-route within `[gpt-5, claude-opus-4-7, claude-haiku-4-5, gemini-2.5-pro]` based on cost-per-call and quality-history score for this workload.

The customer's call: OpenAI Chat Completions, `model=gpt-5`, request includes `response_format={type: "json_schema", schema: ...}`. No image attachments.

**What the model does.** Routing Policy picks `claude-haiku-4-5@bedrock-converse` (cheapest survivor). Translation Middleware reads source `gpt-5.capability_matrix` and target `claude-haiku-4-5.capability_matrix`:
- Source has `structured_output = json-schema-enforced`. Target has `structured_output = json-best-effort`. **Soft gap.**
- Source has `vision_in = true` (capability) but call doesn't use it. Not a gap — capability difference irrelevant to this call's intent.
- Tool-call surfaces match. No gap.

Fidelity Policy verdict: `proceed-with-degradation`. Translation runs, JSON schema becomes JSON-best-effort with the schema attached as a prompt hint. Audit envelope records:

```
RequestedModel:      gpt-5
PickedDeployment:    claude-haiku-4-5@bedrock-converse
TranslationRan:      true
FidelityGaps:        [structured_output: json-schema → json-best-effort]
FidelityVerdict:     proceed-with-degradation
CustomerPolicy:      accept-with-warning-on-soft-gaps
```

If the customer's call had included an image attachment and target Model was vision-incapable, the verdict would have been `reject-and-fall-back`, and the routing Policy would have re-selected from `[gpt-5, claude-opus-4-7, gemini-2.5-pro]` (excluding the rejected target). The fallback could land on a vision-capable Model, with translation rerun against its capability matrix.

**What this exercises.** Capability matrices as *data*, not narrative. The fidelity Policy as a separate Policy from routing — routing picks based on cost; translation evaluates feasibility. The verdict (`proceed` / `proceed-with-degradation` / `reject-and-fall-back`) as a structured Information Source consumed by audit and attribution. Customer's policy stance is configurable; the *commitment* is that fidelity is never silently lost.

**What would break this.** Universal-router products in this scenario would route to `claude-haiku`, attempt the translation best-effort, return whatever JSON Claude produces with no schema enforcement, and the customer would discover the regression in production. The model handles this honestly because Translation is first-class, capability matrices are data, and the fidelity verdict has explicit policy semantics.

**Why this is the AI Partner prerequisite.** Phase 3 ([Product](product.md#phase-3--ai-partner-we-own-the-model-layer)) auto-routes the customer's traffic across Models on the customer's behalf. Without this scenario's machinery — explicit gap detection, customer fidelity stance, structured verdict, audit-recorded degradation — auto-routing is a black-box discount. With it, the customer can audit every routing decision and tighten their policy when a gap matters more than they expected.

## Peer vocabulary

Where the four nouns map (or fail to map) onto existing terminology: OTel `gen_ai.request.model` / `gen_ai.provider.name` cover Model and Provider; nothing in OTel directly captures Wire Format (`gen_ai.operation.name` is the operation kind, not the wire shape) — Kong AI's "route types" (`llm/v1/chat`, …) are the closest peer. LiteLLM's `model_list` entry and OpenRouter's `<provider>/<model>` are both *flat* (no Wire Format dimension) — they conflate cases the (Model, Provider, Wire Format) triple separates. For Translation: OpenRouter is the closest pattern for Wire-Format conversion + unified API surface, but neither OpenRouter, LiteLLM, Portkey, nor Kong AI models cross-Model fidelity as data — they translate best-effort and don't surface the loss. LangChain's "model-agnostic" abstractions do silent cross-Model translation at the framework layer; calling this honestly is part of why nanogateway is a different product.

## The thesis of the Targets domain

**A Model is what the caller asks for. A Model Deployment is what the gateway picks. Translation is what bridges them when they don't match.** Provider and Wire Format are the two independent dimensions along which Deployments differ; the capability matrix on Model is what makes cross-Model translation reasonable about, not hand-wavy. Ingress (how a call reaches the gateway) is a transport-layer concern, deliberately outside this concept model.

The four nouns + Translation vary independently. Conflating any of them (Wire Format as a property of Provider, Model as a string under Provider, Deployment as the same as Provider, Translation as an implementation footnote of routing) breaks the framework as soon as a customer needs cross-Provider routing, multi-Wire-Format Providers, Wire-Format conversion, or honest cross-Model auto-routing — all of which are real cases today, and Phase-2 prerequisites.
