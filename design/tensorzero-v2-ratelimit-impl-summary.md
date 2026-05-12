# Rate Limiting via CEL + State Trait — Implementation Summary

> Reference for implementation. Scope: the rate-limit plugin (`C-RATE`), the state backend trait (`StateBackend`), the CEL evaluator integration, and how they compose.
>
> This is a sketch sufficient to start coding. The full design lands in `plugin-trait.md` (foundation spec 1) and `data-model.md` (foundation spec 2). Treat anything here as illustrative; the spec is canonical.

---

## Status: Proposal, mostly implemented — May 2026

**This document is a proposal, not a finalized spec**, although it's
the proposal closest to a working implementation. The
`feat/plugin-seam-ratelimit` demo branch implements most of what's
described here. Treat the design as open to revision; the
implementation is similarly open to feedback.

The rate-limit plugin is *Example #1* of the demo branch's "Three
Examples" framework-design exercise (Roberts & Johnson, *Evolving
Frameworks*, PLoP 1996). For the broader methodological framing —
why the demo branch was shaped as a multi-plugin pilot and how this
proposal relates to the cross-plugin coordination analysis — see
`why-plugin-seam.md` Appendix A and `cross-plugin-coordination.md`.

Specifics:

**Implemented and matches this doc:**
- `StateBackend` trait with `incr_by`, `incr`, `get`, `set`, `delete`, `ttl`, `supports_multi_pod`, `name`, `health` — matches the trait shape described here.
- `InMemoryStateBackend` (default, single-pod) and `RedisStateBackend` (multi-pod, Lua-atomic `INCRBY` with TTL-on-create).
- `RateLimitPlugin` Tier-2 in-tree, config-toggleable via `[plugins.ratelimit_standard]`.
- CEL-driven rules (`scope_key`, `applies_when`, `limit`, `cost_function` expressions).
- `ExceededAction::{Block, Log}` and `FailMode::{FailOpen, FailClosed}`.
- Compound scope keys, tier-aware limits via CEL ternary, fail-mode policy, multi-rule short-circuit.
- Test coverage: 21 lib tests in the framework crate (`nanogateway-plugin` — chain, CEL, state, blob, plugin trait) + 12 in the rate-limit crate + 3 in-process harness tests exercising the real chain middleware.

