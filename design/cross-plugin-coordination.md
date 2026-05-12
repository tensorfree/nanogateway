# Cross-Plugin Coordination — Use Cases and Required Primitives

## Status: Proposal, needs review — May 2026

**This document is a proposal.** It enumerates the cross-plugin use cases from the v2 plan, identifies what data must flow between plugins to deliver each one, and proposes the framework primitives needed to support those flows cleanly. The current demo branch on `feat/plugin-seam-ratelimit` supports a subset; the gaps are named explicitly.

The point: a plugin system is only valuable if cross-plugin coordination is clean. If plugins can't share state, observe each other's decisions, and run in correct order without each one inventing its own conventions, the seam is a fiction. This doc tries to pressure-test the design against real use cases.

### Methodological note

This document is the **"Three Examples"** exercise from Don Roberts and Ralph Johnson's *Evolving Frameworks: A Pattern Language for Developing Object-Oriented Frameworks* (PLoP 1996), the canonical pattern paper on framework design. The 15 use cases below are the cross-plugin scenarios the trait needs to support; they're the design input that the plugin-trait proposal is being pressure-tested against, not a downstream consequence of it. The framework-design context — why this exercise is the right thing to do at this stage, and how it relates to the broader literature (Brooks 1975, GoF 1994, Roberts-Johnson 1996) — lives in `why-plugin-seam.md` Appendix A.

In short: this doc is the part of the design process the literature has spent 30+ years arguing needs to happen *before* a framework's trait surface is locked.

---

## 1. Why this matters

The plugin trait + factory + chain shape is the *delivery mechanism*. What plugins actually do is the *value*, and most non-trivial behavior involves more than one plugin coordinating. Three categories:

1. **Same-request coordination** — plugin A in PostAuth produces data that plugin B (later in the chain or in `OnResponseEnd`) consumes.
2. **Cross-request coordination** — plugin A accumulates state across requests; plugin B (or A itself, later) reads the accumulated state to enforce or report.
3. **Cross-request × cross-plugin coordination** — plugin A in one request writes a value; plugin B in a different request reads it.

If the primitives don't support (1), (2), (3) cleanly, plugins will reinvent ad-hoc IPC and the architecture rots into something worse than hardcoded middleware. The set of primitives below is what the design needs to land.

---

## 2. Catalog of cross-plugin use cases

Drawn from `tensorzero-v2-plan.md §4.2` plus operator-level scenarios that surface during design discussion.

### 2.1 Session-scoped enforcement (J1, J2, C6, E8, B12, J3, J4)

> "An agent identified by a session can't run for more than X minutes or more than X dollars total."

**Plugins involved:**
- `session-identify` — reads `ctx.request` (header, JWT claim, framework convention), publishes `session_id` and `session_started_at`.
- `pricing` — observes `OnResponseEnd`, computes per-request cost, writes to `StateBackend` keyed by session.
- `session-budget` — on `PostAuth`: reads session start time + accumulated cost from `StateBackend`, compares to limits, returns `Decision::Respond` (HTTP 402-equivalent) if exceeded.
- `session-policy` — on `PostAuth`: reads session_id + a per-session policy table, denies tool calls outside the allowlist (E8).
- `session-trace` — on `OnResponseEnd`: aggregates spans into the session_id's trace bucket (J4).

**Data flow:**
- `session-identify` → publishes `session_id`, `session_started_at` (same-request consumption by every other plugin).
- `pricing` → writes `spend:session:{id}:total` to StateBackend (cross-request accumulation).
- `session-budget` → reads StateBackend, enforces.
- `session-trace` → reads `session_id` from ctx, appends to its trace store.

**Required primitives:** (a) typed per-request value publish/consume, (b) StateBackend with arbitrary keys, (c) ordering — `session-identify` must run before `pricing`/`session-budget`.

### 2.2 Tag-scoped budgets (M5, C7, C2)

> "A given service blocks after $X spend in the last hour."

**Plugins involved:**
- `tag-inheritance` (M8) — reads identity, looks up the virtual key's bound tags, applies to `ctx.tags`.
- `tag-required` (M3) — verifies required tag keys are present after inheritance; rejects if missing.
- `pricing` — writes cost to a per-tag StateBackend key.
- `tag-budget` — reads per-tag spend on `PostAuth`, enforces.

