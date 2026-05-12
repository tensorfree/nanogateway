# Plugin Trait — Implementation Summary

> The foundational spec. Every plugin (Tier 1 core, Tier 2 in-tree, Tier 3 dynamic) implements this trait. The shape established here propagates to every later plugin.
>
> Read `tensorzero-v2-ratelimit-impl-summary.md` and `tensorzero-v2-budget-impl-summary.md` first. This document is designed against the concrete needs of those two plugins (and the ten more like them).

---

## Status: Proposal, needs review — May 2026

**This document is a proposal, not a finalized spec.** It describes
the intended design for the plugin trait; it has not been formally
reviewed or signed off. The current demo implementation on the
`feat/plugin-seam-ratelimit` branch covers a subset of what's
proposed here. Both the proposal and the subset implementation are
open to revision. Please review and push back where the shape doesn't
fit your use case.

What's in the demo code today vs. what this document specifies:

**Implemented in the demo branch:**
- Plugin trait with `id()`, `phases()`, `on_request()`, plus streaming-response hooks (`on_response_chunk`, `on_response_end`) and opt-in buffer flags (`wants_buffered_request`, `wants_buffered_response`).
- Three `Phase` variants: `PostAuth`, `OnResponseChunk`, `OnResponseEnd`.
- `Decision` enum with two variants: `Continue` and `Respond { status, headers, body: ResponseBody }`. `ResponseBody` is either `Buffered(Bytes)` or `Stream(BoxStream)`.
- `RequestCtx` with `identity`, `request`, `tags`, `state_backend`, `cel`, and `pending_extensions` (for plugins to publish typed values into the downstream `http::Extensions`).
- `PluginFactory` / `BuiltPlugin` registry pattern for binding plugins to TOML config sections (not in the design doc — emerged during implementation).
- In-process test harness (`test_support` module).

**Not yet implemented (still aspirational per this doc):**
- Phases beyond the three above: `PreAuth`, `PreRoute`, `PostRoute`, `PreUpstream`, `PostUpstream`, `PostStream`, `PreClientSend`, `OnError`.
- Trait methods: `version()`, `configure()`, `shutdown()`, `on_error()`, `required_capabilities()`.
- `Decision` variants: `Modify` and `Substitute` (today, request mutation happens directly via `&mut RequestCtx` rather than as a separate decision variant — the design intent is preserved, the encoding differs).
- `RequestCtx` framework capabilities: `audit`, `telemetry`, `spend_ledger`, `pricing`, `request_id`, `trace_id`, `timestamp` (some of these emerge via `tags` and `pending_extensions` in the demo; first-class fields would land in a follow-up).
- `plugin_state` map (cross-plugin state today flows via `tags`, which is type-unsafe; a typed `plugin_state` is on the to-do list).
- `routing` field on `RequestCtx`.

The demo implementation is roughly a 30–40% subset of the surface described here. The design doc remains the target; the trait shape the demo settled on is a subset that survived the first six plugins being built against it, and is forward-compatible with adding the missing pieces non-breakingly.

---

## What the trait must support

Working backwards from the rate-limit and budget plugins, the trait needs to:

- Be invoked at specific points in the request/response lifecycle (phases)
- Have access to a typed request context (identity, request data, tags, plugin-shared state)
- Have access to framework capabilities (state backend, CEL, audit, telemetry, spend ledger, pricing)
- Return decisions (continue, reject, modify) that the chain acts on
- Handle async cleanly (every plugin does I/O eventually)
- Support hot reload of configuration
- Carry stable identity (for tracing, telemetry, hot-load matching)
- Be object-safe (so the chain can hold `Arc<dyn Plugin>`)
- Be `Send + Sync + 'static` for concurrent access
- Be testable in isolation
- Be eventually expressible across a WASM ABI boundary (for v2.1 Tier 3b)

The trait must NOT:

- Require generic methods (breaks object safety)
- Require methods returning `Self` (breaks object safety)
- Assume the implementation lives in the same binary (Tier 3 plugins are dynamically loaded)
- Hide the request/response data behind opaque abstractions (plugins need typed access)
- Burden trivial plugins with ceremony (a plugin doing one thing should be ~50 lines)

---

## The trait