**Minor divergences worth knowing:**
- Plugin id in the registry is `ratelimit_standard` (matches the doc's `C-RATE` convention via the `category.specific_name` rule).
- The plugin reads `ctx.identity` directly rather than through a typed capability handle; this matches the simplified `RequestCtx` shape the demo settled on (see plugin-trait status block).

The rate-limit plugin is the most production-ready piece of the demo. It's the part that would land first if the plugin foundation is split into mergeable PRs.

---

## The architectural picture

Three things compose:

- **`StateBackend` trait** — provides counter/state primitives. Implementations: in-memory (single-pod), Redis (multi-pod).
- **`CelEvaluator`** — provided as a capability via the request context. Plugins call `ctx.cel.evaluate(&expr, &context)`.
- **`C-RATE` plugin** — Tier 2 (in-tree, config-toggleable). Owns rate-limit logic. Reads/writes state via `StateBackend`; evaluates decisions via CEL.

The pattern: **plugin owns state, CEL expresses policy over state, plugin acts on the decision.**

---

## `StateBackend` trait

The contract every state implementation must satisfy. Lives in the plugin framework crate, consumed by any plugin needing state.

```rust
use async_trait::async_trait;
use std::time::Duration;

#[async_trait]
pub trait StateBackend: Send + Sync + 'static {
    // ---- Counter primitives (rate limiting, budget tracking) ----

    /// Atomic increment-and-return-new-value.
    /// If the key doesn't exist, creates it with value 1 and the given TTL.
    /// If it exists, increments by the given delta; TTL is NOT refreshed.
    async fn incr_by(
        &self,
        key: &str,
        delta: i64,
        ttl_if_new: Duration,
    ) -> Result<i64, StateError>;

    /// Convenience: increment by 1.
    async fn incr(&self, key: &str, ttl_if_new: Duration) -> Result<i64, StateError> {
        self.incr_by(key, 1, ttl_if_new).await
    }

    // ---- Key/value primitives ----

    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, StateError>;

    async fn set(
        &self,
        key: &str,
        value: &[u8],
        ttl: Option<Duration>,
    ) -> Result<(), StateError>;

    async fn delete(&self, key: &str) -> Result<(), StateError>;

    /// Returns remaining TTL in seconds, or None if no TTL set, or error if key missing.
    async fn ttl(&self, key: &str) -> Result<Option<Duration>, StateError>;

    // ---- Pub/sub (for invalidation broadcasts) ----

    async fn publish(&self, channel: &str, payload: &[u8]) -> Result<(), StateError>;

    async fn subscribe(
        &self,
        channel: &str,
    ) -> Result<Box<dyn futures::Stream<Item = Vec<u8>> + Send + Unpin>, StateError>;

    // ---- Capability inspection ----

    fn supports_pub_sub(&self) -> bool;
    fn supports_multi_pod(&self) -> bool;
    fn name(&self) -> &'static str;

    // ---- Health ----

    async fn health(&self) -> HealthStatus;
}

#[derive(Debug, thiserror::Error)]
pub enum StateError {
    #[error("backend unavailable: {0}")]
    Unavailable(String),
    #[error("key not found")]
    NotFound,
    #[error("operation timed out")]
    Timeout,
    #[error("backend error: {0}")]
    BackendError(#[from] anyhow::Error),
}

pub enum HealthStatus {
    Healthy,
    Degraded(String),
    Unhealthy(String),
}
```

### Key namespacing — handled by the backend, not the caller

Plugins call `backend.incr("ratelimit:user:abc123", ...)`. The backend prepends tenant and plugin namespacing automatically. Storage key becomes:

```
t:{tenant_id}:p:ratelimit:ratelimit:user:abc123
```

Plugins never see or manage the prefix. This prevents cross-plugin and cross-tenant collisions.

### Two implementations ship in v2.0

**`InMemoryStateBackend`**
- Uses `dashmap::DashMap<String, Entry>` with a background TTL eviction task
- `supports_pub_sub()` returns `true` (in-process channel; works within one pod)
- `supports_multi_pod()` returns `false` — gateway fails startup if `replicas > 1` and this backend is configured
- Default for the all-in-one Helm chart variant; eval/dev only

**`RedisStateBackend`**
- Uses the `redis` crate (or `fred` for cluster support)
- `supports_pub_sub()` returns `true`
- `supports_multi_pod()` returns `true`
- Production default

The plugin framework picks one based on config at startup:

```yaml
state_backend:
  type: redis
  url: redis://valkey:6379
  pool_size: 32
```

Or:

```yaml
state_backend:
  type: in_memory
```

Plugins are oblivious; they just call `ctx.state_backend.incr(...)`.

---

## CEL evaluator — capability surface

CEL is exposed as a capability on the request context. The shape plugins use:

```rust
pub struct CelEvaluator {
    // Internally: a cache of compiled expressions, the Program type from cel-interpreter
}

impl CelEvaluator {
    /// Compile and cache an expression for repeated use.
    /// Called at config-load, not per-request.
    pub fn compile(&self, source: &str) -> Result<CompiledExpr, CelError>;

    /// Evaluate a compiled expression against the current context.
    /// Hot path; sub-microsecond for typical expressions.
    pub fn evaluate(
        &self,
        expr: &CompiledExpr,
        ctx: &EvalContext,
    ) -> Result<CelValue, CelError>;
}

pub struct EvalContext<'a> {
    pub identity: &'a Identity,
    pub request: &'a RequestSnapshot,
    pub tags: &'a TagMap,
    pub state: &'a HashMap<String, CelValue>,  // plugin-populated
}
```

The `state` field is what makes plugin↔CEL composition work. The plugin fetches state, builds an `EvalContext` with the state populated, calls `evaluate`.

---

## `C-RATE` plugin — the rate limit implementation

### Plugin trait (excerpt, illustrative)

```rust
#[async_trait]
pub trait Plugin: Send + Sync + 'static {
    fn id(&self) -> &str;
    fn phases(&self) -> &[Phase];
    async fn on_request(&self, ctx: &mut RequestCtx, phase: Phase) -> Decision;
    fn configure(&mut self, cfg: PluginConfig) -> Result<(), ConfigError>;
}

pub enum Decision {
    Continue,
    Reject { status: u16, body: String, headers: Vec<(String, String)> },
    Modify(RequestModification),
}
```

### Rate-limit plugin shape

```rust
pub struct RateLimitPlugin {
    rules: Vec<CompiledRule>,
    backend: Arc<dyn StateBackend>,
    cel: Arc<CelEvaluator>,
    fail_mode: FailMode,
}

struct CompiledRule {
    name: String,
    scope_key_expr: CompiledExpr,    // CEL: produces a string key
    applies_when_expr: CompiledExpr,  // CEL: produces a bool
    limit_expr: CompiledExpr,         // CEL: produces an int
    cost_function_expr: Option<CompiledExpr>,  // CEL: produces an int (default: 1)
    window: Duration,
    on_exceeded: ExceedAction,        // Block | Downgrade | Log
}

enum ExceedAction {
    Block,
    Downgrade { fallback_model: String },
    Log,
}

enum FailMode {
    FailOpen,    // backend unavailable: allow request, alert
    FailClosed,  // backend unavailable: reject request, alert
}

#[async_trait]
impl Plugin for RateLimitPlugin {
    fn id(&self) -> &str { "ratelimit.standard" }

    fn phases(&self) -> &[Phase] {
        &[Phase::PostAuth]  // After identity is resolved, before routing
    }

    async fn on_request(&self, ctx: &mut RequestCtx, _phase: Phase) -> Decision {
        for rule in &self.rules {
            // 1. Check if rule applies to this request
            let applies = match self.cel.evaluate(&rule.applies_when_expr, &ctx.eval_context()) {
                Ok(CelValue::Bool(b)) => b,
                Ok(_) => false,  // wrong type — skip rule
                Err(e) => {
                    tracing::warn!(rule = %rule.name, error = ?e, "applies_when eval failed");
                    continue;
                }
            };
            if !applies { continue; }

            // 2. Compute the scope key for this rule
            let key = match self.cel.evaluate(&rule.scope_key_expr, &ctx.eval_context()) {
                Ok(CelValue::String(s)) => s,
                _ => continue,  // invalid key — skip rule
            };

            // 3. Compute the cost (default: 1 request; can be tokens for token-based limits)
            let cost = match &rule.cost_function_expr {
                Some(expr) => match self.cel.evaluate(expr, &ctx.eval_context()) {
                    Ok(CelValue::Int(n)) => n as i64,
                    _ => 1,
                },
                None => 1,
            };

            // 4. Atomic increment in the state backend
            let storage_key = format!("rl:{}:{}", rule.name, key);
            let current = match self.backend.incr_by(&storage_key, cost, rule.window).await {
                Ok(c) => c,
                Err(StateError::Unavailable(msg)) => {
                    tracing::error!(rule = %rule.name, error = %msg, "rate-limit backend unavailable");
                    match self.fail_mode {
                        FailMode::FailOpen => continue,  // skip rule, allow request
                        FailMode::FailClosed => return Decision::Reject {
                            status: 503,
                            body: "rate-limit backend unavailable".into(),
                            headers: vec![],
                        },
                    }
                }
                Err(e) => {
                    tracing::error!(rule = %rule.name, error = ?e, "rate-limit error");
                    continue;
                }
            };

            // 5. Make state visible to the limit expression
            let mut eval_ctx = ctx.eval_context();
            eval_ctx.state.insert("count".into(), CelValue::Int(current));
            // ... other state could be set here (e.g., window_remaining_ms)

            // 6. Evaluate the limit
            let limit = match self.cel.evaluate(&rule.limit_expr, &eval_ctx) {
                Ok(CelValue::Int(n)) => n as i64,
                _ => continue,
            };

            // 7. Decide
            if current > limit {
                // Optional: decrement back since we didn't honor (or accept slight overshoot)
                tracing::info!(
                    rule = %rule.name,
                    key = %key,
                    current = current,
                    limit = limit,
                    "rate limit exceeded"
                );

                match &rule.on_exceeded {
                    ExceedAction::Block => return Decision::Reject {
                        status: 429,
                        body: format!("Rate limit exceeded: {}", rule.name),
                        headers: vec![
                            ("X-RateLimit-Limit".into(), limit.to_string()),
                            ("X-RateLimit-Remaining".into(), "0".into()),
                            // Retry-After computed from window
                        ],
                    },
                    ExceedAction::Downgrade { fallback_model } => {
                        return Decision::Modify(RequestModification::SetModel(
                            fallback_model.clone()
                        ));
                    }
                    ExceedAction::Log => {
                        // emit metric, continue to next rule
                    }
                }
            }
        }

        Decision::Continue
    }

    fn configure(&mut self, cfg: PluginConfig) -> Result<(), ConfigError> {
        let raw: RateLimitConfig = cfg.parse()?;
        self.rules = raw.rules.into_iter()
            .map(|r| self.compile_rule(r))
            .collect::<Result<_, _>>()?;
        self.fail_mode = raw.fail_mode;
        Ok(())
    }
}
```

### Config schema

```yaml
plugins:
  ratelimit.standard:
    enabled: true
    fail_mode: fail_open  # or fail_closed
    rules:
      # Per-user request rate limit, tier-aware
      - name: per_user_requests
        scope_key: 'identity.user_id'
        applies_when: 'request.path == "/v1/messages" || request.path == "/v1/chat/completions"'
        window: 1m
        limit: |
          identity.tier == "free" ? 10 :
          identity.tier == "pro"  ? 100 :
          identity.tier == "enterprise" ? 1000 :
                                          50
        on_exceeded: block

      # Per-tag token rate limit (e.g., per-feature)
      - name: per_feature_tokens
        scope_key: '"feature:" + tags.feature'
        applies_when: 'has(tags.feature)'
        window: 1h
        cost_function: 'request.body.max_tokens'  # token-based, not request-based
        limit: 1000000
        on_exceeded: block

      # Per-(team, agent) token limit, with downgrade
      - name: per_team_per_agent
        scope_key: 'identity.team_id + ":" + tags.agent'
        applies_when: 'has(tags.agent)'
        window: 1h
        cost_function: 'request.body.max_tokens'
        limit: 100000
        on_exceeded:
          downgrade:
            fallback_model: claude-sonnet-4
```

### What the customer can express, declaratively

- Per-anything keying (`identity.user_id`, `identity.team_id`, `tags.business_line`, combinations)
- Conditional application (`applies_when` filters which requests the rule sees)
- Conditional limits (tier-dependent, time-dependent, identity-dependent)
- Token-based or request-based metering (`cost_function`)
- Compound rules (multiple rules in one plugin; all must pass)
- Per-rule fail-mode is inherited from plugin-level; override per rule if needed

What's hardcoded in Rust (not customer-tunable without writing a plugin):
- Storage semantics (atomic increment, TTL)
- The set of possible `on_exceeded` actions (Block, Downgrade, Log)
- Plugin chain phase (post-auth, pre-route)
- Header names on rejection

---

## Implementation order (rough)

If starting from zero:

1. **`StateBackend` trait + `InMemoryStateBackend` impl.** Get the trait shape right. Unit-test the in-memory impl thoroughly. ~2 days.
2. **`RedisStateBackend` impl.** Same trait, different backing. ~2 days. Confirm atomic semantics under concurrency.
3. **Multi-pod compatibility check at startup.** If `replicas > 1` and backend reports `supports_multi_pod() == false`, fail with clear error. ~half day.
4. **`CelEvaluator` capability.** Wire `cel-interpreter` (or `cel-rust`) into the request context. Compile-and-cache expressions at config-load. ~2 days. The hardest part is defining the `EvalContext` shape so it's consistent across plugins.
5. **`RateLimitPlugin` core.** The shape above. Get one rule type working end-to-end before adding the others. ~3-4 days.
6. **Config schema + parsing.** YAML → compiled rules. Validate CEL expressions at config-load time, not at request time. ~1-2 days.
7. **Integration test fixtures.** Load a plugin, send synthetic requests, assert limits enforce. ~2 days.
8. **Chaos tests.** Kill the state backend mid-test, assert fail-mode behavior. ~1 day.

Total: roughly two weeks of focused work for one engineer to get rate limiting working end-to-end with a real state backend and CEL-driven policy. Adds up to the foundation gate window the companion calls for.

---

## What this implementation locks in

A few decisions land by virtue of writing this code:

- **`StateBackend` trait shape is canonical.** Other plugins (budgets, sessions, cache) will use this same trait. Changing it later means changing all consumers.
- **CEL is the policy language.** All other policy plugins will use the same `CelEvaluator` capability.
- **The `EvalContext` shape is canonical.** Identity, request, tags, plugin-supplied state. Other plugins extend `state` similarly.
- **The fail-mode pattern (per-plugin config) is the model.** Budget plugin, guardrail plugin, etc., all follow this pattern.
- **Key namespacing convention.** Tenant + plugin + key, prepended by the backend.

Get these right in this implementation and the next four stateful plugins (budgets, sessions, cache, audit) follow the same shape with much less new design work. This is what's meant by "foundation before features" — the first plugin is doing more architectural work than its scope suggests, because every subsequent plugin inherits the patterns.

---

## Things to watch for during implementation

- **TTL is not refreshed on increment.** If you want sliding windows, that's a different operation (sorted-set-based; spec it separately if needed).
- **`incr_by` should be atomic at the backend level**, not "get, compute, set." Redis `INCRBY` is atomic. The in-memory impl needs a proper lock or atomic.
- **Watch for thundering herd on cache TTL expiration.** All pods hitting Redis for the same key at the same second when a window resets. Mitigate with jittered TTL.
- **CEL expression compilation is slow; evaluation is fast.** Compile once at config-load, store the `Program` (or equivalent), evaluate per request.
- **CEL programs hold no state.** Don't try to make them stateful. State lives in `StateBackend`.
- **The `EvalContext` lifetime should not outlive the request.** Don't hold references to it across `.await` points unless you understand the lifetimes.
- **Failing-open on backend unavailability is the default for rate limiting**, but the spec should make this customer-configurable. Document the default loudly.
- **`request.body` access in CEL means parsing the body before CEL runs.** For streaming requests, this means buffering. Be deliberate about which CEL expressions need body access and which only need headers/identity.

---

## What this does NOT cover

Scope-limiting — out of this summary:

- Budget plugin (similar shape, different aggregation semantics; spec separately)
- Session-scoped limits (uses C-SESSION for session identity; spec separately)
- Sliding windows (different state pattern; can extend the trait or implement at plugin layer)
- Tag-based budgets where the budget itself comes from another service (needs C-CALLOUT integration)
- Hot-reload of rate-limit rules (handled by plugin framework's general hot-reload; not C-RATE-specific)
- Plugin telemetry emission (C-TELE integration; handled at plugin framework level)

Each of these is a separate plugin or framework concern. C-RATE's job is "atomic counter + CEL policy"; the other plugins compose on top.

---

## Prior art — how other systems do rate limiting

Rate limiting is well-trodden ground. The design below should sit comfortably in the landscape of how production gateways do this. Five reference implementations worth comparing against:

### Envoy — `envoy.filters.http.ratelimit`

Distributed rate limiting via a separate gRPC service (the Envoy Ratelimit Service / `ratelimit/ratelimit`). Filter sends per-request descriptors to the service; service applies the policy and returns OK / OVER_LIMIT.

- **Policy expression**: descriptor matchers in YAML, plus optional Lua hooks for custom keys.
- **Storage**: Redis (in the reference implementation).
- **Source**: [Envoy ratelimit filter docs](https://www.envoyproxy.io/docs/envoy/latest/configuration/http/http_filters/rate_limit_filter); [envoyproxy/ratelimit](https://github.com/envoyproxy/ratelimit).

**Where we differ:** Envoy externalizes rate-limit decisions to a separate process; we keep them in-process behind the plugin trait. The descriptor matching is comparable to our CEL `scope_key` (Envoy's matchers are pattern-based; CEL is more general).

### Kong — `rate-limiting` plugin (Lua)

Per-policy options (`local`, `cluster`, `redis`). Time-window-based; supports second/minute/hour/day/month windows simultaneously.

- **Policy expression**: hardcoded options per plugin instance (`limit_by = "consumer" | "credential" | "ip" | "service" | "header" | "path"`).
- **Storage**: local in-process, Cassandra cluster, or Redis.
- **Source**: [Kong rate-limiting plugin in kong/kong](https://github.com/Kong/kong/tree/master/kong/plugins/rate-limiting).

**Where we differ:** Kong's `limit_by` is an enum of pre-defined options. Our CEL `scope_key` is open-ended ("identity.user_id + ':' + tags.feature"), which costs some simplicity but handles compound and tag-derived scopes without code changes.

### APISIX — `limit-req`, `limit-count`, `limit-conn` plugins (Lua)

APISIX splits "rate limiting" into three plugins: `limit-req` (leaky-bucket, request rate), `limit-count` (counter over a window), and `limit-conn` (concurrency). Each is configurable per route or service.

- **Policy expression**: `key` (variable name or expression), `key_type` (`var` / `var_combination` / `constant`), `rate` + `burst` (for `limit-req`), `count` + `time_window` (for `limit-count`).
- **Storage**: local, Redis, or Redis cluster.
- **Source**: [APISIX limit-req.lua](https://github.com/apache/apisix/blob/master/apisix/plugins/limit-req.lua); [APISIX limit-count.lua](https://github.com/apache/apisix/blob/master/apisix/plugins/limit-count.lua).

**Where we differ:** APISIX fixes the algorithm per plugin (leaky-bucket vs. fixed window vs. concurrency). Our `C-RATE` is currently fixed-window-only; supporting leaky-bucket / token-bucket would be an additional rule shape or a separate plugin.

### Nginx — `ngx_http_limit_req_module` (built-in)

Leaky-bucket per request, configured via `limit_req_zone` (key + zone size + rate) and `limit_req` (zone + optional burst + nodelay).

- **Policy expression**: key is an nginx variable (`$binary_remote_addr`, `$http_authorization`, etc.).
- **Storage**: shared memory zone (single-process; cluster-wide rate limiting needs an external plugin).
- **Source**: [nginx ngx_http_limit_req_module docs](https://nginx.org/en/docs/http/ngx_http_limit_req_module.html).

**Where we differ:** Nginx ties the key directly to an nginx variable; we use CEL expressions. Nginx is single-process by design; we use a pluggable `StateBackend` to span pods.

### HAProxy — stick-tables

HAProxy's general-purpose state-tracking mechanism, used for rate limiting via `track-sc` + `sc_inc_gpc0` / `sc_http_req_rate` and friends.

- **Policy expression**: ACL conditions on tracked counters (`http-request deny if { sc_http_req_rate(0) gt 100 }`).
- **Storage**: in-memory stick table (with optional replication via `peers`).
- **Source**: [HAProxy stick-tables documentation](https://www.haproxy.com/blog/introduction-to-haproxy-stick-tables).

**Where we differ:** HAProxy's ACL language is highly compact but specific to HAProxy. CEL is general-purpose. HAProxy stick-tables are first-class HAProxy state; we abstract behind a `StateBackend` trait so plugins don't know whether they're hitting a hash map, Redis, or something else.

### Where this design sits in the landscape

| Property | Ours | Envoy | Kong | APISIX | Nginx | HAProxy |
|---|---|---|---|---|---|---|
| Policy DSL | CEL | descriptor matchers | enum (`limit_by`) | var expressions | nginx variables | ACL language |
| Storage abstraction | trait (in-mem / Redis / future) | external gRPC service | local / Cassandra / Redis | local / Redis | shared memory | stick-tables |
| Multi-pod by default | yes (Redis) | yes (external service) | optional | optional | no | optional (peers) |
| Algorithms | fixed window | configurable | leaky-bucket + counter + conn | leaky-bucket per plugin | leaky-bucket | counter-based |
| Custom keys / scopes | open (CEL) | descriptor list | enum + custom Lua | var + combination | nginx variables | track + ACL |
| Cost expressions | open (CEL) | descriptor entries | static per route | rate parameter | rate parameter | counter increment |

### What this comparison tells us

- **CEL as policy DSL is a deliberate choice.** It costs simplicity vs. Kong's enum or nginx's variable-based shape, but it pays for compound keys (`identity.user_id + ':' + tags.feature`), tier-aware limits (`identity.tier == 'pro' ? 1000 : 100`), and cost functions (`request.body.token_count`) without code changes.
- **`StateBackend` trait is in line with how everyone abstracts storage.** Every system listed has at least two storage modes (local + cluster); the trait shape just makes that pluggable rather than enum-based.
- **Algorithm coverage is currently narrower than APISIX or Kong.** Fixed-window only. Leaky-bucket and token-bucket are tracked in the open-questions section; both fit the existing trait surface without breaking changes.

---

## Open questions to resolve before locking the spec

- Naming: `StateBackend` or `KVStore` or `StatefulStore`? (Probably `StateBackend`.)
- Should the trait expose conditional/CAS operations (`set_if_unset`, `compare_and_swap`)? Useful for some patterns; not needed for rate limiting.
- Should `incr_by` and `set` always require a TTL, or allow no-TTL? (Probably require a sensible default; rate-limit keys without TTL are bugs.)
- How are CEL compilation errors surfaced — fail config-load entirely, or skip the rule with a warning?
- For the rare case of strict-consistency hard quotas, do we ship a Lua-script-based atomic check-and-increment, or document the eventual-consistency bound and let customers accept it?

These are spec-level questions, not implementation blockers. The implementation can proceed against reasonable defaults and the spec can sharpen them.

---

## TL;DR

- `StateBackend` is a trait with two implementations (in-memory, Redis), selected by config.
- `CelEvaluator` is a capability provided to every plugin via the request context.
- `C-RATE` is a Tier 2 plugin: fetches state via `StateBackend`, evaluates policy via CEL, acts on the decision.
- Config is declarative YAML with CEL expressions for `scope_key`, `applies_when`, `limit`, `cost_function`. Customers express almost any rate limit they can articulate.
- Implementation: roughly two weeks for one engineer to land rate limiting end-to-end. Patterns established here propagate to budgets, sessions, cache, and other stateful plugins.
- The foundation specs (plugin-trait.md, data-model.md) lock the canonical contracts; this doc is the implementation sketch to start coding against.
