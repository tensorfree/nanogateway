# Properties — what the architecture must support

← [Back to README](README.md) · Concepts: [Auth](auth.md) · [Targets](targets.md) · [Work](work.md) · [Cost & Usage](cost-and-usage.md) · [Behavior](behavior.md) · [Product](product.md) · [What's narrow](whats-narrow.md)

The architectural commitments the new gateway makes — the properties it has to satisfy beyond *"it runs"*. Not feature requirements (those live in [Product](product.md) and [Sequencing](sequencing.md)); these are the *-ilities* and structural shapes the architecture has to admit by design, because they're cripplingly hard to retrofit later.

Each property below names the requirement, how the model meets it, and where in the doc set it's elaborated. Open items are flagged explicitly.

## Customer-facing properties

These are the contracts the platform makes to the customer — what they get *because* of how the architecture is shaped, not as a bolt-on.

### Auditability — every Action traceable to a delegation source

Every Action the gateway takes records *what fired*, *which Policy authorized it*, *which customer-authored policy delegated that Policy to act*, and *when the customer authored it*. Identity carries two chains: **Authorship** (static, bottoms out at a human) + **Delegation** (dynamic, "Actor on behalf of Principal", authority anchored to Principal slot only). No silent decisions. *Elaborated:* [Auth → Identity](auth.md#identity), [Behavior → Action](behavior.md#action).

### Per-surface honesty — name the limits alongside the capabilities

For every surface the customer's AI stack exposes (Direct LLM call, customer-orchestrated agent loop, vendor-managed runtime, vendor event stream, customer-hosted MCP, A2A, vendor-internal MCP/A2A), the platform surfaces four scores: direct observability, indirect observability, direct control flavors, indirect control flavors — and where mechanisms aren't available, *names that explicitly*. No quiet "best-effort" fallbacks. *Elaborated:* [Product → Surfaces](product.md#surfaces--what-we-see-what-we-control), [Indirect landscape](indirect-landscape.md).

### Translation correctness — fidelity gaps as data, not vibes

Cross-Model translation is lossy by construction. The architecture commits to computing the gap set from Model capability matrices and producing a structured fidelity verdict (`proceed` / `proceed-with-degradation` / `reject-and-fall-back`) that's auditable. Day-one structural commitment; matrix breadth grows over time. *Elaborated:* [Targets → Translation](targets.md#translation).

### Observability — bounded-cardinality dimensions as first-class labels

Tenant, Group node, Workspace node, Identity, Model, Provider, Wire Format, Model Deployment all have *bounded* per-dimension cardinality (typical deployments: tens to low-thousands). They work as metric labels, budget dimensions, join keys. Session/Task IDs are unbounded and live in traces only. Cardinality is decided structurally, not by heuristic. *Elaborated:* [Auth → Cardinality](auth.md#diagram-2-identity-relationships), [Targets → Cardinality](targets.md#how-the-concepts-relate).

## Operational properties

How the system behaves once it's running and in production.

### Control plane / Data plane separation

One Control plane drives one *or more* Data plane instances (per Tenant, per region, per agent-API surface). The product surface is the Control plane's API + what it drives, not a single binary's surface. **Phase 3 cannot ship from a collapsed gateway** — the flywheel has no decision-surface to fire routing calls from. *Elaborated:* [Product → The product is mission control](product.md#the-product-is-mission-control-the-gateway-is-one-component).

### Multi-Tenancy isolation

Objects don't cross between Tenants by default. Cross-Tenant interactions go through explicit Identity memberships or delegation, never implicit visibility. The Pipeline is strictly scoped to a single Tenant's context — cross-tenant concerns (global rate limiting, billing rollups) are asynchronous Control plane jobs consuming emitted audit logs, not Middlewares on the hot path. *Elaborated:* [Auth → Tenant](auth.md#tenant), [Behavior → Pipeline](behavior.md#pipeline).

### Multi-Data-plane scale-out

The architecture admits N Data plane instances per Tenant / per region without changing the Control plane's contract. Per-Tenant Pipeline shape is invariant; per-Tenant Middleware *composition* varies. Pipeline shape itself is global. *Elaborated:* [Behavior → Pipeline](behavior.md#pipeline), [Product → Component map](product.md#the-component-map).

### Hot reload — plugin-granular, no restart

Plugins can be added / removed / reconfigured without restarting the Data plane. This composes with [per-call Pipeline composition](#pipeline-composition-per-call-resolved): compositions are *versioned* naturally, in-flight calls snapshot the composition that existed when they entered (at Stages 0–2), and new calls pick up the new composition once a config change is applied. The pattern mirrors database **MVCC** — multiple composition versions coexist briefly, in-flight readers (calls) keep their version through completion, the old version is garbage-collected once refcount hits zero.

**This is genuinely hard** — naming the moving parts explicitly so the implementation doesn't accidentally choose a shape that closes the door on later requirements:

- **Config provider — abstracted, multi-source.** Config is sourced through a pluggable interface, not hardcoded to file / env / network. Multiple providers coexist on a single gateway: a file provider for static infra, a Control-plane API for per-Tenant policy and Plugin enablement, an IdP sync for Group memberships, IaC for Workspace topology and Deployment definitions. Each provider has its own freshness profile (file = strongly consistent; IdP = eventually consistent with sync lag; Control plane = real-time push). The framework consumes a unified config view; provider differences are hidden behind the interface.
- **Event-driven config flow.** Providers emit config-change events; the Pipeline composer + Capability DAG resolver subscribe. Not request-time polling, not periodic re-read — change events drive re-composition. This is what bounds the hot-reload latency: it's the time between a provider emitting and the swap completing, not the polling interval. **The static "no hot reload" case is a degenerate event stream of length 1** — a file provider reads the file at boot and emits exactly one event with the parsed config; no further emissions. There's no special path for static-config gateways; they're the same architecture with a one-element provider. This is what makes the abstraction non-speculative: the boring case fits cleanly, the hot-reload case is *more events on the same stream*.
- **Composition rebuild on change.** A config event triggers re-resolution of the Capability DAG (per [Behavior → Plugin model](behavior.md#plugin-model--capability-dependencies-sketch)) and the per-route Pipeline composition. **Fail-fast at swap time:** if the new config produces an invalid DAG (missing or circular dependencies) or a Plugin fails to load, the swap doesn't happen — the old composition stays in place and the error is surfaced. A bad config change never produces a half-loaded state.
- **In-flight call handling — snapshot semantics.** A call grabs its Pipeline composition *version* at Stage 0–2 and uses that version for the rest of the call. A config change that arrives mid-call doesn't affect the in-flight call; it only affects calls that enter Stages 0–2 *after* the swap. No mid-call composition mutation — that would re-introduce all the "did this Middleware run?" reasoning problems the per-call composition property exists to rule out.
- **Per-Tenant atomicity.** Composition versioning is per-Tenant (or per-cell). A config change scoped to one Tenant doesn't affect other Tenants — their compositions keep running on their previous version. This bounds blast radius of bad changes.
- **Generation tracking + garbage collection.** Old composition versions stay alive until refcount-zero (no in-flight calls reference them), then released. The framework owns this — Middlewares and Plugins don't.
- **Drain on Plugin removal.** Removing a Plugin (vs. reconfiguring one) requires that all in-flight calls using it complete first. The framework holds the old composition version until drain completes, then releases the Plugin's resources.

Each commitment above is a structural choice that the implementation has to admit from day one. Adding any of them later means re-architecting the config plane *and* the call lifecycle simultaneously — strictly worse than getting the shape right up front. *Elaborated:* [Behavior → Plugin model](behavior.md#plugin-model--capability-dependencies-sketch). **Open** for specific mechanism (which provider library, which event bus shape, exact refcount discipline) — the *interface* is committed.

### Pipeline composition per-call resolved

The Middleware chain for a given call is **resolved** from `(route + Tenant + Workspace + Identity + traffic shape)` at Stages 0–2; once resolved, only the Middlewares that apply are in the chain. No Middleware checks *"does this apply to me?"* in its own body. The anti-pattern this rules out: a universal chain where every Middleware runs and short-circuits when irrelevant — brittle, coupled, untestable. *Elaborated:* [Behavior → Pipeline composition is per-call resolved](behavior.md#pipeline-composition-is-per-call-resolved-not-universal).

### Limited blast radius — failure containment

A failure in any one Middleware, Plugin, or Deployment must not cascade. Specifically: observability Middleware throwing is logged but doesn't halt the call; action Middleware throwing halts only the current call; per-Deployment circuit breakers contain Provider failures; Plugin-load failures fail the gateway at boot rather than booting in a half-working state. *Elaborated:* [Behavior → How the two governance surfaces attach](behavior.md#how-the-two-governance-surfaces-attach), [Behavior → Plugin model](behavior.md#plugin-model--capability-dependencies-sketch).

### Determinism

At gateway start, Plugin dependency resolution is a topological sort over the Capability DAG. Missing or circular dependencies fail-fast at boot. Middleware ordering is strictly determined by the integer position (the Stage axis), then the Capability DAG (a consumer never precedes its provider); a same-position pair with no edge between them falls back to the Middleware **name** (lexicographic) — a stable order, not contractual. Same configuration → same Pipeline composition, every time. *Elaborated:* [Behavior → Plugin model](behavior.md#plugin-model--capability-dependencies-sketch).

### Performance — Rust, throughput with safety

Hot path written in Rust. Memory-safety + throughput together — not "fast but unsafe" (C/C++) or "safe but slow" (most managed runtimes). Observability is non-blocking by structural rule (observability Middlewares cannot stop the call from advancing). *Elaborated:* [Product → Bar 1](product.md#three-bars-to-clear).

## Engineering properties

How the system behaves under change — by whose hands, over time.

### Pluggability — new features ship as new Plugins

A new capability is a new Plugin that declares its Middlewares (at Stages) and its Capabilities (provided + required). The framework resolves dependencies; the core doesn't change. *No feature should ever require editing the core to register itself.* This is the structural answer to the god-crate problem documented in [What's narrow](whats-narrow.md). *Elaborated:* [Behavior → Plugin + Capability](behavior.md#plugin--capability).

### Change locality — small feature change → small code change

A bounded version of the **change amplification anti-pattern** (Ousterhout, *A Philosophy of Software Design*: *"a seemingly simple change requires modifications in many different places"*). The Lipschitz framing: `‖Δcode‖ ≤ L · ‖Δfeature‖` for a small `L`. Concretely the architecture has to admit:

- *Adding a new auth scheme* → a new auth Plugin; no edits to routing, rate-limit, audit Middlewares.
- *Adding a new Wire Format* → a new entry in the Wire Format Registry + a Converter Middleware; nothing else.
- *Adding a new Provider* → a new Provider definition + a `dispatch-to-<provider>` Middleware; routing Policies don't need to know it exists.
- *Tightening a Workspace required-ness rule* → a config change, never a code change.
- *Adding a new compliance regime* → a new cross-flavor Policy + a Workspace tree node; no Middleware additions.

When a feature change ripples across more than 1–2 Plugins and a config change, that's evidence the boundaries are wrong; treat it as an architectural smell, not a normal day.

### Feature orthogonality — independent features, independent code changes

The directional companion to change locality. Locality says small features → small code changes (magnitude). Orthogonality says **independent features → independent code changes** (direction). Two features that don't interact in the customer's experience should not produce intersecting diffs.

Concretely:

- A team adding rate-limiting and a team adding a new Wire Format ship in different Plugins and never touch the same files.
- Adding a new Compliance regime (Auth domain) does not require changes in Targets, Work, or Cost & Usage.
- Tightening a fidelity stance (Targets) doesn't ripple into auth Middlewares.
- Toggling a Workspace from optional to required is a config change in one tree; no other tree's behavior changes.

When two "independent" features *do* end up touching the same code, that's evidence the domain boundaries are wrong — the features were coupled through a shared seam that shouldn't exist. The five concept domains ([Auth](auth.md), [Targets](targets.md), [Work](work.md), [Cost & Usage](cost-and-usage.md), [Behavior](behavior.md)) are the structural answer: orthogonal in concept space → orthogonal in code space. The Plugins + Capabilities mechanism is how that orthogonality is preserved when multiple teams ship in parallel.

Together with [change locality](#change-locality--small-feature-change--small-code-change), this is the closest the architecture gets to *isometric* mapping from feature space to code space: small feature changes are small code changes, and independent feature changes are independent code changes. Magnitude and direction both preserved.

### Additivity — extend, don't modify

A new feature is **added** as a new Plugin, a new Policy, a new Middleware, a new Capability — never as a modification to existing ones. The **Open/Closed Principle** (Meyer): *open for extension, closed for modification.* Concretely:

- New auth scheme → a new auth Plugin added alongside the existing ones; the existing `auth-resolve` Middleware is not edited.
- New Provider → a new Provider definition added + a new `dispatch-to-<provider>` Middleware; existing routing Middlewares aren't touched.
- New compliance regime → a new Workspace tree (or new node) + a new Policy; existing Policies aren't rewritten.
- New routing strategy → a new routing Policy registered at the routing Stage; existing routing Policies stay.

Modifications are reserved for *correcting* an existing concept (a bug, a tightened invariant), never for extending it. The architectural value: every modification is a chance to break a customer; every addition isn't. Additive change keeps the *audit replay-ability* property (old behaviors persist alongside new ones — old audit records reference old Plugins, which still exist) and keeps the *blast radius small* (a new Plugin that's broken affects only callers who opted in to it).

This composes with [change locality](#change-locality--small-feature-change--small-code-change): bounded `L` means small features map to small code change; additivity means that small code change is *new code added*, not *existing code mutated*. Together they're the structural answer to *"why won't this codebase rot"* — features compose without entanglement, and the surface area that can break under change stays the size of the new code, not the size of the whole.

The property only holds if the core has somewhere for a feature to attach *without* growing, and a way to catch a feature that grows it anyway. So the framework's closed enums (the `ContextUpdate`/`Action`/`Surface` shapes) are pinned by exhaustive matches — **adding a variant is a compile error** — and the seams a feature is *meant* to use are deliberately open instead: a new lifecycle position is an integer on the **Stage axis** (not a new enum variant), new context state rides `ContextUpdate::Extension` carrying the plugin's own typed value, and a new ordering dependency is a named Capability string. Adding a feature picks a Stage and contributes an Extension; it never edits the core's shape — and the build refuses to let it. *Demonstrated:* the spike's `core_is_frozen` guards (encapsulation grep + `frozen_enums`).

### Development scaling / parallelization

Multiple teams ship Plugins without merge-conflicting on the same files. The plugin model is the structural answer: a Plugin is a unit of independent delivery. The thing every team merge-conflicts on today (the "god crate" — the core routing and initialization in the current implementation) goes away. *Elaborated:* [What's narrow](whats-narrow.md), [Behavior → Plugin + Capability](behavior.md#plugin--capability).

### Modularity + Flexibility

The four data domains (Auth, Targets, Work, Cost & Usage) and the Behavior runtime are independent — each one can evolve (concepts added, attributes refined, default policies introduced) without the others tracking the change. Within Behavior, Plugins are independent units; the Pipeline shape is the only thing they all share. Flexibility means: per-Tenant Middleware composition varies, per-Tenant Plugin enablement varies, per-region Data planes vary — without changing the contract.

### Testability — `fn(State) → Action`

A Middleware is a function of typed Information Sources to Actions. No global state to mock; test harnesses pass in mocked Sources and assert on returned Actions. The data-side commitment that Sources are *pure data* with no side effects is what makes this work. *Elaborated:* [Behavior → Information Source](behavior.md#information-source), [Behavior → Middleware](behavior.md#middleware).

### Simulation — scenarios are tests, tests are scenarios

A **scenario** is a fixture call — synthetic Identity chain, current Tenant, Workspace memberships, requested Model, Wire Format, etc. — paired with an expected outcome (decision, audit envelope, Action tree). The unification this property commits to: **a scenario *is* a test, a test *is* a scenario** — one machinery, one fixture shape; just different authors.

- **The gateway team writes scenarios** to test the gateway during development and on every PR. *"When a contractor on `bigcorp-eu` requests `gpt-5` from `dev`, the chain must reach `claude-haiku@bedrock-eu` because of the fallback Policy."* This is how we know the gateway works.
- **Customers write scenarios** alongside their Policies, versioned with their config, **re-run automatically on every config change** they push. *"When my clinician in `phi` Compliance requests Claude Code, dispatch must go to a HIPAA-eligible Deployment and audit must route to the compliance SIEM."* This is how *they* know their config does what they intended. Failing scenarios block the config from being applied (or surface as warnings, per the customer's strictness setting).
- **Same artifact shape, the same machinery (the gateway run with a recording executor).** A scenario the gateway team wrote and one a customer wrote are indistinguishable at the framework level. Customer reports become directly executable; the gateway team's regression suite and the customer's CI-for-config are literally the same thing exposed to different audiences.

This is high-leverage architecturally: we don't build "customer policy sandbox" as a separate product from "gateway test framework." One machinery serves both, and every improvement to the testing machinery benefits both audiences. The customer gets *"my 47 scenarios still pass after this change"*; the gateway team gets *"every PR runs every customer-authored scenario in CI before merge"* (anonymized / opt-in, but the loop is closed).

The architecture makes this nearly free because of the `fn(State) → Action` shape. Scenarios drive the gateway in **record mode** (the `decide` path) — same code paths, but Actions are *inspected* instead of executed (no real downstream call, no real audit write, no real Imperative side effects). The recording executor produces what a real call would: resolved Pipeline composition, audit envelope, full Action tree (Reactive + would-be Imperative), to be diffed against the scenario's expected outcome.

**The structural commitment that has to be made up-front: Action *production* is separate from Action *execution*.** Middlewares produce Actions as values; an **Executor** interprets them (writes the audit record, calls the downstream, persists the Session, cancels a vendor session). The recording executor is just an Executor that records instead of executing. Conflating production with execution — a Middleware that writes its own audit record inside its body — closes the door on this unification forever. Action-as-value is structural, not an implementation choice.

Two further uses fall out for free from the same machinery:

- **Operators** validating config changes pre-deploy: run the customer's scenario suite against the new config before hot-reloading.
- **Audit replay.** Given the audit envelope of a past call, reconstruct the Sources and re-run the Pipeline in record mode to verify the recorded decision.

All four uses — gateway tests, customer scenarios, pre-deploy validation, audit replay — are the same shape: *"given these Sources and this composition, what Actions should the gateway have produced?"*

## Migration properties

These aren't runtime properties — they're properties of *how the architecture is delivered* from the current implementation to the new one. The current codebase ([whats-narrow.md](whats-narrow.md)) has a god crate, a config-centric model, no Plugin mechanism, and no domain types for the concepts in this doc set. Getting from here to there without breaking the running gateway is its own architectural concern.

### Domain model as source of truth — not configuration

The concepts in the doc set ([Identity](auth.md#identity), [Tenant](auth.md#tenant), [Workspace](auth.md#workspace), [Data Boundary](auth.md#data-boundary), [Model](targets.md#model), [Provider](targets.md#provider), [Wire Format](targets.md#wire-format), [Model Deployment](targets.md#model-deployment), [Task](work.md), [Session](work.md), [Action](behavior.md#action), [Policy](behavior.md#policy), …) are the **domain model** in the DDD sense — they're the runtime *source of truth* for what exists in the gateway's world. The architecture commits to expressing them as first-class types.

Configuration is one *adapter* that populates the domain at boot — alongside other adapters: IdP sync (populates Identities + Groups), vendor attestation (populates cross-Tenant Identities), runtime auth (resolves per-call Identity chain), IaC (populates Workspace trees and Deployments). Configuration is a serialization format for *some* of the domain, not the model of it.

**The current anti-pattern.** `nanogateway-config::auth`, `nanogateway-config::routing`, `nanogateway-config::route` are treated as the modeled types — the rest of the gateway consumes those. There's no `Identity`, no `Tenant`, no `Workspace`, no `Model`, no `Deployment` as a Rust type. This is the DDD **anemic domain model** combined with **config-as-domain**: business logic lives in services that read configuration shapes, instead of on domain entities that hold their own invariants. The cost is that domain concepts are inexpressible — there's nowhere for *"every non-human Identity has an authorship chain"* or *"a Deployment is the named (Model, Provider, Wire Format) triple"* to live as code; they exist only as customs in how config is read.

**The fix is structural, not cosmetic.** Promoting `nanogateway-config::AuthConfig` to `domain::Identity` isn't a rename — it's introducing a layer that didn't exist, with its own invariants, its own tests, and the *config* crate becoming one adapter that constructs it. The doc set is the [**ubiquitous language**](https://martinfowler.com/bliki/UbiquitousLanguage.html) (Evans, DDD); the type system has to speak it.

### Cleanroom core, port behind it — *not* Ship of Theseus

The anti-pattern to avoid: replacing pieces of the existing core in-place, PR by PR. Each PR makes the codebase neither fully old nor fully new; every step has to interoperate with both shapes; the migration drags on for quarters; test coverage drifts because tests are simultaneously asserting the old contract and the new one. This is the "Ship of Theseus" refactor — when you finally finish, you don't know whether it's still the same gateway.

**The strategy:** build the new core *cleanroom* — a new crate (`nanogateway-core` or similar) where the domain types live, the Pipeline runs Middlewares with declared Information Sources, and the Plugin + Capability mechanism is the only way to add behavior. The existing implementation's logic (auth resolution, rate limiting, routing, dispatch, Wire Format parsing) gets *ported* into the new core as Middlewares, one at a time, *behind* the new boundary. While porting is in progress, the old code still runs the gateway — the new core is built and tested independently until enough is ported that it can take over.

The key discipline: **the new core is never in a half-state inside the running gateway.** It either runs everything or runs nothing. Old code still serves traffic until the new core is ready to fully replace it; the cutover is a single step (per traffic shape, per Tenant cell) rather than an erosion.

#### Trade-off — in-place refactor vs. cleanroom rebuild

Both strategies have real costs; the choice isn't obvious in general. Honestly:

**In-place / Ship of Theseus.**

*Pros:* ships continuously — every PR delivers value to the running gateway; no big-bang cutover risk; existing tests stay valid throughout; smaller, easier-to-review diffs; can pause / resume the migration freely; forces real interop with existing constraints, which prevents the new design from drifting into theory; each PR is reversible.

*Cons:* the codebase is **hybrid for the entire duration** — neither old nor new — and every PR carries the cognitive load of both shapes plus the adapter code between them; **domain types end up shaped by the existing code's seams** rather than by the doc set's concepts (the most expensive cost — the whole point of the rebuild is the domain model, and in-place migration compromises it); test coverage becomes ambiguous (is this test asserting the old contract or the new?); compat shims accumulate and rarely get removed; migrations drag on for quarters and often stop mid-way because "the remaining pieces work fine"; [change locality](#change-locality--small-feature-change--small-code-change) and [orthogonality](#feature-orthogonality--independent-features-independent-code-changes) are hard to enforce when you can't reset module boundaries.

**On the side / cleanroom rebuild.**

*Pros:* the new core can be designed cleanly to match the doc set — no inherited seams; **bounded contexts get clean boundaries from day one**; domain types are uncompromised; the new code is aggressively testable in isolation; cutover is a single moment per traffic shape with a clear before/after; the old code gets deleted in one PR after cutover; different teams can build different bounded contexts in parallel; shadow-mode validation against real traffic is available before cutover.

*Cons:* higher upfront investment with no customer-visible delivery for the duration; the **second-system effect** (Brooks) — rebuild teams freed from constraints tend to overdesign; cutover concentrates risk into one moment; **two codebases** to maintain in parallel for the duration (the old one still needs bug fixes); easy to underestimate scope — "just rewrite the core" expands into auth + routing + dispatch + observability + audit; stakeholder pressure when leadership sees no externally visible progress for months; if momentum stalls, you're left with two half-finished implementations.

**Why cleanroom is the right call here.** The deciding factor is that the *domain model itself* is the asset — not specific Middlewares, not specific config shapes. The doc set establishes the ubiquitous language; the architecture's value comes from having it in code with clean bounded contexts; that *cannot* be done by in-place migration because the existing code's seams are exactly the thing we're trying to escape. The current implementation's friction ([whats-narrow.md](whats-narrow.md)) is structural — god crate, monolithic core, no Plugin mechanism — and in-place refactor would have to fight those seams every PR. The cost of cleanroom (upfront investment + second-system risk + cutover risk) is real but bounded; the cost of in-place migration is unbounded because *the destination becomes negotiable as you go.*

The mitigation strategy for cleanroom's cons is part of the architecture's commitment: ship the core incrementally *behind a stable boundary* (so it's testable end-to-end before cutover), keep the doc set as the contract (so the rebuild team is constrained by the same language the strategy speaks), cut over per-traffic-shape rather than all-at-once (so risk is amortized), and run the new core in shadow mode against production traffic before any cutover (so behavior parity is verified empirically, not assumed).

### Test continuity through the rebuild

The gateway's external behavior — wire shapes accepted, responses produced, observable side effects — does not change during the migration. The existing integration tests are the contract that survives unchanged; they verify the *old* core today and the *new* core after cutover, asserting the same external behavior either way. Unit tests of the new core's Middlewares are *new* tests that ship with the new code, not modifications of existing tests.

**No flag day.** No moment where test coverage drops because old tests have been deleted but new ones don't exist yet. The new core ships when the integration suite passes against it; the old core is deleted when the new core has been in production long enough that retiring the alternative is safe.

### Concept-introducing first PR

The migration sequence starts with a single, narrow PR: **introduce all the domain types** from this doc set as Rust types in `nanogateway-core::domain` (or equivalent) with no behavior change. Just the types and their relationships:

- `Tenant`, `Identity`, `Group`, `DataBoundary`, `Workspace` (with reserved kinds)
- `Model`, `Provider`, `WireFormat`, `WireFormatKind`, `ModelDeployment`, `CapabilityMatrix`
- `Task`, `Session`
- `Tag`, `CostCategory`
- `InformationSource`, `Policy`, `Action`, `Middleware`, `Stage`, `Pipeline`, `Plugin`, `Capability`
- `AuthorshipChain`, `DelegationChain`, `Spawn`, `Stewardship`

The PR is large in line count, near-zero in behavior change: the existing gateway still runs through the existing code; the new types compile, have basic constructor / accessor tests, and nothing else. **Reviewable as a vocabulary commit, not a logic commit.** Subsequent PRs migrate one Plugin at a time onto the new types, behind the cleanroom boundary.

This PR is the inflection: before it, the codebase has no domain model; after it, the ubiquitous language exists in code. Every subsequent PR can reference these types instead of inventing local shapes.

### Bounded contexts match the doc structure

Each of the five concept domains ([Auth](auth.md), [Targets](targets.md), [Work](work.md), [Cost & Usage](cost-and-usage.md), [Behavior](behavior.md)) is a **bounded context** (DDD): its own ubiquitous language, its own invariants, minimal cross-context coupling. The Rust module / crate boundaries should reflect this — `nanogateway-core::auth`, `::targets`, `::work`, `::cost`, `::behavior` — with cross-context references explicit and few. Cross-cutting Information Sources (Identity passed into a routing Middleware) are the *known* inter-context flow and live at the Pipeline level.

This is the *structural* answer to the change-locality + orthogonality properties above. Two features in different bounded contexts shouldn't share types — that's how orthogonality is preserved at the module-graph level.

## The thesis

These properties aren't a wishlist — they're the *structural commitments the architecture has to admit by design*, because each one is cripplingly expensive to retrofit. Auditability tacked on later means audit gaps no replay can close. Hot reload tacked on later means restart-driven outages forever. Change locality + orthogonality + additivity tacked on later don't happen — the codebase has the shape it has, and refactoring back out of god-crate gravity is a re-architecture, not a cleanup. The structural choices in [Auth](auth.md), [Targets](targets.md), [Work](work.md), [Cost & Usage](cost-and-usage.md), and [Behavior](behavior.md) are what *make* these properties achievable; this doc is the consolidated checklist they collectively satisfy.

The math view: change locality + feature orthogonality + additivity together describe a near-isometric mapping from feature space to code space. Small change → small diff. Independent features → independent diffs. New feature → new code, not mutated code. When all three hold, the codebase compounds value with engineering hours rather than accumulating debt with them.

Where a property is *open*, it's flagged. Open here means "the concept-level commitment is settled, the mechanism is not" — not "we don't know if we'll do this." Implementation behind a settled interface; never the other way around.