```rust
use async_trait::async_trait;
use std::sync::Arc;

#[async_trait]
pub trait Plugin: Send + Sync + 'static {
    // ---- Identity ----

    /// Stable identifier. Used for config namespacing, tracing, hot-load matching.
    /// Convention: `category.specific_name` (e.g., "ratelimit.standard", "budget.hierarchical").
    fn id(&self) -> &str;

    /// Plugin version. Semver. Used for compatibility checks on dynamic plugins.
    fn version(&self) -> &str { "0.1.0" }

    /// Which phases this plugin participates in.
    /// The chain only calls the plugin at these phases.
    fn phases(&self) -> &[Phase];

    // ---- Lifecycle ----

    /// Called once at startup or on config reload.
    /// Parses the plugin's config slot, validates, prepares internal state.
    /// Returning an error fails the gateway startup (or fails the reload).
    async fn configure(&mut self, cfg: PluginConfig, deps: PluginDeps) -> Result<(), ConfigError>;

    /// Called when the plugin is being unloaded (gateway shutdown or config change).
    /// Plugins flush buffers, release resources, etc.
    async fn shutdown(&mut self) -> Result<(), ShutdownError> { Ok(()) }

    // ---- Request path ----

    /// Called on each request, for each phase this plugin subscribes to.
    /// The plugin reads the request context, optionally consults state via capabilities,
    /// and returns a Decision.
    async fn on_request(&self, ctx: &mut RequestCtx, phase: Phase) -> Decision;

    // ---- Response path ----

    /// Called on each response, for each phase this plugin subscribes to.
    /// Symmetric to on_request — the chain runs in reverse on the response.
    async fn on_response(&self, ctx: &mut ResponseCtx, phase: Phase) -> Decision {
        Decision::Continue
    }

    // ---- Error path ----

    /// Called if the request fails after this plugin has run on_request.
    /// Plugins implementing two-phase commit (e.g., budgets reserving spend)
    /// release reservations here.
    async fn on_error(&self, ctx: &mut RequestCtx, err: &PluginError) -> Decision {
        Decision::Continue
    }

    // ---- Streaming hooks (optional) ----

    /// Called for each chunk of a streaming response.
    /// Default: pass through. Plugins that inspect/transform streams override this.
    async fn on_stream_chunk(
        &self,
        ctx: &mut ResponseCtx,
        chunk: &mut StreamChunk,
    ) -> StreamDecision {
        StreamDecision::Continue
    }

    // ---- Capability declarations ----

    /// Returns capabilities this plugin requires. Used at chain assembly time
    /// to validate that all required capabilities are available.
    fn required_capabilities(&self) -> &[CapabilityRequirement] {
        &[]
    }
}
```

### What's deliberately not on the trait

- **No `Default` requirement.** Plugins are constructed by their factory function with explicit config; no `Plugin::default()`.
- **No `Clone`.** Plugins are held in `Arc<dyn Plugin>` and shared, never cloned.
- **No serde requirement.** Plugins are not directly serializable; their config is. Plugin state is internal.
- **No `Debug` requirement on the trait itself.** Individual plugin types can derive Debug for testing.
- **No pre/post pairs for every phase.** Phase already encodes timing; PreAuth and PostAuth are separate phases, not separate methods.

---

## Phases

