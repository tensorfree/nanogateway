# nanogateway abstractions (v2)

> **Scope.** This doc — call it **v2** — covers **request-based governance**: the gateway sees inbound requests, applies policy at the request boundary, and the source of control (the request that triggers a policy) and the object of policy (what the policy is about) are the same. Direct LLM calls fit this. The API surface of stateful interactions (Sessions, Threads, agent-runs as visible to the gateway) also fits this — they are sequences of request-triggered events with Session as a state-bearing scope.
>
> A **[v3](abstractions-v3.md)** doc treats the same problem space *fresh* with delegated execution as a first-class concern from the start — Principal vs. Actor, gateway-as-actor patterns, vendor-harness-as-actor flows, scheduled and autonomous work. v3 is not a delta on v2; it's a standalone re-treatment that supersedes v2 conceptually for any reader who needs the wider scope. v2 remains useful as a focused reference for the request-based case.

This document defines the core abstractions of nanogateway. It is a **ubiquitous-language exercise** in the DDD sense: the goal is to fix the vocabulary so that code, config, docs, issues, and conversations all refer to the same things by the same names.

The doc is structured in four parts:

- **[Part I — Conceptual model.](#part-i--conceptual-model)** The traffic shapes the gateway has to admit (direct LLM, managed-agent runs, stateful sessions, tool / A2A) and two architectural axes: the *domain* axis (Model, Wire Format, Provider, Model Deployment) and the *behavior* axis (Information Source, Policy, Action, Middleware, Layer). Plus the three categories of request context (identity, interaction state, routing target). This is the picture the rest of the doc fills in.
- **[Part II — Concepts.](#part-ii--concepts)** Per-concept detail using a common template. Concepts are grouped by role, not by order of appearance in code.
- **[Part III — Code-vs-concepts gap.](#part-iii--code-vs-concepts-gap)** The structural divergences between current code and the conceptual model. One consolidated argument.
- **[Part IV — What the cleaner concepts buy us.](#part-iv--what-the-cleaner-concepts-buy-us)** Downstream primitives (rate limits, budgets, ACLs, fallback, breakers, observability) framed in terms of the Part I axes.

---

# Part I — Conceptual model

> **Scope.** This doc covers **request-based governance**: traffic where the source of control (the request that triggers a policy) and the object of policy (what the policy is about) are the same. That includes both one-shot direct LLM calls and the API surface of stateful interactions (Sessions, Threads, agent-runs as visible to the gateway). Cases where they diverge — the gateway acting on behalf of a Principal, or a vendor harness acting on behalf of a Principal — are *delegated execution* and are addressed in [v3 (separate doc)](abstractions-v3.md).

The gateway exists to take inbound requests against AI-provider APIs and forward them to the right upstream service, applying policy at the request boundary. To talk about it precisely we need two **orthogonal axes**:

- **The domain axis: *what* is being addressed.** Four primary concepts: Model, Wire Format, Provider, Model Deployment. Discussed first.
- **The behavior axis: *how* the gateway decides at each request.** Information Sources feed Policies; Policies have Actions; Middlewares evaluate Policies at Pipeline Stages; Layers construct Middlewares with typed Capabilities. Discussed second.

Three categories of context compose across both axes:

- **Identity** — *who is calling?* Workspace (tenant) + API Key (principal). Authenticated at request entry.
- **Interaction state** — *what stateful work, if any, is this request part of?* Optional Session — an entity owned by an identity tuple, with its own lifecycle and usage rollup that requests contribute to. Present for stateful interactions (threads, agent-runs); absent for one-shot calls.
- **Routing target** — *what is being reached?* A Model, addressed via a Model Deployment, over a Wire Format. Selected by routing Middlewares.

Auth, rate limits, ACLs, budgets, breakers, and tags are *not* primary concepts — they are arrangements of these axes. Auth produces identity Information Sources. A rate-limit is a Policy with a Throttle action over bucket state. An ACL is a Policy with a Deny action over identity. A budget is a Policy with an Account action over cost (using per-Deployment pricing). Once the axes are clear, the rest of the gateway lines up.

## The domain axis — four primary concepts

**Model** — a model as a *capability identity*. "Claude Opus 4.7" is one Model; "text-embedding-3-large" is another. Intrinsic capabilities depend on the model type — for chat models: modalities (text / image / audio in/out), trained context window, max output, tool-call / structured-output / reasoning ability; for embedding models: input modalities and output dimensionality; etc. A Model is independent of where it runs.

The boundary is sharper than it looks. **Pricing**, **prompt caching**, **streaming**, **batch API**, **regional availability**, and even the **actually-exposed context window** (which a Provider can cap below the trained max) are *not* properties of the Model — they're properties of the [Model Deployment](#model-deployment), depending on how the serving stack hosts it. Anthropic shipped prompt caching well before Bedrock did for the same Claude; same Model, different Deployment-level availability.

Rule of thumb: **what the LLM can do** is on the Model; **what's actually exposed, at what price, with what serving features** is on the Model Deployment.

**Wire Format** — the *protocol shape* of a request/response. "Anthropic Messages", "OpenAI Chat Completions", "OpenAI Responses", "Bedrock Converse", "Bedrock InvokeModel (Anthropic payload)", "Google GenerateContent". A Wire Format is independent of which Model is on the other side: the Bedrock Converse Wire Format can carry a Claude payload, a Llama payload, or a Mistral payload.

**Provider** — a *hosted upstream service*. Anthropic, OpenAI, AWS Bedrock, GCP Vertex. A Provider has a hostname and credentials. It exposes some Models over some Wire Formats.

**Model Deployment** — a *specific way to reach a Model*. The (Model, Provider, Wire Format) triple. Examples:

- *Claude Opus 4.7 @ Anthropic over Anthropic Messages*
- *Claude Opus 4.7 @ Bedrock over Bedrock Converse*
- *Claude Opus 4.7 @ Bedrock over Bedrock InvokeModel (Anthropic Messages payload)*

These are three distinct Model Deployments of the same Model.

## The relationships

```
                  Model (capability)
                       │
              ┌────────┼────────┐
              │        │        │
         Deployment ─ Deployment ─ Deployment       ← (Model, Provider, Wire Format)
              │        │        │
         Provider  Provider  Provider
              │        │        │
        Wire Format  Wire Format  Wire Format
```

Many-to-many in three directions:

- One **Model** has many **Deployments** — different Providers, often different Wire Formats per Provider.
- One **Provider** hosts many **Deployments** — different Models, sometimes multiple Wire Formats per Model (Bedrock alone has at least three).
- One **Wire Format** appears in many **Deployments** — anywhere that Wire Format is spoken.

## Why this factoring matters: fallback and translation fall out for free

Once Model, Wire Format, Provider, and Model Deployment are separate concepts, **fallback splits into three orthogonal decisions**:

1. **Capability match.** The inbound request needs `{context ≥ 200k, supports tools, can stream}`. Which Models qualify?
2. **Deployment selection.** For each candidate Model, which Deployments exist, and which are healthy / under budget / within rate-limit headroom?
3. **Wire-format reconciliation.** The inbound request is in Wire Format `W_in`. The chosen Deployment speaks Wire Format `W_dep`. If they match, passthrough. If not, invoke a **Converter** `W_in → W_dep` (if one exists) or rule the Deployment out.

The key property: **step 3 is independent of step 2**. "Bedrock vs. OpenAI vs. direct Anthropic" is a Deployment-selection question. "Translate or passthrough" is a Wire-Format question. They factor cleanly. A concrete example, inbound request in OpenAI Chat Completions for "a Claude-class model":

| Chosen Deployment | Wire Format at Deployment | Conversion needed |
| --- | --- | --- |
| Claude Opus 4.7 @ Anthropic | Anthropic Messages | OpenAI Chat Completions → Anthropic Messages |
| Claude Opus 4.7 @ Bedrock (Converse) | Bedrock Converse | OpenAI Chat Completions → Bedrock Converse |
| Claude Opus 4.7 @ Bedrock (InvokeModel) | Anthropic Messages (Bedrock-enveloped) | OpenAI Chat Completions → Anthropic Messages, then envelope |
| Claude Sonnet 4 @ Anthropic | Anthropic Messages | Capability-level fallback (different Model) + format conversion |
| GPT-5 @ OpenAI | OpenAI Chat Completions | Capability-level fallback (different Model), no conversion |

Each row factors cleanly. Today the gateway can't even state this table because Wire Format and Model Deployment aren't named.

## Bindings on the domain axis

Two concepts are **bindings** between primary domain concepts:

- **Model Deployment** binds a Model to a Provider with a Wire Format. *(Outbound binding.)*
- **Route Type** binds an inbound URL pattern to a Wire Format on a Provider. *(Inbound binding.)*

## The identity axis — three primary concepts

Every request also carries identity, on three independent dimensions. None of these is derived from the others; each answers a question the others don't.

**Workspace** — the *tenant*. Which organizational unit owns, pays for, audits, and governs this traffic. Persistent across years.

**API Key** — the *principal*. Which credential is authenticating this request. Persistent until revoked.

**Session** — the *interaction scope*. Which conversation, agent run, or stateful multi-turn flow this request belongs to. Bounded — seconds to hours — and short-lived. May span many HTTP requests (an agent run) or be one-shot (a single chat-completion).

A request is `(Workspace, API Key, [Session])`. Workspace and API Key are always present (with the `UNAUTHENTICATED_WORKSPACE` sentinel when auth is off). Session is present when the inbound request is part of a multi-turn interaction (managed agents, OpenAI Threads, persistent chat sessions); absent for one-shot direct LLM calls.

Why these three and not more: each is an *aggregate root* for distinct concerns.

- **Workspace** is the root for *organizational* state: billing, audit, ACLs against Providers / Models / Deployments.
- **API Key** is the root for *credential* state: revocation, sub-Workspace scopes, key-level rate limits.
- **Session** is the root for *interaction* state: cumulative tokens / cost across the session, conversation history (on the vendor side), session-level circuit breakers, vendor-emitted per-call observability markers that link back to the session.

These compose with the data axis: a request reaches a Model Deployment, and is attributed to (Workspace, API Key, Session). Policies read all three and act on any of them.

## The behavior axis — how the gateway decides

Every interesting thing the gateway does at request time (allow / deny, rate-limit, charge against a budget, pick a Deployment, mutate the request, emit a metric, fail fast) is a **decision**. Decisions read from data and produce effects. The behavior axis has five concepts:

**Information Source.** *Runtime data* a Policy reads from when deciding. Sources differ in *trust* (authoritative vs. client-tamperable) and *origin* (per-request vs. distributed state vs. external). Examples: identity claims (Workspace, API Key, IdP-derived subject) — authoritative; matched Route, Wire Format, selected Model Deployment — authoritative; Tags, request body fields — client-tamperable; bucket levels, breaker states, recent latencies — gateway-observed; estimated cost, capability requirements — derived; feature flags, kill switches — external.

**Policy.** A *(information sources read) × (condition evaluated) × (action taken)* rule. Today's `[rate_limiting.rules.*]` are Policies. Today's `workspace_allowlist` is an ACL Policy. Planned budgets, breakers, capability routing, fallback chains — all Policies.

**Action.** What a Policy does when it fires:

- **Deny** — reject the request (ACL, kill switch, breaker open).
- **Throttle** — reject when a bucket is empty (rate limit).
- **Account** — accumulate against a counter; deny on exhaustion (budget).
- **Route** — pick a Deployment from candidates (fallback, capability match, A/B).
- **Mutate** — rewrite headers / body (PII redaction, header injection, Tag attach, Wire-Format conversion).
- **Observe** — emit a metric / log / span attribute. No request-flow effect.
- **Defer** — admission control / queueing.

A single Policy has one Action. Composition happens by attaching multiple Policies at the same Stage.

**Middleware.** A piece of request-handling logic that runs at a specific Stage of a Pipeline. Middlewares are the *executor* of Policies — a rate-limit Middleware evaluates rate-limit Policies; an ACL Middleware evaluates ACL Policies. The same Middleware *type* may be instantiated multiple times in the same Pipeline (two AuthMiddlewares with different IdP backends; three RateLimitMiddlewares with different scopes).

**Layer.** The factory that constructs a Middleware, binding it at startup to its config and dependencies.

**Stage.** A named *slot* in the request lifecycle — `PreAuth`, `Auth`, `PostAuth`, `RouteMatch`, `SessionResolve`, `ACL`, `RateLimit`, `Routing`, `PreDispatch`, `Dispatch`, `PostDispatch`. Middlewares attach at Stages. Within a Stage, multiple Middlewares can run in a configured order. Stages give the Pipeline a shape independent of how many concrete Middlewares occupy each slot.

**Pipeline.** A *configured sequence* of Middlewares across Stages, addressed by name. A [Route Type](#route-type) — or any other entry point — points at the Pipeline it uses. A health-check Route Type can point at a 2-stage Pipeline (`PreAuth → Dispatch`); a chat-completions Route Type points at the full 10-stage one. The decision of *which* Middlewares run for a given request lives in the Pipeline declaration, not in if-statements inside each Middleware.

**Capability.** A typed *declaration* on a Layer: what [Information Sources](#information-source) it Provides (produces on the request context for downstream Middlewares) and what it Requires (must exist when it runs). Capabilities are checked at config-load: every Required Capability in a Pipeline must be Provided by an upstream Layer. This is what makes Pipelines safe to compose freely — the runtime won't let you attach a rate-limit Middleware that requires `Workspace` before any identity Middleware has produced it.

### How the two axes intersect

A request flows through a **Pipeline** — an ordered sequence of **Stages**, with one or more **Middlewares** at each Stage. Each Middleware reads from **Information Sources** (some Provided by earlier Layers in the Pipeline, some authoritative from inbound), evaluates the **Policies** attached to it, and applies the resulting **Actions**.

A typical inference Pipeline:

```
inbound request
      │
      ▼  Stage: PreAuth                  produces: client IP, time, trace ctx
      ▼  Stage: Auth                     produces: Workspace, API Key, (IdP claims)
      ▼  Stage: PostAuth                 (identity-level ACLs, identity-level rate limits)
      ▼  Stage: RouteMatch               produces: Route, Route Type, Wire Format
      ▼  Stage: SessionResolve           produces: Session (created or looked up; absent for one-shot calls)
      ▼  Stage: ACL                      Policies: Deny over identity × route × deployment
      ▼  Stage: RateLimit                Policies: Throttle over identity × deployment × bucket state
      ▼  Stage: Routing                  Policies: Route, produces: selected Model Deployment
      ▼  Stage: PreDispatch              Policies: Account (Cost Budget), Mutate (Wire-Format Converter)
      ▼  Stage: Dispatch                 forwards to upstream
      ▼  Stage: PostDispatch             Policies: Observe, post-flight Account (actuals)
      │
      ▼
outbound response
```

Three properties hold:

- **Multiple Middlewares per Stage are normal.** Two AuthMiddlewares chained at `Auth` (legacy API key + IdP token) work fine; three RateLimitMiddlewares at `RateLimit` (per-Workspace, per-Deployment, per-Tag) work fine. The Pipeline declares the order; the Middlewares don't know about each other.
- **The Pipeline is per-Route-Type.** A health-check Route Type points at a 2-stage Pipeline (`PreAuth → Dispatch`). The full inference Pipeline above is what `/v1/chat/completions` uses. There are no if-statements inside `RateLimitMiddleware` skipping itself on health-checks — the health-check Pipeline simply doesn't include it.
- **Ordering is validated, not assumed.** Each Layer declares which Capabilities it Provides and Requires. `RateLimitLayer` Requires `Workspace`; `AuthLayer` Provides `Workspace`. The runtime walks the Pipeline at config-load and rejects any chain where a Required Capability is consumed before it is Provided.

The Pipeline above is conceptual. Today's gateway does most of this inline in `proxy_handler`; the Stage-and-Pipeline decomposition is the target.

## Why this factoring also pays off on the behavior axis

The same payoff pattern as Model / Wire Format separation: **once Information Source, Policy, and Action are first-class, the bespoke primitives collapse into one umbrella**. Rate Limit Rule, ACL, Cost Budget, Circuit Breaker, fallback, Tag-based routing — today these are six different shapes. With Policy as the umbrella they share configuration shape, evaluation infrastructure, observability, and composition rules. Adding a new primitive (e.g. a content-safety check) is "define a new Policy attached to the right Middleware", not "design a new bespoke primitive".

Part IV walks through what each of these looks like in the unified shape.

## Template for Part II

Each concept is documented with a fixed set of fields. Fields that would just restate others are omitted.

- **One-line definition.** What the concept *is* and what it *does*. Implementation-free.
- **Domain role.** One sentence locating it in the Part I picture.
- **In the code today.** Types, file paths, mechanism — or explicit "no first-class type" if absent.
- **Relationships.** Composition with other concepts.
- **Peer terminology.** Two to four rows naming what LiteLLM / Portkey / Kong AI Gateway / agentgateway / Envoy / Tower call it. Skipped where no informative peer exists.
- **Tensions and critique.** *Local* — points specific to this concept. Structural divergences (Provider-as-top-dog, Wire Format unnamed, no Policy umbrella, …) live once in [Part III](#part-iii--code-vs-concepts-gap); per-concept Tensions link there rather than repeat.

## Naming notes

Cross-cutting decisions recorded once.

- **"Route Type" vs. "Special Route".** The code calls the typed-route concept `SpecialRoute` (`crates/nanogateway-config/src/lib.rs:165`). In docs we call it **Route Type** — Kong AI Gateway's word for the same thing and the natural English term.
- **"API Key" vs. "Virtual Key".** LiteLLM and Portkey use **Virtual Key** for the gateway-issued credential. nanogateway uses **API Key** because that's the term HTTP clients consume (`Authorization: Bearer <key>`).
- **"Layer" vs. "Plugin".** Tower (the Rust framework nanogateway is built on) uses **Layer** for what Kong / APISIX call a "plugin". We adopt Layer: it doesn't imply dynamic loading and correctly describes the architectural role.
- **`tensorzero::` reserved prefix.** User-supplied names are wrapped in a `UserIdentifier` newtype that rejects the `tensorzero::` prefix at deserialization. See `crates/nanogateway-config/src/user_identifier.rs`.

---

# Part II — Concepts

## Index

**Domain axis** — what is being forwarded:

- [Model](#model)
- [Wire Format](#wire-format)
- [Provider](#provider)
- [Model Deployment](#model-deployment) *(outbound binding)*
- [Route Type](#route-type) *(inbound binding)*

**Inbound primitives** — what the gateway sees on the way in:

- [Route](#route)
- [Workspace](#workspace) *(identity — tenant)*
- [API Key](#api-key) *(identity — principal)*
- [Session](#session) *(entity owned by identity; aggregate root for state across requests)*

**Outbound primitives** — what the gateway uses on the way out:

- [Credential](#credential)

**Behavior axis** — how the gateway decides:

- [Information Source](#information-source) *(runtime data)*
- [Policy](#policy)
- [Action](#action)
- [Middleware](#middleware) *(executor)*
- [Layer](#layer) *(factory)*
- [Stage](#stage) *(named slot in lifecycle)*
- [Pipeline](#pipeline) *(per-Route configured chain)*
- [Capability](#capability) *(typed Provides / Requires declaration)*

**Policy instances realized today** (examples of the umbrella):

- [Rate Limit Rule](#rate-limit-rule) *(Policy with Throttle action)*
- [Access Control](#access-control) *(Policy with Deny action)*

**Planned** (linked to open issues):

- [Tag](#tag-issue-149), [Region](#region-issues-161-144), [Human Identity](#human-identity--idp-derived-workspace-issue-208), [Cost Budget](#cost-budget-issue-219) *(Policy with Account action)*, [Circuit Breaker](#circuit-breaker-issue-220) *(Policy with Deny action over health state)*, [Converter](#converter-new) *(Mutate Policy ingredient)*

---

## Model


**One-line definition.** A specific model offered by a Provider — chat-completion, embedding, reranker, image, or otherwise — identified by its intrinsic capabilities.

**Domain role.** The *capability identity* — what the user wants to talk to. Models are reached *through* [Model Deployments](#model-deployment); a Model is not itself a dispatch target. One of the four primary domain concepts (Part I).

**In the code today.** No first-class `Model` type. A `String` extracted at request-handling time by Route Type logic, filtered by `ProviderConfig.model_allowlist` / `model_denylist`. No metadata — no pricing, context window, capability flags, aliases.

**Relationships.** *Realized by* many [Model Deployments](#model-deployment); used as a dimension on [Rate Limit Rules](#rate-limit-rule); filtered by [Provider](#provider)-level allow/deny lists.

**Peer terminology.**

| Gateway | Term and treatment |
| --- | --- |
| LiteLLM | First-class entry in `model_list`. Carries alias, params, costs, context window. |
| OpenRouter | Namespaced `<provider>/<id>` — cross-Provider canonical IDs with cost + context-window metadata. |
| Portkey / Kong AI Gateway / agentgateway | First-class string with per-route selection; no rich metadata. |

**Tensions and critique.**

- *Structural:* bare `String` flowing through; namespaced by Provider rather than canonical → see [Part III §1](#1-provider-is-treated-as-top-dog-model-is-the-actual-primary).
- *Local:* no capability metadata, no aliases, no capability-based selection. LiteLLM and OpenRouter both carry these; nanogateway has none.
- Serving features and pricing — prompt caching, streaming, batch API, regional availability, cost per token — belong on [Model Deployment](#model-deployment), not here.

---

## Wire Format


**One-line definition.** The on-the-wire shape of an LLM request and response — serialization, fields, streaming envelope, operation set.

**Domain role.** The *protocol axis* (Part I), orthogonal to Model and Provider.

**In the code today.** Encoded in `SpecialRoute` enum tags (`crates/nanogateway-config/src/lib.rs:165`): each variant name (`openai_v1_chat_completions`, `anthropic_v1_messages`, …) identifies a Wire Format but never names the concept. Parsing behavior lives as per-variant `impl` methods rather than as a property of the Wire Format itself.

**Relationships.** Spoken by zero or more [Providers](#provider) for zero or more [Models](#model) — each combination is a [Model Deployment](#model-deployment). Bound to inbound URL patterns by [Route Types](#route-type). Converted by [Converters](#converter-new) (planned).

**Peer terminology.** No first-class name in any of LiteLLM, OpenRouter, Portkey, or agentgateway — Wire Format is everywhere implicit. Generic API gateways call it "API spec" / "schema".

**Tensions and critique.**

- *Structural:* the concept exists in code, unnamed → see [Part III §2](#2-wire-format-is-unnamed-it-lives-inside-route-type).
- *Local:* no registry. Adding a new Wire Format requires touching an enum variant plus eight match arms plus an OTel mapping (issue #203). A registry of `WireFormat` objects with `"I parse the model field at JSON pointer /model"` declarations would collapse this.

---

## Provider


**One-line definition.** An upstream LLM API the gateway can forward requests to.

**Domain role.** The *hosting service* (Part I) — hostname + credentials, exposing some Models over some Wire Formats.

**In the code today.** `ProviderConfig` struct at `crates/nanogateway-config/src/lib.rs:95`. Loaded as `HashMap<UserIdentifier, ProviderConfig>` under `[providers]` in TOML. Built-in defaults ship in `crates/nanogateway-config/builtin/defaults.toml` for `anthropic`, `aws_bedrock`, `gcp_vertex`, `google_ai_studio`, `openai`; user TOML is deep-merged in. Fields: `hostname`, `credential`, `use_tls`, `otel_provider_name`, allow/deny lists, `special_routes`. The first segment of an inbound URL selects exactly one Provider.

**Relationships.** *Hosts* many [Model Deployments](#model-deployment); *has* a [Credential](#credential); *speaks* one or more [Wire Formats](#wire-format) via its [Route Types](#route-type); *constrains* which [Workspaces](#workspace) can reach it.

**Peer terminology.**

| Gateway | Term and treatment |
| --- | --- |
| LiteLLM | Not a top-level object; a string prefix on each `model_list` entry. |
| Portkey | "AI Provider" (the upstream) + "Integration" (the stored credentials). |
| Kong AI Gateway / agentgateway | First-class, separated from Route / Backend. |

**Tensions and critique.**

- *Structural:* bundles routing namespace + credentials + policy + URL prefix → see [Part III §1](#1-provider-is-treated-as-top-dog-model-is-the-actual-primary).
- *Local:* two names per Provider (TOML key vs. `otel_provider_name`); built-in vs. user-defined invisible after deep-merge; AWS-shaped fields leak (`hostname` is a base; `service_subdomain` on the Credential).
- *Missing:* weighted / load-balanced variants (#65); provider-to-provider fallback at the Provider level (only at Credential, length ≤ 2).

---

## Model Deployment


**One-line definition.** A specific addressable way to reach a Model — the binding of a Model to a Provider via a Wire Format.

**Domain role.** The *outbound binding* (Part I) — the unit the gateway actually selects when forwarding a request. The natural attachment point for fallback, per-Deployment policy, pricing, serving-feature metadata.

**In the code today.** No first-class type. Implicit in the cross-product of a Provider's `special_routes` (Wire Formats) and its allowed Models. The gateway has no place to enumerate Deployments, attach policy to them, or reason about "the same Model at two Providers".

**Relationships.** *Has* one [Model](#model), one [Provider](#provider), one [Wire Format](#wire-format). *May carry* per-Deployment [Credential](#credential), [Rate Limit](#rate-limit-rule) scope, [Circuit Breaker](#circuit-breaker-issue-220) state, [Region](#region-issues-161-144) constraints. *Selected by* fallback / routing logic.

**Peer terminology.**

| Gateway | Term and treatment |
| --- | --- |
| LiteLLM | "Deployment" — first-class entry in `model_list` binding name → (provider, model, params, credentials). |
| OpenRouter | `<provider>/<model>` pair, namespaced, with cost + capabilities. |
| Azure OpenAI | "Deployment" — near-exact match. |

**Tensions and critique.**

- *Structural:* doesn't exist as a concept; everything below cascades from this → see [Part III §3](#3-model-deployment-doesnt-exist-as-a-concept).
- *Local:*
  - No enumeration: no admin endpoint, no config representation, no metric dimension.
  - No pricing: Anthropic, Bedrock, and Vertex price the same Claude differently; pricing lives nowhere. Session-budget enforcement (#219) needs this.
  - No serving-feature metadata: prompt caching, batch API, streaming, regional availability, exposed-context cap — all per-Deployment, all absent.
  - Health and breakers cannot attach: rate limits and breakers scope by (Provider, Model), which cannot distinguish "Claude at Anthropic" from "Claude at Bedrock".

---

## Route Type


**One-line definition.** A binding of an inbound URL pattern to a Wire Format on a specific Provider.

**Domain role.** The *inbound binding* — how the gateway recognizes which Wire Format a request is using when it arrives.

**In the code today.** `SpecialRoute` enum at `crates/nanogateway-config/src/lib.rs:165`, ~11 variants. Each variant carries `route: LiteralOrRegex`, `credential: Option<Credential>`, `region_capture_group: Option<String>`. The variant *tag* identifies the [Wire Format](#wire-format). Mirror enum `SpecialRouteKind` (line 139) kept in lockstep by test. Issue #203 proposes a metadata-table refactor.

**Relationships.** Belongs to one [Provider](#provider); identifies one [Wire Format](#wire-format); matches inbound [Routes](#route); may override [Credential](#credential).

**Peer terminology.** Kong AI Gateway uses **Route Type** directly (`llm/v1/chat`, `llm/v1/embeddings`); LiteLLM, Portkey, agentgateway have no direct equivalent — endpoint behavior is implicit in deployment or route config.

**Tensions and critique.**

- *Structural:* three concerns in one struct (URL pattern + Wire Format identity + Credential override) → see [Part III §4](#4-route-type-bundles-three-independent-concerns).
- *Local:*
  - "Special" is meaningless — vs. what? All typed routes are special; the untyped case is passthrough.
  - AWS fields on every variant (`region_capture_group`) are only valid for AWS-credentialed Providers. Constraint enforced at startup, not the type level.
  - Two enums (`SpecialRoute` + `SpecialRouteKind`) kept in sync by test.

---

## Route


**One-line definition.** A specific entry point on a Provider, identified by the inbound URL path.

**Domain role.** A primitive on the inbound side. Becomes meaningful when matched by a [Route Type](#route-type), which classifies it by Wire Format.

**In the code today.** No `Route` type. `String` / `&str` flowing through request handling, plus filter lists on `ProviderConfig`:

- `route_allowlist` / `route_denylist`: `Option<Vec<LiteralOrRegex>>` at `crates/nanogateway-config/src/lib.rs:120-122`.

For `POST /openai/v1/chat/completions`, the matched path is `/v1/chat/completions` (after stripping the Provider segment).

**Relationships.** Lives within a [Provider](#provider); may be classified by a [Route Type](#route-type); carries a [Model](#model) extracted per the Wire Format.

**Peer terminology.** Kong AI Gateway and agentgateway both use **Route** with the same URL-pattern meaning. LiteLLM's `Router` is a load-balancer, not URL matching — naming hazard worth flagging.

**Tensions and critique.**

- *Structural:* no first-class type — the only data-plane concept without a struct → see [Part III §4](#4-route-type-bundles-three-independent-concerns) (related: Route Type bundles the URL pattern itself).
- *Local:*
  - "Path" and "Route" used interchangeably; industry term is "route".
  - No HTTP method dimension (#7); no header / query dimensions; no per-Route policy attachment.

---

## Workspace


**One-line definition.** A tenant identity to which API Keys belong and against which Provider access and Rate Limits are scoped.

**Domain role.** A primary [identity information source](#information-source). Policies read it to decide what's allowed, what bucket to debit, what budget to charge.

**In the code today.** A `String` field on each API Key in the `tensorzero-auth` schema. No Workspace table — workspaces exist *implicitly* via references. Used by:

- `ProviderConfig.workspace_allowlist` / `workspace_denylist` (`crates/nanogateway-config/src/lib.rs:128`).
- Rate-limit rules: `rules.workspaces.<name>` and `defaults.workspaces.<name>.api_keys`.
- Sentinel `UNAUTHENTICATED_WORKSPACE` when `auth.required = false`.

**Relationships.** *Owns* many [API Keys](#api-key); constrained by [Provider](#provider) allow/deny; scope of [Rate Limit Rules](#rate-limit-rule).

**Peer terminology.**

| Gateway | Term and treatment |
| --- | --- |
| Portkey | "Workspace" — direct equivalent. |
| Anthropic admin API | "Workspace" — direct match. |
| LiteLLM | "Team" + "Organization" — two-level hierarchy. |
| Kong AI Gateway | "Consumer" — same role, user-flavored. |

**Tensions and critique.**

- *Local:*
  - No first-class entity. Renaming a Workspace requires updating every key referencing it; listing Workspaces is `SELECT DISTINCT`.
  - Two jobs in one concept: Provider-access boundary *and* rate-limit scope. They happen to coincide today.
  - Flat namespace; no hierarchy.
  - `UNAUTHENTICATED_WORKSPACE` is a magic value, inconsistent with the `tensorzero::` reserved-prefix convention.
- *Missing:* durable record (description, parent_id, budget); IdP-driven derivation (#208).

---

## API Key

> **Also known as:** "Virtual Key" in LiteLLM and Portkey.

**One-line definition.** A gateway-issued credential that authenticates an inbound request and identifies its Workspace.

**Domain role.** A primary [identity information source](#information-source) — per-key identity, alongside the per-tenant [Workspace](#workspace). Validated by the identity Middleware; downstream Policies read it as authoritative.

**In the code today.** Backed by the external `tensorzero-auth` crate (Postgres + in-process moka cache). Admin CRUD at `/v1/api_keys/*` (`crates/nanogateway/src/router.rs:54-59`, `admin.rs`). Schema: `public_id`, `workspace`, `description`, `expires_at`, `disabled_at`. Moka cache default 1 s TTL, 10 000 entries — bounds disable-key lag. `AuthConfig` (`crates/nanogateway-config/src/auth.rs`) gates whether the proxy listener requires a valid key.

**Relationships.** Owned by one [Workspace](#workspace); scope of per-key [Rate Limit Rules](#rate-limit-rule); validated by an inbound auth [Middleware](#middleware).

**Peer terminology.** LiteLLM and Portkey both call this **Virtual Key** specifically to emphasize gateway-issued (vs. upstream provider creds). Kong and agentgateway have generic API-key auth, not LLM-specific.

**Tensions and critique.**

- *Local:*
  - Two identifiers (`public_id` + bearer token); easy to confuse in audit.
  - No identity binding (no `user_id` / `email` / `idp_subject`); per-user attribution today relies on a `description` convention.
- *Missing:* budget / spend on the key (LiteLLM carries it); sub-Workspace scoping (no "this key only for Provider X"); short-lived credential model — static strings are the wrong primitive for human users (#208).

---

## Session

**One-line definition.** A bounded interaction with a Provider — typically multi-turn — that has identity, lifecycle, and aggregate state, and that one or more inbound requests are part of.

**Domain role.** An entity owned by an ([Workspace](#workspace), [API Key](#api-key)) tuple that requests participate in. Aggregate root for cumulative usage, cost, and audit. Not an identity itself — identities own Sessions; Sessions don't authenticate anyone.

**In the code today.** Not realized. The closest thing is OTel trace context, which is per-request and not session-aware. Issue #219 proposes a thin version ("session-level rate limiting" via a client-supplied ID); this entry takes the position that Session deserves to be a first-class entity, not a tag on a rate-limit dimension.

**Identity / lifetime / scope.**

- **Identity.** A Session ID — either created by the gateway, returned by the upstream and recorded, or supplied by the client (with forgery mitigation). The Anthropic Managed Agents `Session.id` and OpenAI Threads `thread.id` are concrete instances.
- **Lifetime.** Bounded — seconds (a one-shot streaming chat) to hours (a long agent run). State machine: `Provisional → Active → Idle ↔ Active → Completed | Failed`. Lifecycle is distinct from Workspace and API Key, which are persistent.
- **Scope.** A Session is owned by a (Workspace, API Key) tuple. It spans many inbound HTTP requests (Alice's calls to `/v1/sessions`, `/v1/sessions/{id}/events`, …). The gateway must be *session-stateful* — carrying session state across requests, where today it is request-stateless.

**Relationships.**

- *Owned by* one ([Workspace](#workspace), [API Key](#api-key)) tuple.
- *Reached through* one [Model Deployment](#model-deployment).
- *Aggregate root for* cumulative usage, cost, and audit across the requests that participate in it.
- *Read by* Policies as a scope dimension: per-session rate limits, per-session budgets, per-session audit.

**Peer terminology.**

| Vendor / framework | Term | Notes |
| --- | --- | --- |
| Anthropic Managed Agents | `Session` | Direct match — first-class resource with ID, lifecycle, `Session.usage`. |
| OpenAI Threads / Assistants | `Thread` (+ `Run`) | Thread is the persistent conversation; Run is one execution within it. |
| OpenAI Realtime | `Session` | WebSocket-level session with state. |
| LiteLLM | `session` / `trace` | Client-supplied identifier for grouping. Less rich than Anthropic. |

**Tensions and critique.**

- *Local:*
  - Today the gateway is request-stateless; promoting Session means introducing per-session state in either Postgres or Valkey. That's a real architectural shift.
  - Session ID provenance: gateway-minted vs. vendor-minted vs. client-supplied. Each has different trust properties.
  - Forgery: a client-supplied Session ID can be made up. The Session must be bound to its creating (Workspace, API Key) and verified on subsequent use.
- *Open design questions:*
  - **Session = Thread + Run** (OpenAI shape, two-level), or **Session = single-level** (Anthropic shape)? Either we admit both levels, or we collapse — the choice shapes how multi-turn conversations are modeled.

> **Deferred to [v3](abstractions-v3.md):** Session as the *target* of delegated actions (cancelling an in-flight Session via vendor API on the Principal's behalf, refunding accumulated Session cost, quarantining a Session across future requests). v3 also addresses what happens when the inbound connection closes but the upstream Session keeps running, and how vendor-emitted per-call observability markers (`span.model_request_start` / `_end`) attribute back to the Session when the actor of those calls is the vendor harness rather than the Principal.

---

## Credential


**One-line definition.** The means by which the gateway proves its identity to an upstream Provider.

**Domain role.** An *outbound* primitive — counterpart to the inbound API Key. Held by Providers (and per-Route-Type today; per-[Deployment](#model-deployment) in the cleaner model). Not an information source — Credentials are *applied* by the Dispatch Middleware, not *read* by Policies.

**In the code today.** `Credential` struct at `crates/nanogateway-config/src/credential.rs:14` with `CredentialKind ∈ {None, Aws (SigV4), Bearer, Header, Gcp (ADC)}` and an optional `Box<Credential>` fallback (length ≤ 2). Resolved at startup; runtime layer does not retry across the chain. AWS region is per-request, not on the Credential.

**Relationships.** Belongs to a [Provider](#provider) (default) or a [Route Type](#route-type) (override). Reads `CredentialSource` (env or literal) for secrets. Consumes a [Region](#region-issues-161-144) per request when SigV4.

**Peer terminology.** Portkey has **Integration** (a stored credential set). LiteLLM does not separate outbound from inbound — both are "API keys", which is a real conflation we deliberately avoid.

**Tensions and critique.**

- *Strength worth defending:* the Credential / API Key split is a real win over LiteLLM and Portkey's conflation.
- *Local:*
  - "Chain" of length ≤ 2 is not really a chain; `Option<Box<Credential>>` is at most two links.
  - Non-credential fields on `AwsCred` (`service_name`, `service_subdomain`) are upstream-routing data living on a credential.
  - Override location: per-Route-Type today; per-[Deployment](#model-deployment) in the cleaner model.
- *Missing:* STS refresh for short-lived AWS creds; rotation without restart; per-credential observability.

---

## Information Source


**One-line definition.** A typed runtime input a Policy can read when deciding — categorized by trust and origin.

**Domain role.** The *inputs* to the behavior axis. Every Policy is a function over Information Sources. Sources differ in how much weight a Policy can put on them: an ACL must read from authoritative sources only; an observability tagger can read from anything.

**Taxonomy.**

| Category | Trust | Examples |
| --- | --- | --- |
| **Identity** | Authoritative | Workspace, API Key public_id, IdP-derived subject + group claims (#208). |
| **Interaction state** | Authoritative for the gateway's own view | [Session](#session) ID and its aggregate state (usage rollup, lifecycle). |
| **Route** | Authoritative | Inbound URL path, HTTP method, matched [Route Type](#route-type), derived [Wire Format](#wire-format), selected [Model Deployment](#model-deployment). |
| **Time** | Authoritative | Wall clock, business-hours window, scheduled-maintenance windows. |
| **Network** | Authoritative *if* the proxy chain is trusted (signed `X-Forwarded-For`, mTLS) | Client IP, ASN, region of origin. |
| **Trace context** | Authoritative | OTel trace ID, baggage. |
| **Client-supplied (tamperable)** | Advisory only — never use as the sole input for safety decisions | [Tags](#tag-issue-149) (#149), non-auth headers, request body fields (model name, prompt content, tool definitions, parameters, attached images, requested capabilities like `stream` / `cache_control`). |
| **Gateway-observed state** | Authoritative for the gateway's own view | Rate-limit bucket levels, [Circuit Breaker](#circuit-breaker-issue-220) state (#220), recent latency / error rates per Deployment, response-cache hits, [Session](#session) lifecycle and usage rollup. |
| **Derived** | Authoritative (gateway computed it) | Capability requirements inferred from the request, estimated cost (input tokens × selected Deployment's pricing), selected Deployment after routing. |
| **External signals** | Trust depends on the channel | Feature flags, kill switches, A/B-test buckets, partner-vended deny lists, webhook commands. |
| **Response-side** | Authoritative (post-dispatch) | Upstream status code, actual token usage, latency, response body shape (tool-call presence, refusal pattern). |

**Relationships.** Read by [Policies](#policy); produced by the Middleware pipeline — earlier Middlewares produce sources that later Middlewares (and their Policies) read.

**Peer terminology.** Envoy has **filter metadata / dynamic metadata** for the same idea; OPA calls its analog the **input** document. LiteLLM and Portkey have no first-class term — inputs are scattered across kwargs and request body.

**Tensions and critique.**

- *Local:*
  - Doesn't exist as a named concept today; each primitive reads its inputs ad-hoc.
  - Trust labels are missing — nothing in code distinguishes "from a verified IdP" from "from a client header". Promoting this means encoding trust in the type of each source.
  - Response-side and external sources have no place at all today.

---

## Policy


**One-line definition.** A decision rule: a condition over Information Sources together with an Action to take when the condition fires.

**Domain role.** The *unit of decision-making* on the behavior axis. Every per-request decision the gateway makes (allow / deny, throttle, charge, route, mutate, observe, defer) is a Policy.

**Structure.** A Policy has three parts: **Reads** (which [Information Sources](#information-source) it consults), **Condition** (a boolean expression, implicit or explicit), **Action** (one of the [Action](#action) variants).

**Realized today.** [Rate Limit Rule](#rate-limit-rule) (Throttle), [Access Control](#access-control) (Deny).

**Planned.** [Cost Budget](#cost-budget-issue-219) (Account, #219), [Circuit Breaker](#circuit-breaker-issue-220) (Deny over health-state, #220), Fallback routing (Route), Tag-based routing / limiting (any Action with [Tag](#tag-issue-149) as input), capability-based routing (Route), Wire-Format reconciliation (Mutate via [Converter](#converter-new)).

**Peer terminology.** Open Policy Agent uses **policy / rule** as the direct match. agentgateway has **policy** first-class. Envoy has per-filter logic, no unified umbrella. LiteLLM has no umbrella — each primitive is bespoke.

**Tensions and critique.**

- *Structural:* the umbrella doesn't exist today; each policy-flavored primitive is bespoke → see [Part III §5](#5-no-policy-umbrella--every-policy-flavored-primitive-is-bespoke).
- *Local:* condition expressiveness is unsettled. Today's `Vec<LiteralOrRegex>` is one extreme; a general expression language is the other. Open question whether to push expressiveness or keep policies declarative-typed.

---

## Action


**One-line definition.** The single effect a Policy produces when its condition fires.

**Domain role.** The *effect vocabulary* of the behavior axis.

**The action vocabulary.**

| Action | Effect | Typical Policy |
| --- | --- | --- |
| **Deny** | Reject the request with an error response. Terminal. | ACL, kill switch, [Circuit Breaker](#circuit-breaker-issue-220) (open). |
| **Throttle** | Reject when a bucket is empty; otherwise debit. | [Rate Limit Rule](#rate-limit-rule). |
| **Account** | Accumulate against a counter; Deny when exhausted. | [Cost Budget](#cost-budget-issue-219). Pre-flight vs. post-flight evaluation, same Action. |
| **Route** | Pick a [Model Deployment](#model-deployment) from candidates. | Fallback selection (where target is one of the candidates we already control), capability match, A/B routing. |
| **Mutate** | Rewrite the request or response. Non-terminal. | Header injection, body redaction, [Tag](#tag-issue-149) attach, [Converter](#converter-new). |
| **Observe** | Emit a metric / log / span attribute. No request-flow effect. | Audit logging, per-Tag counters. |
| **Defer** | Hold the request until a condition clears. | Admission control, queueing. |

All seven act *on the current request* — the Policy fires because of the inbound request, and the effect lands on that request or its response. Source of control and object of policy coincide.

> **Out of v2 scope:** actions where the source and object diverge — the gateway calling a vendor's cancel API on a Principal's behalf, notifying an external system, quarantining a Session across future requests, refunding accumulated cost. These are *delegated effects* and are addressed in [v3](abstractions-v3.md) under the Principal/Actor model. v2 admits the Cancel-style category as a foreseeable extension but doesn't define it.

**Tensions and critique.**

- *Local:*
  - Today's primitives mix actions implicitly. `workspace_allowlist` is Deny; Rate Limit Rule is Throttle. Both exist; the shared vocabulary doesn't.
  - One Action per Policy is a position, not a necessity. Composition is via attaching multiple Policies at the same Stage rather than via a multi-Action Policy.
  - Defer is under-explored — no current request for it on the planned list.

---

## Access Control


**One-line definition.** A Policy with the [Deny](#action) action that rejects a request when its identity or route does not match an allowlist (or matches a denylist).

**Domain role.** A realized example of [Policy](#policy): Deny action over identity + route Information Sources.

**In the code today.** Not named as a single concept; realized as allowlist/denylist field pairs on `ProviderConfig` (`crates/nanogateway-config/src/lib.rs:95`):

- `workspace_allowlist` / `workspace_denylist` — reads [Workspace](#workspace).
- `model_allowlist` / `model_denylist` — reads [Model](#model).
- `route_allowlist` / `route_denylist` — reads [Route](#route).
- `region_allowlist` / `region_denylist` — reads AWS Credential region.

Each is `Option<Vec<LiteralOrRegex>>`. Denylist precedes allowlist. `None` = allow all; `Some([])` = deny all.

**Peer terminology.** Envoy has the **RBAC filter**; Kong has the **ACL plugin**. Both are first-class. LiteLLM and Portkey both express it as per-feature flags on team / virtual key, not as a unified concept.

**Tensions and critique.**

- *Local:*
  - Subject is implicit (the field name names it). Adding a new subject means a new field-pair on Provider.
  - Provider is the wrong attachment: "Team X may only use Claude at Bedrock" forces cross-coupling across two Providers (Part IV §3).
  - No "advisory vs. enforced" distinction — all ACLs are enforced. Staged rollouts would benefit from "warn but allow".
- *Missing:* ACL on Tag, Session, [Deployment](#model-deployment), [Wire Format](#wire-format) — none of these are valid subjects today.

---

## Rate Limit Rule


**One-line definition.** A [Policy](#policy) with the [Throttle](#action) action — a quota on consumption of a metered resource (requests, tokens) over a time interval at a chosen scope.

**Domain role.** A realized example of Policy: Throttle action over identity + bucket-state Information Sources, optionally dimensioned by Deployment-side data (Provider, Model).

**In the code today.** `RateLimitingConfig` in `crates/nanogateway-config/src/rate_limiting.rs`. Tree:

```text
rate_limiting
├── rules
│   ├── global                  → BucketSet for every request
│   ├── workspaces.<ws>         → BucketSet per workspace
│   └── api_keys.<key>          → BucketSet per api-key public id
└── defaults
    ├── workspaces              → fallback for any unlisted workspace
    │   └── <ws>.api_keys       → per-workspace api-key default
    └── api_keys                → global api-key default
```

Within any `BucketSet`: `inference.*` plus `providers.<p>.inference.*` and `providers.<p>.models.<m>.inference.*`. `Resource ∈ {requests, tokens}`. `Interval ∈ {second, minute, hour, day, week, month}`, UTC-aligned. Token-bucket on Valkey/Redis.

**Relationships.** Scopes reference [Workspace](#workspace), [API Key](#api-key); dimensions reference [Provider](#provider), [Model](#model); falls back through `defaults.*`.

**Peer terminology.** LiteLLM splits **Rate Limit (RPM/TPM)** from **Budget (USD)** — two concepts. Portkey unifies as one **Rate Limit policy**. Envoy and Kong have generic rate-limit primitives, not LLM-specific.

**Tensions and critique.**

- *Local:*
  - "Rule" is unusual — most peers say "rate limit" or "policy".
  - Two layouts: `rules.workspaces.<ws>` and `defaults.workspaces.<ws>` look similar but differ in nested shape.
  - Wall-clock alignment (UTC) instead of rolling windows is surprising.
- *Missing:* dollar / cost resource (#219); session-scoped rules (#219); pattern / breaker behavior (#220).
- *Missing dimensions:* [Model Deployment](#model-deployment) (can't rate-limit Claude-at-Bedrock separately from Claude-at-Anthropic); [Wire Format](#wire-format) / Route Type (can't rate-limit embeddings differently from chat). Both are downstream of the missing domain concepts → see [Part III §3](#3-model-deployment-doesnt-exist-as-a-concept).

---

## Middleware


**One-line definition.** A unit of cross-cutting behavior in the request pipeline — observing or modifying the request on the way in and the response on the way out.

**Domain role.** The *executor* of [Policies](#policy). A Middleware attaches at a [Stage](#stage) of a [Pipeline](#pipeline), reads from the [Information Sources](#information-source) available there, and applies the [Actions](#action) of the Policies attached to it. The same Middleware *type* may be instantiated multiple times in one Pipeline.

**In the code today.** axum's `from_fn` / `from_fn_with_state`. Two Middlewares: `admin_auth_middleware` (gates `/v1/api_keys`) and `overhead_tracking_middleware` (records gateway-internal latency). Attached via `.layer(...)` in `crates/nanogateway/src/router.rs`. The bulk of the pipeline (auth, workspace resolution, route matching, allow/deny, rate limiting, dispatch, observability) lives **inline** in `proxy_handler` (`crates/nanogateway/src/proxy.rs`).

**Relationships.** Produced by a [Layer](#layer); wraps a Service; composes with other Middlewares.

**Peer terminology.** Tower / axum / Express / Koa all use **middleware** (source idiom for this codebase). Envoy: **filter** (per-phase). Caddy: **middleware / handler** (module-driven). Kong / APISIX: **plugin** (we avoid the term — it implies dynamic loading).

**Tensions and critique.**

- *Structural:* underused as the spine; most cross-cutting work is inline in `proxy_handler` → see [Part III §5](#5-no-policy-umbrella--every-policy-flavored-primitive-is-bespoke) and the cross-cutting-symptom section that follows it.

---

## Layer


**One-line definition.** A factory that produces a Middleware — bound at startup to its config and dependencies, and declaring the [Capabilities](#capability) the Middleware Provides and Requires.

> **Naming note.** Tower's term. Kong / APISIX call it "plugin"; Caddy / NGINX call it "module"; Envoy calls it "filter factory". We adopt Layer: Tower already uses it, it doesn't imply external code execution, and it correctly describes the role.

**Domain role.** The *constructor* of Middleware **and the unit of capability declaration**. Adding a Layer to a Pipeline tells the runtime what config the Middleware needs, what it Provides, and what it Requires.

**In the code today.** `tower::Layer` trait, used implicitly via `from_fn` / `from_fn_with_state`. No first-class Layer concept in nanogateway code — no struct named `Layer`, no registry, no "this feature ships as a Layer" convention.

**Relationships.** Produces a [Middleware](#middleware) per Service it wraps; composes via `ServiceBuilder` or chained `.layer(...)`.

**Peer terminology.** Tower / axum: **Layer** (source). Envoy: **filter factory**. Caddy: **module** (loaded by name). Kong / APISIX: **plugin** (real dynamic loading; we avoid).

**Tensions and critique.**

- *Structural:* no registry or composition point — cross-cutting behavior can't be opted into per Route / Deployment from config → see [Part III §5 + cross-cutting symptom](#5-no-policy-umbrella--every-policy-flavored-primitive-is-bespoke).
- *Local:*
  - Overloaded word: Tower Layer vs. "layer of the stack" — be explicit.
  - No Capability declaration today; ordering is hand-maintained.

---

## Stage


**One-line definition.** A named slot in the request lifecycle at which one or more Middlewares run.

**Domain role.** Gives the [Pipeline](#pipeline) a *shape* independent of which concrete Middlewares occupy each slot — "rate-limiting", "ACL", "routing" as moments in time, not as fixed code.

**The standard Stages.**

A nanogateway inference Pipeline visits these Stages in order. Not every Pipeline visits every Stage; trivial Pipelines (health-check, metrics scrape) skip most.

| Stage | Purpose | Capabilities typically Provided / Required |
| --- | --- | --- |
| `PreAuth` | Things that don't need identity. IP allow/deny, kill switches, OTel context propagation. | Provides: client IP, time, trace ctx. |
| `Auth` | Establish identity. | Provides: Workspace, API Key, (IdP claims). |
| `PostAuth` | Identity-level checks that don't need a route. | Requires: identity. Applies: identity-level ACLs, identity-level rate limits. |
| `RouteMatch` | Resolve the inbound URL to a typed Route. | Requires: identity. Provides: Route, [Route Type](#route-type), inbound [Wire Format](#wire-format). |
| `SessionResolve` | Establish the [Session](#session) the request belongs to: create one (when the request body creates a new session), resolve one (when the inbound URL or body carries a Session ID), or mark "no session" (one-shot direct LLM call). | Requires: identity, route. Provides: optional `Session`. |
| `ACL` | Route-aware allow/deny. | Requires: identity, route. Applies: Deny [Policies](#policy). |
| `RateLimit` | Throttle against buckets. | Requires: identity, route, deployment candidates. Applies: Throttle Policies. |
| `Routing` | Select a [Model Deployment](#model-deployment) from candidates. | Requires: capability requirements, deployment health. Provides: selected Deployment. |
| `PreDispatch` | Pre-flight against the selected Deployment: budget accounting, Wire-Format conversion, header injection. | Requires: selected Deployment, estimated cost. Applies: Account, Mutate Policies. |
| `Dispatch` | The actual upstream call. | Requires: prepared request. Provides: upstream response. |
| `PostDispatch` | Observability, post-flight accounting (actual tokens, latency), response-shaping. | Requires: response. Applies: Observe, post-flight Account, Mutate Policies. |

**Relationships.** Contains zero or more [Middlewares](#middleware) per [Pipeline](#pipeline) that uses it. Constrained by [Capability](#capability) declarations: a Stage's Middlewares may only Require Capabilities Provided earlier.

**Peer terminology.** Kong has **plugin priority phases** (`access`, `header_filter`, `body_filter`, `log`) — closest direct match. Envoy has **filter phases** (more implementation-flavored). Caddy has **order directives**. systemd's `After=` / `Before=` is the conceptual parallel.

**Tensions and critique.**

- *Local:*
  - Doesn't exist today; `proxy_handler` is one big function.
  - The standard-Stages list above is a proposal — some may collapse (PostAuth into ACL?), some may split. Names are placeholders.
  - Cross-Stage Middleware (one that wants to run at both `PreDispatch` and `PostDispatch`) is unaccounted for. Caddy and Kong both handle this.

---

## Pipeline


**One-line definition.** A named, ordered sequence of [Stages](#stage) and [Middlewares](#middleware) that a class of requests flows through.

**Domain role.** The *unit of per-Route-Type configuration*. A [Route Type](#route-type) references a Pipeline by name; the Pipeline owns which Middlewares run, in what order, with what config. This is how the gateway expresses "different requests need different processing" without per-route `if`-branches scattered through every Middleware.

**Structure.** A Pipeline declares which Stages it visits (subset of the standard list — skipping is legal if the Capability graph stays valid), which Middlewares run at each Stage (multiple are allowed; their relative order is part of the Pipeline), and per-Middleware config (each instance configured separately).

**Example: two Pipelines.**

```toml
[pipelines.inference]
auth          = ["api_key_auth", "idp_token_auth"]   # two Middlewares at Auth Stage
route_match   = ["builtin_route_match"]
acl           = ["workspace_acl", "deployment_acl"]
rate_limit    = ["workspace_rpm", "deployment_tpm", "tag_burst"]   # three at RateLimit
routing       = ["fallback_chain"]
pre_dispatch  = ["cost_budget", "wire_format_converter"]
dispatch      = ["upstream_dispatch"]
post_dispatch = ["otel_emit", "actual_cost_account"]

[pipelines.health_check]
pre_auth = ["allow_local_ip_only"]
dispatch = ["ping_handler"]
```

The `/v1/chat/completions` Route Type points at `inference`; a `/health` Route Type points at `health_check`. Adding a third Pipeline (e.g. `inference_passthrough` that skips Wire-Format conversion for native clients) is a config-only change.

**Relationships.** Composed of [Stages](#stage) and [Middlewares](#middleware); referenced by [Route Types](#route-type) (and potentially other entry points); validated by the [Capability](#capability) graph at config-load.

**Peer terminology.** Envoy has **filter chain** (per-listener / per-route) and Caddy has **route handler list** — direct matches. Kong has the same in spirit but implicit (ordered by plugin priority, not explicit chain). LiteLLM has no equivalent.

**Tensions and critique.**

- *Structural:* doesn't exist today — one implicit Pipeline (`proxy_handler`) for everything → see [Part III §5 + cross-cutting symptom](#5-no-policy-umbrella--every-policy-flavored-primitive-is-bespoke).
- *Open design questions:*
  - Per-Deployment Pipelines (tail-Pipeline per Deployment for custom retry / observability)?
  - Reuse / inheritance between Pipelines that share most of their Middlewares — copy/paste vs. composition mechanism?
  - Capability-graph validation across every Pipeline at startup is non-trivial if Pipelines are reloadable.

---

## Capability


**One-line definition.** A Layer's typed declaration of which [Information Sources](#information-source) it Provides downstream and Requires from upstream.

**Domain role.** The *typed contract* between Layers in a [Pipeline](#pipeline). Capabilities turn ordering from a hand-coded discipline into a runtime-checkable invariant, and keep composition safe when Pipelines are constructed per Route Type.

> **Capability vs. Information Source.** A Capability is the *startup-time declaration* ("this Layer Provides `Workspace`"). An Information Source is the *runtime data* (the actual `Workspace = "team_eng"` value). The Capability graph is validated at config-load; the Information Sources flow at request time.

**Structure.** A Layer declares `Provides` (Capabilities its Middleware will set on the request context) and `Requires` (Capabilities that must be present when its Middleware runs). Example: `AuthLayer` Provides `{Workspace, APIKeyPublicId}`; `RateLimitLayer` Requires `{Workspace, APIKeyPublicId, SelectedDeployment}`.

**Runtime behavior.** At config-load, for each Pipeline: walk Stages in order, track the set of Provided Capabilities, and for every Layer check Requires ⊆ Provided. Fail-fast on missing. Same algorithm as Caddy module provisioning and systemd unit ordering.

**Relationships.** Declared by [Layers](#layer); realized at runtime as [Information Sources](#information-source); validated against [Pipelines](#pipeline) at config-load.

**Peer terminology.** Caddy: **`Provides()` / `Requires()`** on Module — direct match, validated at provisioning. systemd: **`Requires=` / `After=` / `Before=`** — conceptually identical. Tower / Envoy / Kong: implicit, no first-class concept.

**Tensions and critique.**

- *Structural:* doesn't exist today — Information Source dependencies are implicit in code order inside `proxy_handler` → see [Part III §5 + cross-cutting symptom](#5-no-policy-umbrella--every-policy-flavored-primitive-is-bespoke).
- *Open design questions:*
  - Granularity: `Workspace` vs. coarser `Identity` (Workspace + API Key + IdP claims)?
  - Optional Capabilities: a third state for "Read-if-present" Middlewares (e.g. an observability tagger that uses `IdPSubject` if available)?
  - Provides cardinality: two Layers Providing the same Capability — error, or "last write wins"? Reasonable default: error, with explicit override syntax.

---

## Planned abstractions

Recorded so the naming is fixed before code lands.

### Tag (issue #149)

- **Definition.** A user-supplied label attached to a request, used to identify and group it for observability and policy decisions.
- **Domain role.** A free-form dimension that crosses tenancy and routing boundaries.
- **Peer terminology.** LiteLLM: Tag. Datadog / OTel: tag / attribute. Portkey: metadata. Kong: header-derived.
- **Open.** Carrier (header? body? both?). Namespace convention. Composition with Workspace/API-Key scoping in rate limits.

### Region (issues #161, #144)

- **Definition.** The geographic locality at which a request is served by its Provider, when the Provider exposes multiple localities.
- **Domain role.** A request dimension that constrains Deployment selection (only Deployments in matching locality are eligible) and that some Credentials require to sign requests.
- **Status today.** Implicit via Credential machinery and Route Type `region_capture_group`. Planned to be promoted to a first-class request dimension.
- **Peer terminology.** AWS: region. GCP: location. LiteLLM: per-deployment region.
- **Open.** Whether Region is a [Model Deployment](#model-deployment) attribute, a request attribute that filters Deployments, or both.

### Human Identity / IdP-derived Workspace (issue #208)

- **Definition.** A credential representing an authenticated human user, deriving identity and Workspace from an active SSO session rather than from a stored secret. Coexists with the static [API Key](#api-key), which remains the right primitive for services.
- **Domain role.** A second inbound credential type, sitting alongside API Key but with a different lifecycle (short-lived, IdP-bound).
- **Peer terminology.** No clean equivalent at peers — LiteLLM and Portkey treat humans with the same static-key model that's known to be broken. Kong has OIDC plugins, generic.
- **Open.** Credential shape (opaque vs. JWT). IdP integration model. Workspace derivation from group claims.

### Cost Budget (issue #219)

- **Definition.** A [Policy](#policy) with the [Account](#action) action that caps cumulative USD spend at a chosen scope (Workspace, API Key, Session) over a chosen interval.
- **Domain role.** A Policy instance. Reads from estimated-cost (pre-flight) or actual-cost (post-flight) Information Sources — both of which require [Model Deployment](#model-deployment) pricing data to compute.
- **Peer terminology.** LiteLLM: Budget (separate from RPM/TPM). Portkey: spend limits. OpenRouter: per-key credit balance.
- **Open.** Pre-flight vs. post-flight enforcement (deny on estimated overrun vs. account against actuals and warn). Cached vs. uncached token splits. Granularity: per-Session (#219) vs. per-Workspace per-day vs. per-Deployment.

### Circuit Breaker (issue #220)

- **Definition.** A [Policy](#policy) with the [Deny](#action) action driven by an internal state machine — closed/half-open/open — over Deployment-health Information Sources. Temporarily halts traffic to a Deployment (or from an identity) when failure or abuse patterns are detected, and resumes once the system appears healthy.
- **Domain role.** A Policy instance. The state machine itself is gateway-observed state (an Information Source). The Deny is the action.
- **Peer terminology.** Envoy / Hystrix / Resilience4j: circuit breaker. Portkey: guardrail (broader). LiteLLM: cooldown / fallback.
- **Open.** Attachment point: per-Deployment (provider-side breakers) vs. per-(identity, Deployment) (client-side breakers, #220) vs. per-Session. Both probably exist, as different Policy instances.

### Converter (new)

- **Definition.** A translator between two Wire Formats — accepting a request in `W_in`, producing an equivalent request in `W_out`, and translating the response on the way back.
- **Domain role.** Makes [Wire-Format reconciliation](#part-i--conceptual-model) expressible. The third orthogonal decision in the fallback factoring: capability match → Deployment pick → wire-format reconcile.
- **Peer terminology.** LiteLLM: implicit (every entry in `model_list` is reached via OpenAI Chat Completions inbound; internal transcoders handle the mapping). OpenRouter: implicit (always-OpenAI inbound). agentgateway: not first-class.
- **Open.** Lossy conversions (features in `W_in` with no `W_out` equivalent). Whether Converters compose (`W_in → W_mid → W_out` when no direct `W_in → W_out` exists). Where Converters attach (per-[Model Deployment](#model-deployment)? per-[Wire Format](#wire-format) pair? per-request?).

---

# Part III — Code-vs-concepts gap

The current code grew bottom-up from "proxy HTTP to upstream LLM APIs". That perspective makes Provider the top-level concept (it's the URL prefix; it owns the credential; it lists the route patterns), Model a string inside it, and everything else a property of Provider. Read against Part I, four structural problems result. The per-concept Tensions sections each describe a local symptom of one of these.

## 1. Provider is treated as top dog; Model is the actual primary

In the domain, **Model is what the user cares about** — they want to talk to Claude Opus 4.7. The Provider is *where it happens to live*. In the code, Provider is the top-level config section and Model is a `String` filtered by Provider-level allow/deny lists.

Consequences:

- A Model has no identity outside the Provider where it's first seen. "The same Claude Opus 4.7 reached via Anthropic vs. via Bedrock" is two unrelated strings with no shared identity.
- Per-Model concerns (pricing, context window, capability flags, aliases) have nowhere to live — they'd be on the Model object, which doesn't exist.
- Cross-Provider operations (capability-based fallback, "the cheapest Deployment of this Model right now") cannot be expressed.

## 2. Wire Format is unnamed; it lives inside Route Type

The most important orthogonal axis in the system — the protocol shape used to talk to a Model — has no name in the code. It's smeared across the variant tags of the `SpecialRoute` enum. Every variant identifies a Wire Format, but the Wire Format is never a thing.

Consequences:

- The question "what Wire Formats does Provider X speak?" cannot be answered directly; you reverse-engineer it from the variants present in `special_routes`.
- The question "which Model Deployments speak the same Wire Format?" — required for passthrough vs. translation — cannot be asked.
- Wire-format translation (a [Converter](#converter-new)) is unexpressible because Wire Format itself is unexpressible.

## 3. Model Deployment doesn't exist as a concept

The (Model, Provider, Wire Format) triple is **implicit**. The gateway never enumerates Deployments, never attaches policy at the Deployment level, never reasons about "the same Model via two Deployments". Consequences cascade:

- Rate limits can dimension by (Provider, Model) but not by Deployment — "rate-limit Claude-at-Bedrock separately from Claude-at-Anthropic" can't be written.
- Per-Deployment credential overrides exist today, but they live on Route Type (which is the wrong place — credentials are an outbound concern tied to how you reach the Deployment, not to the inbound URL pattern).
- Health and circuit-breaker state cannot attach at the Deployment level; #220 will have to invent a place to put it.

## 4. Route Type bundles three independent concerns

A `SpecialRoute` entry is simultaneously (1) a URL pattern, (2) a Wire Format identity, and (3) a Credential override. In the cleaner model these are three separate attachments:

| Concern | Where it should belong |
| --- | --- |
| URL pattern that matches an inbound Route | A [Route](#route)-level binding (URL pattern + Wire Format reference) |
| Wire Format identity | The [Wire Format](#wire-format) registry itself |
| Credential override | The [Model Deployment](#model-deployment) (or [Provider](#provider)) — outbound auth concern |

Today they're fused because Route Type is the *only* place per-route metadata can attach. As a result, adding any new per-route concern (a Tag default, a retry policy, a Converter selection) means widening the `SpecialRoute` enum further — which is already a maintenance hotspot per #203.

## 5. No Policy umbrella — every policy-flavored primitive is bespoke

Rate Limit Rule, `workspace_allowlist` / `model_allowlist` (i.e. ACL), the planned Cost Budget (#219), the planned Circuit Breaker (#220), the planned Fallback chain, the planned capability-based routing — these are six (or more) primitives that fundamentally share a shape: read some Information Sources, evaluate a condition, take an Action. Today each is designed independently:

- Rate Limit Rule has its own config tree (`[rate_limiting.rules.*]`), its own Valkey-backed state, its own evaluation code.
- ACL is six `*_allowlist` / `*_denylist` field pairs on `ProviderConfig`, evaluated inline in `proxy_handler`.
- Circuit Breaker has no agreed-upon attachment point or config shape (#220 leaves it open).
- Cost Budget has nowhere to read pricing from (Part III problem 3 — no Model Deployment to attach price to).
- Fallback has no place to live at all.

The consequence is reinvented infrastructure: every new policy-flavored primitive ships its own config format, its own state store, its own observability tags, its own audit log. The shared abstractions ([Policy](#policy), [Information Source](#information-source), [Action](#action)) would let one shape (and one Middleware stage) serve all of them.

The deeper consequence is that these primitives **cannot compose**. You cannot today say "rate-limit AND charge a budget AND check the circuit breaker AND apply the ACL on every request" as one declarative configuration — each is enforced (or not) by separate code paths. In the Policy umbrella shape, this is "attach these Policies to the appropriate Middleware stages" — one mechanism.

## Cross-cutting symptom: the request pipeline doesn't flow through Middlewares — and has no Stage / Pipeline / Capability structure

The gateway has a Middleware seam (axum / Tower), but most cross-cutting work — Workspace resolution, Route-Type matching, Model extraction, rate-limit checking, Credential injection, observability tagging — happens **inline** in `proxy_handler`. Three consequences, each a missing structural concept:

- **No Stages.** There is no named-slot list ("PreAuth", "Auth", "RateLimit", …) that a new behavior can attach to. Adding a new check means picking a line in `proxy_handler` to insert it at.
- **No Pipelines.** There is one implicit Pipeline for every request. Health-check requests run through the same handler as inference requests. Per-Route behavior variation has nowhere to live except inline route-specific `if`-branches inside Middlewares, which scatters conditional logic across the codebase.
- **No Capability declarations.** Information Source dependencies (this needs Workspace before that runs) live in code-order, not declarations. Reordering or extending the pipeline is a manual code review against an unwritten dependency graph.

Reframing the inline logic as a chain of Middlewares — each attached at a Stage, each declaring its Provides/Requires Capabilities, each Pipeline addressable by name and selected per Route Type — is the natural decomposition. This is an architectural change out of scope for this doc, but it is the kind of thing a Part-I-shaped redesign would land cleanly.

## Summary table

| Part I concept | Concept in code today | Gap |
| --- | --- | --- |
| **Model** (capability) | `String` filtered by Provider allow/deny | No type. No metadata. No cross-Provider identity. |
| **Wire Format** (protocol) | `SpecialRoute` enum tags | No type. Behavior scattered across per-variant methods. |
| **Provider** (host) | `ProviderConfig` struct | Exists, but bundles routing prefix + creds + policy + URL host. |
| **Model Deployment** (Model × Provider × Wire Format) | — | Doesn't exist. Implicit in cross-product of Provider + special_routes + allowed models. |
| **Route Type** (inbound binding) | `SpecialRoute` enum | Exists, but bundles three concerns. |
| **Route** (inbound URL) | `String` + filter lists | No type. |
| **Workspace** | `String` field on API Key | No durable record. |
| **Converter** (Wire-Format translation) | — | Doesn't exist. |
| **Information Source** (typed input to policies) | Ad-hoc inputs per primitive | No taxonomy. No trust labels. Identity, route, body, state, time all blended. |
| **Policy** (decision rule) | Each policy-flavored primitive bespoke | No umbrella. Six (or more) primitives reinvent the same shape. |
| **Action** (effect a policy produces) | Implicit per primitive | No shared vocabulary. Deny / Throttle / Account / Route / Mutate / Observe all mixed. |
| **Middleware as Policy executor** | Two Middlewares exist; most logic inline in `proxy_handler` | Pipeline does not flow through Middlewares; cross-cutting work is hand-stitched. |
| **Stage** (named lifecycle slot) | — | Doesn't exist. New behaviors have no named insertion point. |
| **Pipeline** (per-Route Middleware chain) | One implicit chain (`proxy_handler`) for every request | Doesn't exist. Per-Route variation must use inline conditionals. |
| **Capability** (typed Provides/Requires) | Dependencies implicit in code order | Doesn't exist. No startup validation; reordering is unchecked. |

---

# Part IV — What the cleaner concepts buy us

Part III named the structural gaps along both axes — the domain axis (no Model Deployment, no Wire Format) and the behavior axis (no Policy umbrella, no Information Source taxonomy). This part shows the *functional cost*: every downstream primitive has to invent a workaround. With the cleaner concepts, each one collapses to "a Policy with action X reading information sources Y" — one shape, many instances.

The pattern that repeats in every section below:

- **Today**, the primitive is bespoke: its own config format, its own evaluation code, its own state.
- **With the cleaner concepts**, it's a [Policy](#policy) with a named [Action](#action), reading from named [Information Sources](#information-source), attached to a Middleware stage. The same machinery serves all of them.

Equally important is what the domain axis adds: today no primitive can attach to "the same Model at different Providers" or "this Wire Format" or "this specific Deployment", because those concepts don't exist. So the workaround is to duplicate rules across Providers, leave cases unexpressible, or widen `SpecialRoute` until it absorbs the missing concept.

## Rate limiting

**Today.** The bucket tree dimensions on `providers.<p>.models.<m>`. The (Provider, Model) tuple identifies what gets limited. So:

```toml
# "Limit Claude usage at Anthropic to 100 RPM and at Bedrock to 50 RPM"
[rate_limiting.rules.workspaces.team_eng.providers."anthropic".models."claude-opus-4-7".inference]
requests_per_minute = 100

[rate_limiting.rules.workspaces.team_eng.providers."aws_bedrock".models."anthropic.claude-opus-4-7-v1:0".inference]
requests_per_minute = 50
```

Two rules. Different model-name spellings (`claude-opus-4-7` vs. Bedrock's ARN-flavored form). The fact that these refer to *the same Model* is invisible. And there is no dimension at all for **Wire Format** — you cannot say "limit chat completions globally to 1000 RPM but embeddings to 100 RPM" without giving up the per-Provider dimension.

**With Model Deployment + Wire Format.**

```toml
# Per Deployment — same Model, different Deployments, different limits
[rate_limiting.rules.workspaces.team_eng.deployments."claude-opus-4-7@anthropic".inference]
requests_per_minute = 100

[rate_limiting.rules.workspaces.team_eng.deployments."claude-opus-4-7@bedrock-converse".inference]
requests_per_minute = 50

# Per Wire Format — orthogonal, composes
[rate_limiting.rules.global.wire_formats."openai_v1_embeddings".inference]
requests_per_minute = 1000
```

Two orthogonal dimensions, both first-class. "All Claude usage" rolls up by Model; "OpenAI-compatible embeddings" rolls up by Wire Format; "Claude at Bedrock" rolls up by Deployment.

## Cost budgets (issue #219)

**Today.** Issue #219 proposes `max_budget_per_session` in USD. Pricing isn't anywhere in the system. Token counts are in OTel spans; price per token is not. (Provider, Model) doesn't determine price (Bedrock and Anthropic price the same Claude differently). Implementing #219 today requires bolting on a pricing table indexed by (Provider, Model) — which is exactly a Model Deployment table without the name.

**With Model Deployment carrying pricing.**

```toml
[deployments."claude-opus-4-7@anthropic"]
input_token_cost_usd          = 0.000015
output_token_cost_usd         = 0.000075
cached_input_token_cost_usd   = 0.0000015

[deployments."claude-opus-4-7@bedrock-converse"]
input_token_cost_usd  = 0.000015
output_token_cost_usd = 0.000075
# Bedrock historically lagged Anthropic on price changes — cleanly modeled.

[budgets.workspaces.team_eng]
usd_per_day = 100

[budgets.sessions]
usd_per_session = 5
```

Per-request cost = `tokens × deployment.cost`. Closed-form. Cached vs. uncached input is two fields on the Deployment.

## Session-scoped governance (stateful interactions, threads, agent-run API surface)

**Today.** Sessions don't exist as a concept. A stateful interaction — an Anthropic Managed Agents run, an OpenAI Thread, a Realtime session — fires multiple HTTP requests (`POST /v1/agents`, `POST /v1/sessions`, `POST /v1/sessions/{id}/events`, …). Each gets a separate request-scoped span. Per-session budgets, per-session rate limits, per-session audit have nowhere to attach. The only available scope is the API Key, which is too coarse (one key issues many sessions).

**With Session as a first-class entity.**

```toml
# Per-session rate limits
[rate_limiting.rules.sessions]
inference.requests_per_minute = 100        # cap chatter inside one session
inference.tokens_per_session  = 1_000_000  # cap total tokens accumulated across the session

# Per-session budgets
[budgets.sessions]
usd_per_session = 5
# Cumulative across all sessions of a Workspace
[budgets.workspaces.team_eng]
usd_per_day = 1000
```

These are Reactive policies: each inbound request to a Session-API endpoint (`/v1/sessions/{id}/events`, etc.) triggers the policy on its way through the Pipeline; the Throttle / Account action acts on that request. Source of control and object of policy are the same — the inbound request. The Session is just the scope dimension the policy reads.

Multi-request continuity is automatic. The first request (`POST /v1/sessions`) enters the Pipeline; `SessionResolve` Stage creates the Session and records `(Workspace, API Key, Deployment)` ownership. The second request (`POST /v1/sessions/{id}/events`) enters the same Pipeline; `SessionResolve` looks the Session up by ID, verifies its (Workspace, API Key) match the inbound credentials, loads its cumulative `usage`. Downstream Middlewares get the Session as a Capability with full state already populated.

Cost attribution and observability roll up cleanly. Every span on every per-event request carries `session.id`; per-Deployment pricing applied to the tokens reported in those requests gives a precise `Session.usage` rollup attributable to one (Workspace, API Key, Session) tuple.

> **Deferred to [v3](abstractions-v3.md):** *cancelling* an in-flight Session via the vendor's cancel API on a Principal's behalf (a delegated action where the gateway is the Actor); *quarantining* a Session across future requests; *refunding* accumulated Session cost. All require the Principal/Actor distinction v2 doesn't articulate. Per-session circuit breakers that *trip* on observed state are v2-compatible; what they *do* when they trip (Deny next request — v2; Cancel upstream — v3) splits between the two docs.

## Workspace / API Key access control

**Today.** Workspace access is a Provider attribute (`workspace_allowlist`). Model access is a Provider attribute (`model_allowlist`). To say "team\_eng may use Claude only via Bedrock":

```toml
[providers.anthropic]
workspace_allowlist = ["team_eng", "team_research"]
model_denylist = ["regex::^claude-.*"]  # NB: blocks team_research's Claude usage too!

[providers.aws_bedrock]
workspace_allowlist = ["team_eng", "team_research"]
# Claude allowed.
```

The dimensions cross-couple. Tightening one team's rule affects every other team sharing the Provider, because the rule lives on Provider, not on (Workspace, Deployment).

**With Model Deployment as an ACL subject.**

```toml
[acl.workspaces.team_eng]
allowed_deployments = ["claude-opus-4-7@bedrock-converse"]

[acl.workspaces.team_research]
allowed_deployments = ["regex::^claude-.*@.*"]
```

One Workspace, one allowlist of Deployments. Independent. Renames don't ripple.

## Fallback

**Today.** Provider-to-Provider fallback isn't expressible. Only Credential has a fallback (length ≤ 2). "If Anthropic returns 5xx, retry on Bedrock-Claude" requires client cooperation — which defeats the purpose of having a gateway.

**With Model Deployment as the unit of fallback.**

```toml
[routing.targets."claude-class"]
fallback_chain = [
  "claude-opus-4-7@anthropic",
  "claude-opus-4-7@bedrock-converse",
  "claude-sonnet-4@anthropic",   # capability-level fallback
]
```

Fallback is an ordered list of Deployment IDs. Wire-Format conversion happens transparently when consecutive entries differ from the inbound (see Part I).

## Wire-format translation (bridging)

**Today.** An inbound `POST /openai/v1/chat/completions` can only be served by something that natively speaks OpenAI Chat Completions. There is no path to "accept OpenAI Chat Completions inbound, dispatch to Anthropic Messages upstream". The capability is structurally absent — there is nothing called "OpenAI Chat Completions" or "Anthropic Messages" in the codebase to translate between; both are buried as enum tags.

**With Wire Format + Converter.**

```toml
[converters]
"openai_v1_chat_completions->anthropic_v1_messages" = "builtin::openai_to_anthropic"
"openai_v1_chat_completions->aws_bedrock_converse"  = "builtin::openai_to_bedrock_converse"
```

Routing decision: inbound Wire Format `W_in`; chosen Deployment speaks `W_dep`. If equal, passthrough. Else, look up `Converter(W_in, W_dep)` and run it. BYOK setups where developers keep using one client SDK (OpenAI Python, Anthropic Python, …) while the gateway picks any backend become a config change, not a feature request.

## Circuit breakers (issue #220)

**Today.** Issue #220 describes provider-side and client-side breakers but is vague on *what* the breaker attaches to — Provider? Model? API Key? Session? The doc is vague because the natural attachment point doesn't exist.

**With Model Deployment.** Provider-side breakers attach to **Deployments**. Client-side breakers attach to (Workspace, Deployment) or (API Key, Session). Half-open probes target one Deployment. Tripping `claude-opus-4-7@bedrock-converse` reroutes the next requests to `claude-opus-4-7@anthropic` via the existing fallback chain — without tripping the unrelated `gpt-5@openai`.

## Observability

**Today.** Spans tag `gen_ai.provider.name` and `gen_ai.request.model`. With those two strings you cannot:

- Distinguish "Claude at Anthropic via Anthropic Messages" from "Claude at Anthropic via some other Wire Format" — no Wire Format attribute exists.
- Roll up "all Claude traffic across Providers" without joining on the model name across Provider tags, which is fragile because the spellings differ (`claude-opus-4-7` vs. `anthropic.claude-opus-4-7-v1:0`).
- Attribute cost — token counts are there, pricing isn't.

**With Model + Model Deployment as span attributes.** Spans tag `model.id` (canonical, cross-Provider), `deployment.id` (specific), `wire_format` (protocol). Cost attribution is `tokens × deployment.cost`, computable at span level. The OTel-spec discussion in #195 (`gen_ai.provider.name` semantics) and #168 (exact-match span tests) both get simpler — distinct attributes for distinct concepts instead of one attribute carrying multiple meanings.

## Tags (issue #149)

**Today.** Tags are planned to attach to requests and propagate to OTel + rate limiting. Without Model Deployment and Wire Format, Tag composition is awkward: "tier=premium should rate-limit differently per Provider+Model" requires re-keying the bucket tree.

**With orthogonal dimensions.** Tag is one more first-class dimension alongside Workspace, API Key, Deployment, Wire Format. Bucket key composition is a Cartesian product over dimensions, not a re-keying.

## Per-Route pipelines: not paying for what you don't need

**Today.** Every request runs through `proxy_handler`. A health-check call goes through the same code path as an Opus 4.7 inference — auth check, workspace resolution, allow/deny lists, rate limiting, model extraction, the whole sequence. The workaround is route-specific `if`-branches inside individual functions, which (a) puts product-specific logic inside what should be cross-cutting code and (b) breaks encapsulation: every new "special" Route Type teaches a new function about itself.

**With Stages + Pipelines + Capabilities.** Each Route Type points at the Pipeline it uses. A health-check Route Type points at a trivial Pipeline:

```toml
[pipelines.health_check]
pre_auth = ["allow_internal_only"]
dispatch = ["ping_handler"]
```

`/v1/chat/completions` points at the full inference Pipeline. A new "passthrough" Pipeline (no Wire-Format conversion, no rate limiting, raw upstream credentials) becomes a config entry, not a code branch. The conditional moves from inside every Middleware to one declaration on the Route Type — and the Capability graph guarantees the trimmed Pipeline doesn't accidentally require something it doesn't Provide.

This is also where the "two AuthMiddlewares, three RateLimitMiddlewares" requirement lives: each Pipeline lists Middleware *instances*. An enterprise tenant that needs both legacy API-key auth AND IdP-token auth declares two `AuthMiddleware` instances at the `Auth` Stage; nothing in the Middleware code changes.

## Where the mess in `main` keeps showing up

The same structural gaps surface as friction across the codebase:

- **`SpecialRoute` has 11 variants with identical fields** (issue #203). Every new "Wire Format on this Provider" combination needs a new variant. Adding **Anthropic-on-AWS** (issue #177) literally requires *two* new variants — `AnthropicAwsV1Messages` and `AwsBedrockAnthropicV1Messages` — because Wire Format and (URL + credential) are conflated. With Wire Format and Model Deployment separated, the same change is one Deployment row, not a code change.
- **`workspace_allowlist`, `model_allowlist`, `route_allowlist`, `model_denylist`, `route_denylist`, `region_allowlist`, `region_denylist` all on Provider.** Provider has become a junk drawer of "who/what is allowed here". With Deployment as a first-class entity, ACLs attach to the dimension that's actually being controlled.
- **`proxy_handler` keeps growing.** Workspace resolution, Route Type matching, Model extraction, allow/deny checks, Credential injection, Region reconciliation — all inline. Every new feature touches the same function because no Layer-level seam exists for "behavior keyed on Deployment" or "behavior keyed on Wire Format". This is the merge-conflict hotspot.
- **Rate-limit config has two layouts.** `rules.workspaces.<ws>` and `defaults.workspaces.<ws>` differ in nested shape (the defaults side has an extra `.api_keys` indirection). With Workspace, Deployment, and Wire Format as orthogonal dimensions, the bucket tree flattens — a global-scope rule *is* the default.
- **Issues #144 and #161** (region support) keep colliding with the fact that Region lives implicitly on AWS Credential and is captured by a regex on Route Type — three concepts away from where it belongs (a request dimension filtered against the Deployment's regional availability).

## Summary

The arc, in one line each:

- **Today**, one place (Provider) is overloaded with every concern; the rest of the system gets vague when it can't anchor on Model Deployment, Wire Format, or capability metadata.
- **With the cleaner concepts**, each downstream primitive is a [Policy](#policy) — one umbrella, with a named [Action](#action), reading from named [Information Sources](#information-source):

| Primitive | Action | Information Sources read | Dimensions |
| --- | --- | --- | --- |
| Rate Limit Rule | Throttle | identity, bucket state | Workspace × API Key × Session × Deployment × Wire Format × Tag |
| Cost Budget | Account | identity, estimated cost, budget state | Workspace × API Key × Session × Deployment |
| ACL | Deny | identity, route, deployment candidates | Workspace × API Key × Session × Deployment × Wire Format |
| Fallback (in-Pipeline) | Route | deployment health, budget headroom | Ordered Deployment list (selection happens before Dispatch) |
| Circuit Breaker (trip → Deny next) | Deny | deployment health, breaker state | Deployment, Session, or (identity × Deployment) |
| Wire-Format translation | Mutate | inbound Wire Format, selected Deployment Wire Format | Converter lookup table |
| Capability routing | Route | request capability requirements, Deployment availability | Model capabilities × Deployment serving features |
| Observability tagger | Observe | any | Workspace, API Key, Session, Deployment, Wire Format, Model, Tag |

Delegated effects — Cancel of in-flight Sessions, Quarantine across requests, Notify external systems, Refund accumulated cost — require the Principal/Actor model in [v3](abstractions-v3.md).

The conceptual cleanup isn't aesthetic. Each downstream primitive nanogateway needs to grow into — cost budgets, fallback, bridging, breakers, capability-based routing — gets meaningfully simpler the moment **both** axes are first-class: the four primary domain concepts on the data side, and Information Source / Policy / Action / Middleware / Layer on the behavior side.