**Data flow:**
- `tag-inheritance` → mutates `ctx.tags`.
- `tag-required` → reads `ctx.tags`, rejects on missing.
- `pricing` → writes `spend:tag:{key}:{value}:hour:{epoch_hour}` to StateBackend.
- `tag-budget` → reads same StateBackend key, enforces.

**Required primitives:** (a) ordering — inheritance before required-check before all downstream plugins that read tags; (b) tag mutability in `ctx.tags`; (c) StateBackend.

### 2.3 Auto-downgrade based on accumulated spend (C5, B15)

> "Switch from Opus to Sonnet if today's workspace spend exceeds $X."

**Plugins involved:**
- `pricing` — writes daily spend to StateBackend keyed by workspace + day.
- `auto-downgrade` — on `PostAuth`: reads accumulated spend, if over threshold, *mutates the request body* to swap `model: claude-opus-4-7` → `claude-sonnet-4-6`. Also writes `tags.model_substituted = true`.
- `honest-fallback` (B15) — on `OnResponseEnd`: reads `tags.model_substituted`, annotates response metadata so the client sees the substitution.

**Data flow:**
- `auto-downgrade` → mutates `ctx.request.body` (and `ctx.tags`).
- `pricing` → reads the *mutated* `ctx.request.body` to look up the right pricing entry.
- `honest-fallback` → reads `ctx.tags` to know substitution happened.

**Required primitives:** (a) request body mutation in same request; (b) typed cross-plugin tag (the substitution marker is more than a string); (c) ordering — `auto-downgrade` before `pricing`.

### 2.4 Request body shaping (request size cap, prompt redaction, system-prompt injection)

> "Truncate the prompt to N tokens if it exceeds the model's window. Inject the customer's system prompt header. Redact PII from `messages[*].content`."

**Plugins involved:**
- `pii-redact` (E1, D5) — on `PostAuth`: parses request body, redacts known patterns, mutates body, writes `tags.pii_redacted = ["ssn", "email"]`.
- `system-prompt-inject` (D3) — on `PostAuth`: prepends a customer-policy system message to `messages`.
- `body-cap` — on `PostAuth`: counts tokens, truncates or rejects if over.
- `pricing` — observes final body for token counting.
- `audit` (G2) — logs the redacted (not original) body.

**Data flow:**
- All three mutators write to `ctx.request.body`.
- Pricing and audit read the final mutated body.
- Order matters: redaction → inject → cap → pricing → audit.

**Required primitives:** (a) ordered request mutation; (b) ability to mark "this byte range was redacted" (typed cross-plugin info — string-keyed tag map insufficient); (c) audit must see the post-mutation body, not the pre-mutation original.

### 2.5 Streaming-aware guardrails terminating mid-stream (E4)

> "If the model's streaming response contains a jailbreak attempt, cut the stream and replace with a refusal."

**Plugins involved:**
- `pre-guardrail` (E1) — flags the request as `tags.guard_strict = true` based on prompt content.
- `streaming-guardrail` (E4) — on `OnResponseChunk`: reads `tags.guard_strict`, applies stricter scanning, can terminate stream and substitute response.
- `audit` — on `OnResponseEnd`: logs the truncated response and the violation reason.

**Data flow:**
- `pre-guardrail` → writes `tags.guard_strict`, `tags.guard_reason`.
- `streaming-guardrail` → reads tags, inspects chunks, optionally terminates.
- `audit` → reads tags + truncation marker.

**Required primitives:** (a) streaming observation (already in demo); (b) ability for a streaming plugin to *terminate* the stream (currently only `OnResponseChunk` is observe-only).

### 2.6 Cache as a short-circuit, with downstream observability (F1, F4)

> "Cache hit short-circuits the upstream call. Observability and audit still need to know the request happened, what was returned, and that it was a hit."

**Plugins involved:**
- `cache` — on `PostAuth`: looks up cache key, on hit returns `Decision::Respond` with cached body and writes `tags.cache_hit = true`.
- `pricing` — should NOT charge for cache hits.
- `audit`, `telemetry` — should record the request even though it short-circuited.

**Data flow:**
- `cache` short-circuits with `Decision::Respond`.
- All plugins registered for `OnResponseEnd` should still run with the synthesized response.