The lifecycle points where plugins can run. Ordered roughly by when they happen during request processing.

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Phase {
    // ---- Request path ----
    PreAuth,           // Before authentication. Rare — used by IP rate limiting, TLS termination plugins.
    PostAuth,          // After identity is resolved. Auth, RBAC, rate limits, budgets, tag enforcement.
    PreRoute,          // Before routing decision. Request rewrite, header injection.
    PostRoute,         // After routing decision. Plugins that need to know the chosen provider.
    PreUpstream,       // Just before sending to upstream. Last chance to modify the outbound request.

    // ---- Response path (runs in reverse plugin order) ----
    PostUpstream,      // Response received. Budgets reconcile here. Token counting.
    PostStream,        // After streaming response complete. Cassette finalization.
    PreClientSend,     // Last chance to modify outbound response.

    // ---- Streaming ----
    OnStreamChunk,     // Per-chunk hook for streaming responses. Special phase — invoked via on_stream_chunk.

    // ---- Error path ----
    OnError,           // Request failed; plugins clean up. Reservations released.
}
```

### Phase ordering rules

1. **Within a phase, plugins run in chain order** (from config).
2. **PreAuth runs before PostAuth runs before PreRoute** — phases are strictly ordered.
3. **Response phases run in reverse chain order** (last-in, first-out, like a stack). So if plugin order is A → B → C in the request, response is C → B → A.
4. **OnError runs in reverse chain order** for all plugins that ran on_request before the failure point.

### Why phases instead of pre/post on every method

- **Granularity**: a plugin might want to run at PostAuth but not PreRoute. Pre/post would force "all or nothing" or extra branching.
- **Composition**: declaring `phases()` once is cleaner than implementing five no-op methods.
- **Ordering**: the chain assembler can sort plugins by phase, then by config order, deterministically.

---

## Request context

The shape every plugin reads from and (sometimes) writes to.

```rust
pub struct RequestCtx<'a> {
    // ---- Authoritative identity (auth_source) ----
    pub identity: Identity,

    // ---- Request data ----
    pub request: RequestData,

    // ---- Tag layer (mix of auth_source, request_source, gateway_source) ----
    pub tags: TagMap,

    // ---- Plugin-shared state ----
    /// Plugins can write here for downstream plugins to read.
    /// Example: budget plugin writes `budget.reserved` for on_error and on_response.
    pub plugin_state: PluginStateMap,

    // ---- Routing decisions (populated by routing plugin) ----
    pub routing: Option<RoutingDecision>,

    // ---- Framework capabilities ----
    pub state_backend: &'a Arc<dyn StateBackend>,
    pub cel: &'a Arc<CelEvaluator>,
    pub audit: &'a Arc<dyn AuditEmitter>,
    pub telemetry: &'a Arc<dyn TelemetryEmitter>,
    pub spend_ledger: &'a Arc<dyn SpendLedger>,
    pub pricing: &'a Arc<dyn PricingProvider>,

    // ---- Metadata ----
    pub request_id: RequestId,
    pub trace_id: TraceId,
    pub timestamp: SystemTime,

    // ---- Helpers ----
    // (methods for common operations: build eval_context for CEL, look up tags by source, etc.)
}

pub struct Identity {
    pub tenant_id: TenantId,
    pub org_id: OrgId,
    pub team_id: Option<TeamId>,
    pub user_id: Option<UserId>,
    pub app_id: Option<AppId>,
    pub virtual_key_id: VirtualKeyId,
    pub auth_method: AuthMethod,  // ApiKey, JWT, mTLS, etc.
}

pub struct RequestData {
    pub method: HttpMethod,
    pub path: String,
    pub headers: HeaderMap,
    pub body: RequestBody,        // could be lazy/streaming
    pub remote_addr: SocketAddr,
}

pub struct TagMap {
    auth_source: HashMap<String, String>,     // bound to virtual key
    request_source: HashMap<String, String>,  // from request header/body
    gateway_source: HashMap<String, String>,  // server-derived (tz:* namespace)
}

impl TagMap {
    /// Returns all tags merged (gateway > auth > request precedence).
    pub fn merged(&self) -> HashMap<String, String> { /* ... */ }

    /// Returns only auth-sourced tags. Use for enforcement decisions.
    pub fn trusted(&self) -> &HashMap<String, String> { &self.auth_source }

    pub fn get(&self, key: &str, source: TagSource) -> Option<&str> { /* ... */ }
}

pub enum TagSource {
    Any,
    AuthOnly,
    RequestOnly,
    GatewayOnly,
}
```

### Plugin-shared state

A small typed map for plugins to communicate. Example: the budget plugin writes `budget.reserved` in pre-request; reads it in post-response.

```rust
pub struct PluginStateMap {
    inner: HashMap<String, PluginValue>,
}

pub enum PluginValue {
    Bool(bool),
    Int(i64),
    F64(f64),
    String(String),
    Bytes(Vec<u8>),
}

impl PluginStateMap {
    pub fn insert<K: Into<String>>(&mut self, key: K, value: PluginValue) { /* ... */ }
    pub fn get(&self, key: &str) -> Option<&PluginValue> { /* ... */ }
}
```

Keys are namespaced by plugin convention (`budget.reserved`, `ratelimit.last_window`, etc.). No formal isolation — plugins trust each other within a tenant.

---

## Decision type

What plugins return from `on_request`, `on_response`, `on_error`.

```rust
pub enum Decision {
    /// Continue to the next plugin in the chain.
    Continue,

    /// Short-circuit the chain. Return this response to the client immediately.
    /// Used for: rate limit exceeded (429), budget exceeded (429), auth failure (401),
    /// guardrail block (400), etc.
    Reject {
        status: u16,
        body: ResponseBody,
        headers: Vec<(String, String)>,
    },

