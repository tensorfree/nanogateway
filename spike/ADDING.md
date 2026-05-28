# Adding a new feature — the additivity walkthrough

The architectural test: *adding a new feature should be **N files created, 1–2 lines edited in a registry, zero existing files modified**.* This doc shows it concretely.

If a change ever requires editing more than a registry, the bounded contexts are wrong. Treat that as an architectural smell, not a normal day.

## Contents

1. [Adding a new Layer (Middleware)](#1-adding-a-new-layer-middleware)
2. [Adding a new Wire Format adapter](#2-adding-a-new-wire-format-adapter)
3. [Adding a scenario](#3-adding-a-scenario)
4. [Adding per-plugin config](#4-adding-per-plugin-config)
5. [Where does routing config come from?](#5-where-does-routing-config-come-from)
6. [What if my Layer needs cross-call state?](#6-what-if-my-layer-needs-cross-call-state)
7. [Architectural FAQ](#7-architectural-faq)

---

## 1. Adding a new Layer (Middleware)

Suppose you want to add **PII redaction** — a Middleware that scans the request body for PII and replaces matches with `[REDACTED]` before dispatch.

### Files created (1)

**`src/layers/pii_redact.rs`** (~80 lines):

```rust
//! PII Redaction Layer — scans UnifiedCall message contents and replaces
//! detected PII with [REDACTED] before dispatch.

use std::sync::Arc;
use async_trait::async_trait;
use serde::Deserialize;

use crate::pipeline::action::{Action, ActionKind, ContextUpdate, DelegationSource, ReactiveAction};
use crate::pipeline::context::{ActionContext, SourceKind};
use crate::pipeline::layer::{Capability, Layer};
use crate::pipeline::middleware::{Middleware, Surface};
use crate::pipeline::stage::Stage;

#[derive(Debug, Clone, Deserialize, Default)]
pub struct PiiRedactConfig {
    #[serde(default)]
    pub patterns: Vec<String>,  // e.g. ["\\b\\d{3}-\\d{2}-\\d{4}\\b"] for SSN
}

pub struct PiiRedactLayer {
    pub config: PiiRedactConfig,
}

impl Layer for PiiRedactLayer {
    fn name(&self) -> &'static str { "pii-redact" }
    fn provides(&self) -> Vec<Capability> { vec![] }
    fn requires(&self) -> Vec<Capability> { vec![Capability::UNIFIED_CALL_READY] }
    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        vec![Arc::new(PiiRedactMiddleware { config: self.config.clone() })]
    }
}

struct PiiRedactMiddleware { config: PiiRedactConfig }

#[async_trait]
impl Middleware for PiiRedactMiddleware {
    fn name(&self) -> &'static str { "pii-redact" }
    fn stage(&self) -> Stage { Stage::Translate }  // Stage 7 — before dispatch
    fn surface(&self) -> Surface { Surface::Action }
    fn reads(&self) -> &'static [SourceKind] { &[SourceKind::UnifiedCall] }

    async fn run(&self, ctx: &ActionContext) -> anyhow::Result<Vec<Action>> {
        let call = ctx.unified_call.as_ref().expect("unified-call declared");
        let mut redacted = call.clone();
        for message in &mut redacted.messages {
            for pattern in &self.config.patterns {
                // (regex impl omitted; spike-shape)
                message.content = message.content.replace(pattern, "[REDACTED]");
            }
        }
        Ok(vec![Action {
            kind: ActionKind::Reactive(ReactiveAction::RewriteCall(redacted)),
            delegation_source: DelegationSource::gateway_default("pii-redact.default"),
            middleware: "pii-redact",
        }])
    }
}
```

### Files edited (2)

**`src/layers/mod.rs`** — add `pub mod pii_redact;` + one `instantiate` arm:

```rust
pub mod pii_redact;  // <-- new module
// ...
"pii-redact" => {
    let config: pii_redact::PiiRedactConfig =
        deps.plugin_config("pii-redact")?.unwrap_or_default();
    Ok(Arc::new(pii_redact::PiiRedactLayer { config }))
}
```

**`config.yaml`** — opt into the Layer + supply per-Layer config:

```yaml
layers:
  - ...
  - pii-redact   # <-- enable

plugins:
  pii-redact:
    patterns:
      - "\\b\\d{3}-\\d{2}-\\d{4}\\b"   # SSN
      - "\\b[A-Z0-9._%+-]+@[A-Z0-9.-]+\\.[A-Z]{2,}\\b"  # email (case-insensitive)
```

### Files unchanged

Everything else. The `Pipeline`, `Composer`, every other Layer, the audit envelope shape, the DAG resolver — none of it knows PII redaction exists. It's pure addition.

### Test the new Layer

Add a `#[cfg(test)] mod tests` at the bottom of `pii_redact.rs`:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::test_fixtures::{llm_target, synthetic_context};

    #[tokio::test]
    async fn redacts_ssn() {
        let mut ctx = synthetic_context(llm_target("claude@anthropic"));
        ctx.unified_call.as_mut().unwrap().messages[0].content =
            "my SSN is 123-45-6789".into();
        let mw = PiiRedactMiddleware {
            config: PiiRedactConfig { patterns: vec!["123-45-6789".into()] },
        };
        let actions = mw.run(&ctx).await.unwrap();
        // ... assert RewriteCall contains [REDACTED]
    }
}
```

`cargo test pii_redact` — the test runs in isolation, no other Middleware involved.

---

## 2. Adding a new Wire Format adapter

Suppose Google ships a new vendor format `Google GenerateContent`. To make the gateway speak it:

### Files created (1)

**`src/wire/google.rs`** — implement `WireFormatAdapter` exactly like `anthropic.rs` or `openai.rs`. Methods: `parse_request`, `serialize_request`, `parse_response`, `serialize_response`. Each one handles vendor JSON ↔ `UnifiedCall` / `UnifiedResponse`.

### Files edited (1)

**`src/wire/mod.rs`**:

```rust
pub mod google;  // <-- new module

pub fn default_registry() -> WireFormatRegistry {
    let mut r = WireFormatRegistry::new();
    r.register(Arc::new(anthropic::AnthropicMessages::new()));
    r.register(Arc::new(openai::OpenAiChatCompletions::new()));
    r.register(Arc::new(passthrough::Passthrough::new()));
    r.register(Arc::new(google::GoogleGenerateContent::new()));  // <-- one line
    r
}
```

### Files unchanged

Every Middleware, the Pipeline, the Composer. The new adapter is data-shaped — it slots into the registry as a value.

**Why this is the additivity test:** the Pipeline operates on `UnifiedCall` / `UnifiedResponse`. Wire format conversion happens at the *boundary*. A new vendor format adds one adapter; nothing in the middle of the call lifecycle knows about it.

---

## 3. Adding a scenario

Pure data — no code change.

### Files created (1)

**`scenarios/08-google-vertex-llm.yaml`**:

```yaml
name: google-vertex-llm
description: |
  Demonstrates the Google adapter end-to-end. (Requires the google Layer
  from §2 to be in config.)

given:
  route: /v1/llm
  identity:
    id: alice@bigcorp
    account_type: user
    tenant: bigcorp
    memberships: [foo-dev]
    max_scope: { permissions: ["*"] }
  tenant: { id: bigcorp, name: BigCorp }
  workspace: { id: foo-dev, kind: project }
  target:
    kind: llm
    deployment: gemini-2.5-pro@vertex
  call:
    kind: llm-inference
    model: gemini-2.5-pro
    messages:
      - role: user
        content: "ping"

expect:
  status: 200
  middlewares_fired:
    - rate-limit
    - authorize
    - dispatch-llm
    - audit-emit
```

### Files unchanged

Everything. `cargo run` picks up scenarios from `scenarios/` automatically.

---

## 4. Adding per-plugin config

The architecture: **each Layer owns its config shape**.

### How it works

The framework's `ConfigSnapshot.plugins` field is `HashMap<LayerName, serde_yaml::Value>` — opaque YAML at the framework layer. Each Layer reads its own slice via `LayerDeps::plugin_config::<MyConfig>("layer-name")`, which deserializes the slice into a typed Rust struct.

### Concretely

In your Layer file (`src/layers/my_layer.rs`):

```rust
#[derive(Debug, Clone, Deserialize, Default)]
pub struct MyLayerConfig {
    pub threshold: u32,
    pub allowlist: Vec<String>,
}

pub struct MyLayer {
    pub config: MyLayerConfig,
}
```

In `src/layers/mod.rs::instantiate`:

```rust
"my-layer" => {
    let config: my_layer::MyLayerConfig =
        deps.plugin_config("my-layer")?.unwrap_or_default();
    Ok(Arc::new(my_layer::MyLayer { config }))
}
```

In `config.yaml`:

```yaml
plugins:
  my-layer:
    threshold: 100
    allowlist:
      - foo
      - bar
```

### Properties

- **Strongly typed at the consumer** — `MyLayerConfig` is a real Rust struct; fields are typed; defaults are explicit.
- **Opaque at the framework layer** — `ConfigSnapshot` doesn't know `MyLayerConfig` exists. Adding a new Layer with config = zero edits to `ConfigSnapshot`.
- **Fail-fast on bad YAML** — `plugin_config()` returns `Err` if the slice exists but doesn't deserialize. Boot stops.
- **Missing config is `None`** — Layers that opt into config gracefully handle absence (`.unwrap_or_default()` typically).

This is the **additivity property for config**: new plugins add new sections without touching the framework's config types.

---

## 5. Where does routing config come from?

**Routes come from declarative config, NOT from plugins.**

### The model

```yaml
routes:
  - path: /v1/llm
    traffic_shape: llm-call
  - path: /v1/mcp
    traffic_shape: tool-call
```

- `Composer::build` iterates `ConfigSnapshot.routes` at boot.
- For each route, the Composer asks every registered Layer: *"do you apply to this route?"* (via `Layer::applies_to_route(RouteContext) -> bool`).
- The Layers that say yes contribute their Middlewares to the route's composition.

### Plugins volunteer, they don't register

Adding a Layer **never** adds a new route. Adding a route **never** requires a code change. The two axes are independent:

- **New Layer** → `src/layers/my_layer.rs` + `mod.rs` arm + `config.yaml` `layers:` opt-in.
- **New Route** → one YAML entry under `routes:`. No code.

### Why this matters

Routes are surfaces the customer/admin controls. Plugins are capabilities the gateway team / vendor ships. Conflating them (plugins owning routes) is what creates the god-crate — a plugin's removal would force a route to disappear or a stub to remain. Keeping them orthogonal means routes are pure config and plugins are pure code.

### Future extension (not in the spike)

If you want plugins to **provide** admin routes (e.g. VCR's `DELETE /v1/cassettes/{key}` endpoint), the architectural answer is to extend `Layer` with `provides_routes(&self) -> Vec<RouteDefinition>` and have the Composer accumulate. The spike doesn't implement this; the seam (`Composer::build` taking a snapshot) admits it without ripple.

---

## 6. What if my Layer needs cross-call state?

**Lift the state into `LayerDeps`.** Multiple Layers that share state see the same value.

### Existing example: `SessionRegistry`

The spike has two Layers that share `SessionRegistry`:
- `cross-session-cancel-on-tag` (writes via `Imperative::CancelSession`)
- `budget` (reads + writes via fanout cancel)

Both receive the *same* `Arc<SessionRegistry>` from `LayerDeps.session_registry`. The shared registry is constructed once in `main.rs`:

```rust
let session_registry = SessionRegistry::default();
let deps = LayerDeps {
    fixture_store,
    session_registry: session_registry.clone(),  // shared
    plugins: snapshot.plugins.clone(),
};
```

### Adding a new shared dependency

If you need to add (e.g.) a shared `MetricsSink`:

1. Add `pub metrics: Arc<dyn MetricsSink>` to `LayerDeps` (one edit).
2. Construct it in `main.rs` (one edit).
3. Layers that need it reference it via `deps.metrics.clone()` in `instantiate`.

This is the **only place** in the architecture where state crosses Layer boundaries. It's deliberate — the alternative (Middlewares writing to globals, channels, statics) breaks testability + MVCC semantics.

---

## 7. Architectural FAQ

### Q: Can a Layer add a Stage?

**No.** Stages are an *invariant* of the Pipeline (per `behavior.md` → Stage). All traffic shapes use the same Stage sequence; only the Middleware composition at each Stage varies.

If you find yourself wanting a new Stage, you're probably trying to model a new traffic shape. Talk to the team first — adding a Stage is a doc-level change, not a code-level one.

### Q: Can a Layer modify another Layer's behavior?

**No.** Each Layer is independent. The composition mechanism is *opt-in* (`applies_to_route`), not *override*. If two Layers want different behavior on the same call, they're separate Middlewares producing independent Actions; the Executor sees both.

This is the **additivity vs modification** discipline from `properties.md`.

### Q: Can a Layer read another Layer's internal state?

**No** (deliberately). Layers communicate via `ActionContext` (Information Sources) — typed, declared, framework-mediated. Reading another Layer's internal state would create coupling that breaks the per-call-composition property (you couldn't remove a Layer without breaking its consumers).

If two Layers genuinely share state, lift it into `LayerDeps` (§6).

### Q: How does hot-reload survive in-flight calls?

The `WatchedFileConfigProvider` emits a new `ConfigSnapshot`. `Composer::build` produces a *new* `Arc<Composition>` per route. In-flight calls hold their own `Arc` clone from when they entered Stage 0; they keep running on that composition until they complete. Old `Arc<Composition>` is GC'd when no calls reference it.

The structural answer: **`Arc` reference counting IS the MVCC primitive.** No explicit version field; Rust's ownership model handles it.

### Q: What about per-Tenant Pipeline variation?

Currently the spike treats the Composer as Tenant-uniform (one composition per route, regardless of Tenant). The seam for per-Tenant variation is `Composer::refine(base, ctx)` — called at Stages 1–2 after auth context is known. Spike's `refine` is a no-op; real impl would inject per-Tenant Layers (e.g. a `compliance-layer` for HIPAA Tenants only).

This is the architectural test from `properties.md` → "per-Tenant Pipeline composition varies, per-Tenant Layer enablement varies, per-region Data planes vary — without changing the contract."

### Q: Where does authentication code live?

`src/layers/auth_resolve.rs` (Stage 1). It's a Layer like any other — adding a new auth scheme (e.g. SPIFFE workload identity) = new Layer + registry entry. Existing code unchanged.

### Q: Where does authorization code live?

`src/layers/authorize.rs` (Stage 5 pre-dispatch policy). Reads the Cedar-shape rules. Per the v3 docs, authorization is a Policy → Verdict shape; the customer authors Cedar source that compiles to evaluable rules. Spike uses a hardcoded `Vec<PolicyRule>` shape.

### Q: How do I add a new Wire Format kind (not just an adapter)?

Wire Format kinds (`LlmCall`, `ToolCall`, `AgentApi`, `A2aMessage`) are domain types in `src/domain/targets.rs::WireFormatKind`. Adding a new kind = adding a variant to that enum + adding a `Target` variant + adding `Target::key()` arm + adding `TrafficShape` variant.

This *does* touch existing files (the enums). But it's the only place in the architecture where a new domain concept requires editing existing types. The reason: enums are closed; you can't extend them externally in Rust. The compromise: every consumer of these enums gets `#[non_exhaustive]` matching errors when the enum grows, surfacing every place that needs to be updated.

The architectural principle: **adding a new instance of a known kind (a Layer, a Wire Format adapter, a route) is fully additive. Adding a new kind itself is the rare exhaustive change.**

### Q: What if I want a global rate-limit across the gateway?

Per `properties.md` → Multi-Tenancy isolation: *"cross-tenant concerns (global rate limiting, billing rollups) are asynchronous Control plane jobs consuming emitted audit logs, not Middlewares blocking the hot path."*

In other words: don't write a "global rate limit" Middleware. Instead, write a background job that reads the audit stream and emits cap-exceeded signals back to the gateway as config updates. This keeps the hot path Tenant-isolated.