**Required primitives:** (a) `OnResponseEnd` must fire even on short-circuit (today: it does, in the demo's chain middleware, because the chain still produces a final response). Worth confirming explicitly in the spec.

### 2.7 Circuit-breaking with provider fallback (B7, B10, B15)

> "If Anthropic's API has had >50% error rate in the last 60 seconds, route to Bedrock for the next 30 seconds. Mark fallback in response metadata."

**Plugins involved:**
- `circuit-breaker` — on `PostAuth`: reads recent error counters from StateBackend, marks `tags.preferred_provider = "bedrock"` if circuit open.
- `provider-fallback` — on `OnError` (a phase that doesn't exist yet) or via retry loop: re-issues against fallback provider.
- `pricing` — uses the *actual* provider used, not the one originally requested.
- `honest-fallback` — annotates response metadata.

**Data flow:**
- `circuit-breaker` writes to StateBackend per-request (errors observed) and reads per-request (current open/closed state).
- Provider fallback needs an `OnError` or retry mechanism.

**Required primitives:** (a) StateBackend (have); (b) `OnError` phase or a retry hook (don't have); (c) provider-actual-used tracking (currently implicit in the upstream call; would need to surface via tags).

### 2.8 Anomaly detection feeding rate-limit (C12)

> "If a user's spend spikes 10× their baseline in a 1-hour window, throttle them automatically."

**Plugins involved:**
- `pricing` — writes per-user spend rate to StateBackend.
- `anomaly-detector` — runs periodically (background task within a plugin), reads StateBackend, computes baselines, writes `anomaly:user:{id} = true` to StateBackend.
- `rate-limit` — reads `anomaly:user:{id}` and applies a tighter limit.

**Data flow:**
- All coordination via StateBackend; no same-request data sharing.

**Required primitives:** (a) StateBackend; (b) ability for a plugin to spawn background tasks (today: implicit via `tokio::spawn` inside the plugin; framework doesn't formalize it).

### 2.9 Cross-plugin audit completeness (G2, G8, G9, K1)

> "Every request — accepted, rejected, cached, or errored — must produce one audit log entry with the full request, redacted body, identity, decision, latency, and cost."

**Plugins involved:**
- `audit` — must run on every request regardless of how it resolved.
- All other plugins — contribute fields to the audit record via `ctx.tags` or a typed audit-record builder.

**Data flow:**
- Every plugin that makes a decision writes a typed entry to a shared "audit fields" structure.
- `audit` reads at the very end and emits one structured record.

**Required primitives:** (a) "always run regardless of short-circuit" hook (currently `OnResponseEnd` covers this in the demo's chain); (b) typed cross-plugin record building (today: stringly-typed `ctx.tags`).

### 2.10 Hierarchical budget rollup (C2)

> "Org budget = sum of workspace budgets = sum of team budgets = sum of user budgets. A request exceeding any level is blocked."

**Plugins involved:**
- `pricing` — writes per-request cost to multiple StateBackend keys: by user, by team, by workspace, by org.
- `budget-enforce` — on `PostAuth`: reads spend at all four levels, compares each to its limit, rejects if any level over.

**Data flow:**
- All via StateBackend.

**Required primitives:** (a) StateBackend; (b) atomic multi-key increment would be nice (today: 4 separate `incr_by` calls, not atomic — counter drift is bounded but real).

### 2.11 Data-residency routing (K2, M11)

> "Requests tagged `data_residency=eu` must route to providers in eu-west-1; never to us-east-1 or asia."

**Plugins involved:**
- `tag-inheritance` — populates `tags.data_residency` from virtual-key.
- `routing-constraint` — on `PostAuth`: reads `tags.data_residency`, restricts the candidate-provider set.
- `provider-fallback` — when picking a fallback, respects the same constraint.

**Data flow:**
- Same-request via `ctx.tags`.

**Required primitives:** (a) tag mutability + ordering; (b) typed routing decision shared with downstream plugins (today: implicit; the routing plugin picks the upstream; other plugins infer from the actual upstream call).

### 2.12 JWT-claim → virtual-key mapping (A12)

> "Authenticated developer's JWT claim `developer_id` maps to their per-developer virtual key. Rate limits, budgets, attribution all use that key."

**Plugins involved:**
- `bearer-auth` — validates JWT, extracts claims.
- `jwt-to-key` — reads claims, looks up the virtual-key, replaces `ctx.identity` with the mapped key's identity.
- All downstream plugins (`rate-limit`, `pricing`, `budget`) — see the mapped identity, not the JWT subject.

**Data flow:**
- Identity mutation between auth plugins.

**Required primitives:** (a) ordered chain — JWT validation before mapping before everything else; (b) identity mutability (`ctx.identity` is already `&mut` in the demo).

### 2.13 Tag-coverage observability (M9)

> "What percentage of spend is attributed to a `cost_center` tag? Alert if it drops below 95%."

**Plugins involved:**
- `pricing` — writes `cost` to StateBackend keyed by tag-keys-present.
- `tag-coverage-export` — periodic background job, aggregates from StateBackend.

**Data flow:**
- Pricing writes per-request which tags were present.
- Coverage aggregator reads.

**Required primitives:** (a) StateBackend (have); (b) structured key-naming convention (worth standardizing).

### 2.14 Stream-aware cache reconstruction (F3)

> "Cache stores streaming SSE responses; on hit, replay as SSE with original chunk timings."

**Plugins involved:**
- `cache-write` — on `OnResponseChunk` + `OnResponseEnd`: tees stream chunks, persists as a sequence to BlobStore.
- `cache-read` — on `PostAuth`: looks up key, returns `Decision::Respond` with a `ResponseBody::Stream` reconstructed from the stored chunks.

**Data flow:**
- Same shape as VCR. The framework already supports it.

**Required primitives:** Already covered by `Phase::OnResponseChunk` + `BlobStore` + `ResponseBody::Stream`. Done.

### 2.15 Tool-call governance (E8, J3)

> "This session can call tool A and tool B but not tool C. Enforce mid-stream when the model emits a `tool_use` block."

**Plugins involved:**
- `session-policy` — reads `session_id` + a per-session policy table.
- `streaming-tool-guard` — on `OnResponseChunk`: parses SSE for `tool_use` blocks, checks against policy, terminates stream + substitutes refusal if disallowed.

**Data flow:**
- Same-request via tags or typed cross-plugin state.
- Streaming termination required.

**Required primitives:** (a) typed cross-plugin policy; (b) streaming termination (gap noted in §2.5).

---

## 2b. How addressing actually works — concrete mechanics

Before the patterns section, it's worth showing what the data flow looks like in code, because the abstract description ("plugin A publishes, plugin B consumes") is less informative than the actual addressing mechanics.

Three mechanisms in the framework today, each at a different scope:

### Mechanism 1: Same-request, string-keyed — `ctx.tags`

Stringly-typed map. Plugin A writes by key; plugin B reads by the same key. Closest analog: Go's `context.WithValue` / `ctx.Value`, but with string keys instead of typed.

```rust
// Plugin A (pricing) writes:
ctx.tags.insert("cost.usd".to_owned(), cost.to_string());

// Plugin B (budget) reads:
let Some(cost) = ctx.tags.get("cost.usd").and_then(|s| s.parse::<f64>().ok())
else { return };
```

Pros: simple, OTel-attribution-compatible, FOCUS-spec aligned, easy to read in logs.
Cons: stringly-typed; parsing on every read; typos in key names = silent data loss.

### Mechanism 2: Same-request, type-keyed — proposed `ctx.shared`

The Rust idiomatic equivalent of Go's `ctx.Value` for typed data. `http::Extensions` is the underlying type — same shape tower / axum use for "request-scoped typed data."

```rust
// Plugin A (pricing) publishes a typed struct:
#[derive(Clone, Debug)]
pub struct CostInfo {
    pub usd: f64,
    pub model: String,
    pub tokens_in: u32,
    pub tokens_out: u32,
}
ctx.shared.insert(CostInfo { usd: 0.042, model: "claude-opus-4-7".into(), ... });

// Plugin B (budget) pulls by type — no string keys, no parsing:
let Some(cost) = ctx.shared.get::<CostInfo>() else { return };
self.add_to_spend(&ctx.identity.workspace, cost.usd).await;
```

For Go programmers: this is the Rust analog of:
```go
type costInfoKey struct{}
ctx = context.WithValue(ctx, costInfoKey{}, &CostInfo{...})
cost, _ := ctx.Value(costInfoKey{}).(*CostInfo)
```

`http::Extensions` keys by `TypeId` rather than a private key struct, which is slightly more ergonomic but otherwise the same pattern.

Pros: type-safe; no parsing; compiler catches mismatches; matches proxy-wasm "filter state."
Cons: harder to inspect from logs / metrics (TypeId lookups, not string keys); not portable to Tier 3 WASM plugins (which would need a flattened-to-bytes projection).

**Status:** the demo branch has `ctx.pending_extensions: http::Extensions` but it's intended to flow to the downstream proxy handler, not for in-chain cross-plugin coordination. Adding a separate `ctx.shared` field (same type, different semantics) is one of the proposed v0.2 primitives.

### Mechanism 3: Cross-request, key-value — `StateBackend`

For state that outlives one request. The plugin captures `Arc<dyn StateBackend>` at construction time and uses it inside its methods.

```rust
pub struct BudgetPlugin {
    state: Arc<dyn StateBackend>,    // captured at construction
    rules: Vec<CompiledRule>,
}

impl BudgetPlugin {
    pub fn new(state: Arc<dyn StateBackend>, config: BudgetConfig) -> Self {
        Self { state, rules: compile(config) }
    }
}

#[async_trait]
impl Plugin for BudgetPlugin {
    async fn on_request(&self, ctx: &mut RequestCtx, _phase: Phase) -> Decision {
        let key = format!("spend:workspace:{}:day:{}",
            ctx.identity.workspace.as_deref().unwrap_or("default"),
            today_epoch_day());
        // self.state, not ctx.state_backend — the dependency is owned by the plugin.
        let spend_milli: i64 = self.state.get(&key).await.ok().flatten()
            .and_then(|b| std::str::from_utf8(&b).ok()?.parse().ok())
            .unwrap_or(0);
        let spend_usd = spend_milli as f64 / 1000.0;
        if spend_usd > self.limit_usd {
            return Decision::Respond { /* 402 */ };
        }
        Decision::Continue
    }
}
```

Pros: works across pods (Redis backend); persistent across restarts; atomic increments via `incr_by`.
Cons: I/O on every request (mitigate by caching inside the plugin where appropriate); key-naming is by convention (no schema enforcement); not type-safe (values are `Vec<u8>`).

For data shapes that don't fit key-value (cassettes, multi-MB blobs), the framework also provides `BlobStore` — same trait shape, different storage semantics. The VCR plugin uses it.

For analytical workloads (spend over time series, anomaly detection feeds) — the framework doesn't abstract analytical storage today. Pragmatic answer: plugins write to `StateBackend` AND to an analytical store (Postgres / ClickHouse / Snowflake) via their own captured client. The framework doesn't have to abstract every storage shape; plugins can hold their own database connections.

### Putting all three together — session-scoped enforcement worked example

This is §2.1 from earlier, now with actual code showing how the addressing works.

```rust
// ============================================================
// Plugin 1: session-identify (PostAuth, runs first)
// ============================================================
pub struct SessionIdentifyPlugin;

#[derive(Clone, Debug)]
pub struct SessionInfo {
    pub id: String,
    pub started_at: SystemTime,
}

impl Plugin for SessionIdentifyPlugin {
    async fn on_request(&self, ctx: &mut RequestCtx, _phase: Phase) -> Decision {
        let session_id = ctx.request.headers
            .get("x-session-id")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_owned())
            .unwrap_or_else(|| Uuid::new_v4().to_string());

        // Mechanism 1 (tags) — for OTel attribution / FOCUS-spec alignment:
        ctx.tags.insert("session.id".to_owned(), session_id.clone());

        // Mechanism 2 (shared) — for typed cross-plugin coordination:
        ctx.shared.insert(SessionInfo {
            id: session_id,
            started_at: SystemTime::now(),
        });
        Decision::Continue
    }
}

// ============================================================
// Plugin 2: session-budget (PostAuth, runs after session-identify)
// ============================================================
pub struct SessionBudgetPlugin {
    state: Arc<dyn StateBackend>,    // captured at construction
    max_cost_usd: f64,
    max_duration: Duration,
}

impl Plugin for SessionBudgetPlugin {
    async fn on_request(&self, ctx: &mut RequestCtx, _phase: Phase) -> Decision {
        // Mechanism 2: read SessionInfo by type from the upstream plugin.
        let Some(session) = ctx.shared.get::<SessionInfo>() else {
            return Decision::Continue;  // no session header → pass through
        };

        // Mechanism 3: cross-request state via StateBackend.
        let spend_key = format!("session:{}:spend_milliusd", session.id);
        let spend_milli: i64 = self.state.get(&spend_key).await.ok().flatten()
            .and_then(|b| std::str::from_utf8(&b).ok()?.parse().ok())
            .unwrap_or(0);
        let spend_usd = spend_milli as f64 / 1000.0;
        if spend_usd > self.max_cost_usd {
            return Decision::Respond { /* 402 + helpful body */ };
        }
        Decision::Continue
    }
}

// ============================================================
// Plugin 3: pricing (OnResponseEnd, last in the chain)
// ============================================================
impl Plugin for PricingPlugin {
    async fn on_response_end(&self, ctx: &mut RequestCtx, summary: &ResponseSummary) {
        let Some(cost_usd) = self.compute_cost(ctx, summary) else { return };

        // Mechanism 1: publish to tags for downstream plugins / OTel.
        ctx.tags.insert("cost.usd".to_owned(), format!("{:.6}", cost_usd));

        // Mechanism 3: increment the session accumulator in StateBackend.
        if let Some(session) = ctx.shared.get::<SessionInfo>() {
            let key = format!("session:{}:spend_milliusd", session.id);
            let _ = self.state.incr_by(
                &key,
                (cost_usd * 1000.0) as i64,
                Duration::from_secs(86400 * 7),
            ).await;
        }
    }
}
```

**Data flow trace:**

1. Request arrives with `X-Session-ID: agent-run-42`.
2. `session-identify` reads the header, writes `SessionInfo` to `ctx.shared` and the id string to `ctx.tags`.
3. `session-budget` reads `SessionInfo` by type from `ctx.shared` (zero parsing), queries `StateBackend` for accumulated spend, decides allow / reject.
4. Request proceeds upstream; response returns with usage metadata.
5. `pricing` reads `SessionInfo` from `ctx.shared`, computes cost, increments the per-session `StateBackend` key with a 7-day TTL.
6. On the next request for the same session, `session-budget` sees the updated accumulated spend.

All four coordination patterns from §3 below are exercised:
- Pattern A (same-request publish/consume) — via `ctx.shared` for `SessionInfo`.
- Pattern B (cross-request accumulation) — via `StateBackend` for spend.
- Pattern C (request mutation) — none in this example, but `session-identify` writes to `ctx.tags`/`ctx.shared` which is mutation in a sense.
- Pattern D (ordered chain) — `session-identify` MUST run before `session-budget` MUST run before pricing's writes.

---

## 3. Patterns that emerge

Looking across these 15 cases, four patterns dominate:

**Pattern A: Same-request data publish/consume.**
Plugin A in `PostAuth` produces a value (cost, session ID, tag set, decision marker); plugin B later in `PostAuth` or in `OnResponseEnd` consumes it.

**Pattern B: Cross-request accumulation in shared storage.**
Plugin A (usually pricing or rate-limit) writes per-request data to `StateBackend` keyed by (workspace/user/session/tag-combination/time-window). Plugin B reads the accumulated value to enforce or report.

**Pattern C: Request mutation observed by downstream plugins.**
Plugin A mutates `ctx.request` (body redaction, model substitution, header injection); plugin B reads the *mutated* state and must not see the original.

**Pattern D: Ordered chain.**
Several pairs of plugins have a strict ordering requirement: auth before identity-mapping before rate-limit before pricing; redaction before audit; cache-check before everything else.

---

## 4. Required primitives

### Primitives the demo branch already has

| Primitive | Demo branch support | Used for |
|---|---|---|
| String-keyed cross-plugin map | `ctx.tags: HashMap<String, String>` | Patterns A, partially. Tag cost.usd flows pricing → budget. |
| Typed downstream-request publish | `ctx.pending_extensions: http::Extensions` | Pattern A for plugins that need typed values to reach the proxy handler. |
| Cross-request shared state | `Arc<dyn StateBackend>` (in-mem / Redis) | Pattern B. The substrate for rate-limit, budget, cache, circuit-breaker. |
| Request mutation in chain | `&mut RequestCtx` with `ctx.request` mutable | Pattern C. Plugins mutate method, path, headers, body. |
| Order from TOML registration | Implicit ordering by config order | Pattern D. Works but is implicit / convention-based. |
| Streaming observation | `Phase::OnResponseChunk`, `Phase::OnResponseEnd` | Stream-aware plugins (VCR, pricing for streaming responses). |
| Short-circuit with downstream observability | `Decision::Respond` + chain still fires `OnResponseEnd` | §2.6. The demo's chain middleware does this; should be specified explicitly. |

### Primitives the demo branch is missing (proposed additions)

1. **Typed cross-plugin state map.** String-keyed `ctx.tags` makes serializing structured data awkward (you encode a struct as a JSON string into a tag, then parse it back). Proxy-wasm calls this "filter state"; the Rust shape would be a `TypeMap`:
   ```rust
   ctx.shared.insert(CostInfo { usd: 0.04, model: "claude-opus-4-7" });
   let cost: Option<&CostInfo> = ctx.shared.get::<CostInfo>();
   ```
   Pattern A becomes typed instead of stringly-typed. **Recommended for v0.2.**

2. **`Phase::OnError`.** Today there's no hook for "the request errored before reaching `OnResponseEnd`." Budget plugins doing two-phase reservation (reserve in `PostAuth`, commit in `OnResponseEnd`) leak reservations on errors today. **Recommended for v0.2.**

3. **Streaming response termination from `OnResponseChunk`.** Today `OnResponseChunk` is observe-only — a plugin can see the chunks but can't terminate the stream and substitute a different body. §2.5 and §2.15 need this. **Recommended for v0.2.**

4. **Explicit plugin ordering by declared dependencies.** Today the chain order comes from TOML order; getting it wrong (rate-limit before auth) is a runtime bug instead of a config-load error. Plugins declaring `requires: &[&str]` and the chain topologically sorting would catch this. **Recommended for v0.3.**

5. **Atomic multi-key state operations.** §2.10 needs to update org / workspace / team / user counters atomically. Today: four `incr_by` calls; counter drift is bounded but real. Adding `StateBackend::multi_incr_by(&[(key, delta, ttl)])` is a non-breaking addition. **Recommended for v0.3.**

6. **Typed body parsing helpers.** Auto-downgrade (§2.3) and body-shaping (§2.4) need to parse-mutate-reserialize JSON. A lazy `ctx.request.parsed_body: Option<&serde_json::Value>` cached across plugins avoids re-parsing on every plugin. **Optional convenience; can wait.**

7. **Session as a typed framework primitive (not just a string convention).** §2.1 has five plugins all reading `session_id` and `session_started_at`. Today this is a tag convention; a typed `ctx.session: Option<SessionContext>` would be cleaner. **Optional; tag convention works.**

8. **Plugin event bus (publish/subscribe).** Today plugins coordinate by polling StateBackend. Some scenarios (anomaly detection, real-time dashboards) want push-based events. Probably out of scope until a use case forces it. **Defer.**

---

## 5. Gap analysis — what blocks which use cases

This is the honest mapping from "use case the v2 plan promises" to "what the framework needs."

| Use case | Blocked by | Severity |
|---|---|---|
| Session-scoped enforcement (§2.1) | Could be done with tag convention today; cleaner with typed `Session` primitive. | Low — tag convention works. |
| Tag-scoped budgets (§2.2) | Nothing blocked. Today's primitives suffice. | None. |
| Auto-downgrade (§2.3) | Awkward body mutation in JSON; not blocked, but inefficient (each plugin re-parses). | Low. |
| Request body shaping (§2.4) | Same as §2.3 — works but inefficient. Typed "redaction range" cross-plugin would be cleaner. | Low. |
| Streaming guardrail termination (§2.5) | **`OnResponseChunk` is observe-only today.** | **Medium — blocks E4.** |
| Cache short-circuit observability (§2.6) | Confirm `OnResponseEnd` fires on short-circuit; spec it explicitly. | Low — needs spec, not code. |
| Circuit-breaker + fallback (§2.7) | **No `Phase::OnError` and no retry hook.** | **Medium — blocks B7, B10.** |
| Anomaly → rate-limit (§2.8) | Background tasks from plugins — works but unformalized. | Low. |
| Audit completeness (§2.9) | Typed cross-plugin record building; today via stringly tags. | Low — workable. |
| Hierarchical budget (§2.10) | Counter drift across non-atomic 4-key updates. Bounded but real. | Low. |
| Data-residency routing (§2.11) | Typed routing decision (today implicit). | Low. |
| JWT-claim mapping (§2.12) | Nothing blocked. Identity mutability is in. | None. |
| Tag coverage (§2.13) | Convention on what to write to StateBackend. | None — spec-level. |
| Stream-aware cache (§2.14) | Nothing blocked. The VCR plugin proves the pattern. | None. |
| Tool-call governance (§2.15) | Same as §2.5 — streaming termination. | **Medium — blocks E8/J3.** |

**The two medium-severity blockers are streaming termination and `OnError`.** Both are straightforward to add to the trait. Everything else is workable with today's primitives, in some cases with stringly-typed conventions that would be nicer typed.

---

## 6. Recommended next steps

1. **Add `Phase::OnError`.** Trait change, no compatibility impact. A plugin returning `Decision::Continue` and then the upstream call erroring (or a downstream plugin returning `Decision::Respond` with a 5xx) fires `OnError` for plugins that registered. Used for budget reservation release, circuit-breaker error counting, cleanup.

2. **Allow `OnResponseChunk` to terminate the stream.** Today the chunk callback returns `()`; change it to return a `ChunkDecision::{Continue, Terminate { status, headers, body }}`. Plugins inspecting SSE can replace the rest of the stream with a refusal.

3. **Add typed cross-plugin state via `ctx.shared: TypeMap`** alongside the existing `ctx.tags`. Tags remain for stringly-typed values and OTel-compatible attribution; `shared` is for structured types. Plugins choose which fits.

4. **Spec the "OnResponseEnd fires on short-circuit too" invariant explicitly** so audit / observability plugins can rely on it.

5. **Document the recommended StateBackend key conventions** for the most common cross-request patterns (per-user spend, per-session accumulator, per-tag counter, per-window throttle). This is a docs deliverable, not a code one.

After 1–5 land, 14 of the 15 use cases in this catalog are cleanly expressible with the existing trait shape. The one that isn't — atomic multi-key state updates for hierarchical budgets — is a soft constraint that can ship with documented counter-drift behavior in v0.2 and tighten later.

---

## 7. Open questions for review

- **Should `ctx.shared` be a `TypeMap` (proxy-wasm-style) or a JSON-shaped value bag (LiteLLM-style)?** Type-erased map is more idiomatic Rust; JSON shape is more portable across Tier 3 plugins. Lean toward TypeMap with explicit JSON encoding for cross-language plugins.
- **Should plugins declare `requires: &[&str]` for ordering, or is TOML-order sufficient?** Adds a config-load-time check at the cost of slightly more plugin boilerplate. Worth it for any chain >5 plugins.
- **Is "session" first-class enough to warrant `ctx.session: SessionContext`?** Argument for: ~5 plugins read it independently. Argument against: tag convention works, and a typed primitive prematurely commits to a session shape we haven't fully designed (J1-J5 are spread across v2.0 and v2.x).
- **Should `OnError` carry the original `Decision` that failed, or just the `Result<Response, Error>`?** Trade-off between simplicity and debuggability.
- **Should background tasks owned by plugins be supervised by the framework?** Today they're `tokio::spawn` inside the plugin and leak on shutdown. Formal lifecycle (`shutdown()`) would help.

---

## 8. What this document does NOT cover

- The mechanics of how `Phase::OnError` plumbs into the chain middleware (implementation detail).
- The actual implementation of streaming termination (wasmtime / axum stream-cancellation specifics).
- How `TypeMap` interacts with the WASM (Tier 3b) ABI — `TypeMap` is host-side; Tier 3b plugins would need a `RequestCtx` projection that flattens it to typed primitives the host knows about.

These are implementation concerns that depend on adopting the proposals first.

---

## TL;DR

15 cross-plugin use cases from the v2 plan analyzed. Four coordination patterns identified (same-request publish/consume, cross-request accumulation, request mutation, ordered chain). The demo branch covers 12 of 15 cleanly; 2 are blocked by missing primitives (streaming termination, `Phase::OnError`); 1 ships with documented counter-drift caveats.

The proposed v0.2 additions — `Phase::OnError`, terminate-from-chunk, typed `ctx.shared` map — are small trait extensions that close the gap. After those land, every cross-plugin use case in the catalog is expressible without convention-based string protocols between plugins.

The point of this exercise: pressure-testing the design against real use cases surfaces 2-3 concrete gaps. That's worth knowing **before** we commit to the trait shape across the whole roadmap.