    /// Modify the request and continue. Used for downgrade, rewrite, header injection.
    /// Modifications are applied immediately; subsequent plugins see the modified request.
    Modify(RequestModification),

    /// Async fail this plugin and continue (or stop, depending on policy).
    /// For plugins where partial failure shouldn't kill the request.
    Fail {
        plugin_id: String,
        error: String,
        policy: FailurePolicy,
    },
}

pub enum FailurePolicy {
    /// Skip this plugin, continue chain. Used for non-critical plugins (telemetry, etc.).
    Skip,
    /// Stop the chain and return an error. Used for security-critical plugins.
    Stop,
}

pub enum RequestModification {
    SetModel(String),
    SetHeader { name: String, value: String },
    RemoveHeader(String),
    SetBodyField { path: String, value: serde_json::Value },
    InjectSystemPrompt(String),
    SetTag { key: String, value: String, source: TagSource },
}
```

---

## Streaming hooks

For plugins that inspect/transform streaming chunks (guardrails on output, cassette recording).

```rust
pub struct StreamChunk {
    pub data: bytes::Bytes,
    pub event_type: Option<String>,  // SSE event type
    pub timestamp: SystemTime,
}

pub enum StreamDecision {
    /// Pass the chunk through unchanged.
    Continue,

    /// Replace the chunk's data.
    Modify(bytes::Bytes),

    /// Terminate the stream. Used by guardrails detecting violations mid-stream.
    Terminate {
        reason: String,
        send_final_chunk: Option<bytes::Bytes>,
    },

    /// Drop the chunk silently and continue.
    Drop,
}
```

Streaming hooks are special: they run on the streaming path, can be called hundreds of times per response, must be fast (microseconds per chunk). Plugins that don't override `on_stream_chunk` are not invoked on stream chunks — there's no overhead for plugins that don't care about streaming.

---

## Plugin configuration

```rust
pub struct PluginConfig {
    raw: serde_yaml::Value,
}

impl PluginConfig {
    /// Parse the raw config into a typed struct.
    /// Plugins call this in `configure()` with their own config type.
    pub fn parse<T: serde::de::DeserializeOwned>(&self) -> Result<T, ConfigError> {
        serde_yaml::from_value(self.raw.clone()).map_err(ConfigError::from)
    }
}
```

Each plugin defines its own config struct. Example:

```rust
#[derive(Debug, serde::Deserialize)]
struct RateLimitConfig {
    pub fail_mode: FailMode,
    pub rules: Vec<RateLimitRuleConfig>,
}

#[derive(Debug, serde::Deserialize)]
struct RateLimitRuleConfig {
    pub name: String,
    pub scope_key: String,         // CEL source — compiled in configure()
    pub applies_when: String,      // CEL source
    pub window: humantime::Duration,
    pub limit: String,             // CEL source
    pub cost_function: Option<String>,
    pub on_exceeded: ExceedAction,
}
```

CEL expressions arrive as strings in config; the plugin compiles them in `configure()` using `ctx.cel.compile(&source)?`. Compilation errors fail config-load loudly with line numbers. Plugins should never compile CEL at request time.

---

## Plugin dependencies — what `PluginDeps` carries

```rust
pub struct PluginDeps {
    pub state_backend: Arc<dyn StateBackend>,
    pub cel: Arc<CelEvaluator>,
    pub audit: Arc<dyn AuditEmitter>,
    pub telemetry: Arc<dyn TelemetryEmitter>,
    pub spend_ledger: Arc<dyn SpendLedger>,
    pub pricing: Arc<dyn PricingProvider>,
    pub config_watcher: Arc<dyn ConfigWatcher>,  // for hot-reload signaling
}
```

Each plugin keeps Arcs to the capabilities it needs (stashed in its struct). On hot reload, capabilities may be re-injected.

---

## Capabilities — the framework services plugins consume

Capabilities are traits the framework provides. Plugins consume them via the request context (per-request access) or via `PluginDeps` (held in plugin state).

Capabilities in v2.0:

| Capability | Trait | What it provides |
|---|---|---|
| State backend | `StateBackend` | Counters, K/V, pub/sub |
| CEL evaluator | `CelEvaluator` | Expression compilation and evaluation |
| Audit emitter | `AuditEmitter` | Tamper-evident audit log writes |
| Telemetry emitter | `TelemetryEmitter` | OTel spans and metrics |
| Spend ledger | `SpendLedger` | Canonical spend record (writes + queries) |
| Pricing provider | `PricingProvider` | Versioned $/token lookup |
| Config watcher | `ConfigWatcher` | Hot-reload signaling |

Capabilities aren't plugins per se — they're framework services. Their *implementations* might be Tier 2 plugins (e.g., the `RedisStateBackend` is a plugin that registers itself as the state backend), but the *consumption* is uniform via the trait.

This is the distinction we landed in earlier discussion: capabilities are services exposed to plugins; some plugins *provide* capabilities, most plugins *consume* them.

---

## Object safety considerations

For the trait to be usable as `Arc<dyn Plugin>`, it must be object-safe. The current shape is — every method has `&self`, no generics, no `Self` returns. A few things to be careful about as the trait evolves:

- **`async_trait` macro adds Pin/Box.** This is fine for v2.0; native `async fn` in traits is stable but has dyn-compat limitations. Track the Rust roadmap and migrate when fully stable.
- **No generic capabilities.** Capabilities are `Arc<dyn Trait>` references, not generics. Plugins can't be parametric on capability type.
- **Concrete config type via downcast.** Plugins parse their own config; the trait doesn't know about specific config types.
- **No `where Self: Sized` bounds on important methods.** Those make the method uncallable via the trait object.

---

## Plugin registration and chain assembly

```rust
pub struct PluginRegistry {
    /// Factory functions for each known plugin ID.
    factories: HashMap<String, Box<dyn PluginFactory>>,
    /// Currently-loaded plugins, indexed by ID.
    loaded: Arc<RwLock<HashMap<String, Arc<dyn Plugin>>>>,
}

pub trait PluginFactory: Send + Sync + 'static {
    fn id(&self) -> &str;
    fn create(&self) -> Box<dyn Plugin>;
}

impl PluginRegistry {
    /// Register a plugin factory. Called at startup for in-tree plugins,
    /// and on dynamic load for Tier 3a plugins.
    pub fn register(&mut self, factory: Box<dyn PluginFactory>);

    /// Load and configure a plugin from config.
    pub async fn load(&mut self, id: &str, cfg: PluginConfig, deps: PluginDeps) -> Result<(), LoadError>;

    /// Build the request-phase chain from the currently-loaded plugins.
    /// Plugins are sorted by phase, then by chain order from config.
    pub fn build_chain(&self) -> PluginChain;
}

pub struct PluginChain {
    by_phase: HashMap<Phase, Vec<Arc<dyn Plugin>>>,
}

impl PluginChain {
    pub async fn run_request_phase(&self, phase: Phase, ctx: &mut RequestCtx<'_>) -> Decision {
        for plugin in self.by_phase.get(&phase).unwrap_or(&vec![]) {
            match plugin.on_request(ctx, phase).await {
                Decision::Continue => continue,
                other => return other,
            }
        }
        Decision::Continue
    }
}
```

### Chain order in config

```yaml
plugin_chain:
  - identity.standard         # core, mandatory, always first
  - ratelimit.standard
  - budget.hierarchical
  - guardrails.pii
  - routing.standard           # core, mandatory
  - cache.exact_match
```

Order matters within a phase. The chain assembler validates: required core plugins are present and ordered correctly; phases are honored; capability requirements are satisfied.

---

## Hot reload

On config change:

1. Build a new chain in parallel using the new config and current registry
2. For each plugin in the new chain: call `configure()` with new config (plugin updates internal state in place)
3. For each plugin removed from the chain: call `shutdown()` after final reference drops
4. Atomic swap: the `Arc<PluginChain>` reference is replaced; new requests use the new chain; in-flight requests finish on the old chain (held alive by their `Arc` reference)
5. Old chain is dropped after the last in-flight request completes

This works because plugins are `Arc<dyn Plugin>` — the new chain can share plugin instances with the old chain where the plugin is in both, and only new plugin instances need to be created. The hot-reload mechanism for the plugin chain is the same as for the rest of the gateway (per §7.4.5 of the reference doc).

### Streaming requests during reload

A streaming response that started under chain v1 finishes on chain v1 — its plugin references are stable. The new chain v2 is used for new requests only. This is why plugin references must be `Arc<dyn Plugin>`, not borrowed.

---

## Testing patterns

The trait design supports testing in isolation. Patterns:

```rust
#[tokio::test]
async fn rate_limit_blocks_at_threshold() {
    let backend = Arc::new(InMemoryStateBackend::new());
    let cel = Arc::new(CelEvaluator::new());
    let deps = PluginDeps::with_mocks(backend.clone(), cel.clone());

    let mut plugin = RateLimitPlugin::new();
    let cfg = PluginConfig::from_yaml(r#"
        fail_mode: fail_open
        rules:
          - name: test_rule
            scope_key: 'identity.user_id'
            applies_when: 'true'
            window: 1m
            limit: 3
            on_exceeded: block
    "#);
    plugin.configure(cfg, deps).await.unwrap();

    // First 3 requests pass
    for _ in 0..3 {
        let mut ctx = RequestCtx::test_fixture()
            .with_identity(Identity::test_user("alice"));
        let decision = plugin.on_request(&mut ctx, Phase::PostAuth).await;
        assert!(matches!(decision, Decision::Continue));
    }

    // 4th request blocked
    let mut ctx = RequestCtx::test_fixture()
        .with_identity(Identity::test_user("alice"));
    let decision = plugin.on_request(&mut ctx, Phase::PostAuth).await;
    assert!(matches!(decision, Decision::Reject { status: 429, .. }));
}
```

Patterns established:

- **`InMemoryStateBackend`** doubles as a test fixture — same trait, no Redis needed.
- **`PluginDeps::with_mocks(...)`** convenience constructor for tests.
- **`RequestCtx::test_fixture()`** builder for synthesizing request contexts.
- **`Identity::test_user(...)`** etc., for common identity fixtures.

Plugins should be unit-testable without a running gateway. Integration tests run the full chain against a fake upstream.

---

## Tier 3 compatibility

The trait must work for plugins loaded dynamically (Tier 3a `.so` files, Tier 3b WASM). What's required:

**For Tier 3a (dynamic libraries):**
- Trait is object-safe ✓
- All input/output types are serializable (`RequestCtx`, `Decision`, etc.)
- ABI stability: use `abi_stable` crate types for cross-boundary structs
- A C-ABI factory function the loader can call: `extern "C" fn create_plugin() -> Box<dyn Plugin>`

**For Tier 3b (WASM, v2.1):**
- All inputs/outputs serializable to WIT-compatible types
- Capabilities exposed via host calls (not direct Rust trait references)
- The proxy-wasm ABI is the wire format; our adapter translates between our `Plugin` trait and proxy-wasm callbacks

The shape established now (in v2.0) is what Tier 3 builds on later. Critical: don't add anything to the trait that *can't* cross these boundaries. Anything that's host-only (direct Rust references, non-serializable types) becomes a hidden Tier 1/2 capability rather than part of the public trait.

---

## Implementation order (rough)

If starting from zero:

1. **`Plugin` trait + `Phase` enum + `Decision` enum + `RequestCtx` skeleton.** Pure types, no behavior. ~1-2 days.
2. **`PluginRegistry` and chain assembly.** Without dynamic loading — just compile-time registration. ~2-3 days.
3. **Capability traits and stub implementations** (`StateBackend`, `CelEvaluator`, etc.) wired up. ~2 days.
4. **Three trivial plugins** (no-op identity, no-op router, no-op telemetry) to prove chain composition end-to-end. ~1-2 days.
5. **Hot reload mechanism** for the chain. Build new chain in parallel, atomic swap, in-flight tolerance. ~3-4 days.
6. **Test fixtures** (`InMemoryStateBackend`, `RequestCtx::test_fixture()`, etc.). ~2 days.
7. **Property tests** for chain composition (ordering correctness, phase semantics, response-reversal). ~2-3 days.
8. **First real plugin** (rate limit per `tensorzero-v2-ratelimit-impl-summary.md`). ~2 weeks.

Total to "trait spec locked + first real plugin running": ~4 weeks for one engineer. After that, subsequent plugins are much faster because patterns are established.

---

## What this implementation locks in

The plugin trait shape is the most propagating decision in v2. Every later plugin inherits it. Specifically:

- **Phase model.** Adding phases later is hard; removing them is harder. The set above should cover everything we anticipate.
- **`RequestCtx` shape.** Adding fields is cheap; changing semantics is expensive. The auth_source/request_source/gateway_source split for tags is one such commitment.
- **`Decision` variants.** Adding new actions later requires every plugin to handle them. The set above is conservative.
- **`PluginDeps` capabilities.** Each capability listed here is committed for v2.0. Adding more later is fine; removing them breaks plugins.
- **Test patterns.** The test fixture conventions we establish here are what plugin authors will copy. Make them good.

The deeper commitment: **the trait must remain stable across the v2.x line.** Customers writing Tier 3 plugins in v2.1+ rely on the trait staying compatible. Breaking changes here mean breaking every customer plugin. Bake in extension points (default methods, `#[non_exhaustive]` enums, version negotiation) where you anticipate future change.

---

## Things to watch for during implementation

- **`async_trait` adds boxing overhead.** For hot-path plugins this can show up in profiles. Acceptable for v2.0; revisit if native `async fn in trait` with dyn compat stabilizes.
- **Lifetime annotations on `RequestCtx<'a>` propagate through all plugin methods.** Be careful that capability references inside the context outlive the request but don't infect plugin internals.
- **`PluginStateMap` is untyped.** A typo in a key silently fails. Consider a `typestate` pattern or symbol table for known plugin state keys. Trade-off: more ceremony for type safety.
- **`Decision::Modify` is order-sensitive.** If plugin A modifies the model, plugin B sees the new model. Document the visibility rules clearly.
- **Streaming hooks can be invoked from a different task than `on_request`.** Don't assume thread-local state; everything goes through `RequestCtx`.
- **`on_error` must be idempotent.** It might be invoked multiple times if multiple plugins fail.
- **Hot reload of a plugin while it has in-flight requests requires the plugin to be `Send + Sync` such that the new instance can be added to the chain without waiting for old requests.** Standard Arc semantics handle this; just ensure plugins don't have hidden non-Send state.
- **CEL compilation in `configure()` can be slow.** If config has hundreds of expressions, compilation dominates startup time. Consider parallelizing compilation per plugin.
- **The trait's default methods (`on_response`, `on_error`, `on_stream_chunk`) returning `Continue` is the right default but easy to forget about.** Plugins that need to act on these phases must override.
- **`fn id(&self) -> &str` returning `&str` means plugins must have a `'static str` literal or hold a `String` and return `&self.id`. Document the convention.**

---

## Open questions to resolve before locking the spec

- **Phase granularity.** 8-12 phases or fewer? The list above has 11; can be trimmed if some are redundant.
- **`PluginValue` type set.** Bool/Int/F64/String/Bytes is minimal. Should it include nested structures, lists, JSON values? Trade-off: flexibility vs. type discipline.
- **Generic-by-runtime dispatch for capabilities.** Should `RequestCtx` expose capabilities as `Box<dyn Trait>` (current sketch) or as `&dyn Trait` (slightly cheaper)? Trade-off: ergonomics vs. allocation.
- **Plugin error types.** A `PluginError` enum that all plugins map into, or per-plugin error types? Currently leaning toward a common enum with a `Custom(Box<dyn Error>)` variant.
- **Should plugins be able to add or remove themselves from the chain at runtime?** (E.g., self-disable on persistent failure.) Probably no in v2.0; framework-driven disable on policy.
- **Plugin metrics.** Should the framework auto-emit metrics for every plugin invocation (latency, decision counts), or should plugins emit their own? Probably both: framework auto-emits basics; plugins emit domain-specific.
- **CEL caching.** Compiled expressions cached per plugin instance, or globally? Globally is more efficient but requires careful invalidation on config change. Probably per-plugin for v2.0.

---

## TL;DR

- The `Plugin` trait is small (~10 methods, most with defaults), object-safe, async, `Send + Sync + 'static`.
- Phases enumerate the lifecycle points; plugins declare which phases they participate in.
- `RequestCtx` carries identity, request data, three-sourced tags, plugin-shared state, and framework capabilities.
- `Decision` returns: Continue, Reject, Modify, or Fail.
- Plugins are loaded by a `PluginRegistry`; the chain is built per config order, sorted by phase.
- Hot reload via atomic swap of `Arc<PluginChain>`.
- Designed for object safety (works for Tier 3 dynamic plugins) without burdening Tier 1/2.
- Implementation: ~4 weeks for one engineer to get trait + registry + chain + hot reload + first real plugin working end-to-end.
- This is the foundation. Get it right; everything else builds on it.
