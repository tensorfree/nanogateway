# Adding a feature

This is the contributor walkthrough for the current spike architecture.

The rule is simple:

> A product feature should land as a plugin, service, provider, wire adapter, or scenario.
> It should not require reopening the core orchestration model.

In this crate, Rust still needs a `pub mod my_plugin;` line so the module is compiled.
That is packaging. The architectural test is stricter: no edits under `src/core/`, no
central constructor `match`, no new closed core enum variant unless the change is a
deliberate foundational mechanism documented in `CORE.md`.

## What a plugin is

A plugin is a module under `src/plugins/` that self-registers with the link-time
registry:

```rust
pub fn register(r: &mut crate::plugins::PluginRegistry) {
    r.register("my-plugin", build, fingerprint);
}

inventory::submit! { crate::plugins::PluginRegistrar(register) }
```

The builder receives `PluginDeps` and returns `PluginParts`.

`PluginParts` is the plugin's contribution across the gateway planes:

| Contribution | Use |
| --- | --- |
| `middlewares` | pre/post decision logic: read `ActionContext`, return `Action` values |
| `effectors` | fulfill shortcut terminals such as cassette/cache hits |
| `routes` | plugin-owned management HTTP routes |
| `response_transformers` | rewrite the answer before delivery |
| `selectors` | choose a winner among fan-out candidates |
| `routing` | produce a route plan: single, sequential fallback, or fan-out |

Most plugins contribute only one middleware. Some are pure routing strategies
(`fallback`, `fanout`). Some contribute a control-plane route (`apikey`). Some expose
a response-side plane (`translate`, `sanitize`) or selector (`fanout`).

## Adding a middleware plugin

Use this shape for a simple feature such as a request guard:

```rust
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;

use crate::core::runtime::action::{Action, ActionKind, ReactiveAction};
use crate::core::runtime::context::ActionContext;
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;
use crate::domain::names::{Reason, StatusCode};

struct MyGuard {
    max_body_bytes: usize,
}

#[async_trait]
impl Middleware for MyGuard {
    fn name(&self) -> &'static str { "my-guard" }
    fn stage(&self) -> Stage { Stage::INGRESS }
    fn surface(&self) -> Surface { Surface::Action }
    fn category(&self) -> Category { Category::Policy }

    async fn run(&self, ctx: &ActionContext) -> Result<Vec<Action>> {
        let Some(req) = ctx.request.as_ref() else { return Ok(vec![]) };
        if req.body.0.len() <= self.max_body_bytes {
            return Ok(vec![]);
        }
        Ok(vec![Action::gateway(
            ActionKind::Reactive(ReactiveAction::Reject {
                status: StatusCode(413),
                reason: Reason::new("request body too large"),
            }),
            "my-guard",
        )])
    }
}

#[derive(Debug, serde::Deserialize)]
struct MyGuardConfig {
    max_body_bytes: usize,
}

pub fn register(r: &mut crate::plugins::PluginRegistry) {
    r.register(
        "my-guard",
        |deps| {
            let cfg: MyGuardConfig = deps
                .plugin_config("my-guard")?
                .ok_or_else(|| anyhow::anyhow!("[plugins.my-guard] requires `max_body_bytes`"))?;
            Ok(crate::plugins::PluginParts::middleware(Arc::new(MyGuard {
                max_body_bytes: cfg.max_body_bytes,
            })))
        },
        |cfg| {
            serde_json::to_string(
                &cfg.plugins.get(&crate::domain::names::PluginName::new("my-guard")),
            )
            .unwrap_or_default()
        },
    );
}

inventory::submit! { crate::plugins::PluginRegistrar(register) }
```

Then add the single crate-local module line:

```rust
pub mod my_guard;
```

Enable it by presence:

```toml
[plugins.my-guard]
max_body_bytes = 65536
```

No `enable = true`, no global ordered list. The configured block makes the plugin active.

## Middleware rules

Each middleware declares:

- `stage()` - the lifecycle position. `Stage` is an open integer axis with named constants.
- `provides()` / `requires()` - capability edges. The composer topologically orders the chain and fails fast when a required capability is missing.
- `surface()` - `Action` may block; `Observability` must not block the call.
- `category()` - operator-facing behavior class, such as `Policy`, `Enrichment`, `Transform`, `Effect`, or `Observability`.
- `reads()` - core information sources the middleware consumes.
- `applies_to_route()` - build-time route scoping.
- `applies_to_call()` - per-call refinement after the context is known.

Feature-specific state does not become a new `ContextUpdate` or `SourceKind`.
Define a value type, implement `ContextValue`, and put it through
`ContextUpdate::Extension`.

```rust
#[derive(Debug, Clone, serde::Serialize)]
struct MyValue {
    score: u32,
}

impl crate::core::runtime::context::ContextValue for MyValue {
    fn kind(&self) -> &'static str { "my-plugin.value/v1" }
    fn to_json(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
    }
    fn as_any(&self) -> &dyn std::any::Any { self }
}
```

The kind name is an ownership claim. A type under `src/core/` uses `core.*`; a plugin
value uses the plugin's namespace, such as `usage.value/v1`, `pricing.cost`, or
`tags.value/v1`.

## Config

The framework stores plugin config as opaque YAML values. The plugin reads only its
own slice:

```rust
let cfg: MyConfig = deps
    .plugin_config("my-plugin")?
    .ok_or_else(|| anyhow::anyhow!("[plugins.my-plugin] is required"))?;
```

Bad config fails at build. Request handling should not discover malformed plugin config.

Each plugin also declares a fingerprint:

```rust
|cfg| serde_json::to_string(&cfg.plugins.get(&PluginName::new("my-plugin"))).unwrap_or_default()
```

The gateway compares fingerprints across hot reloads. If the fingerprint is unchanged,
the plugin instance is reused with its state. If it changes, only that plugin is rebuilt.
Include every config input the plugin consumes. Over-broad is safe; too narrow can reuse
stale state.

## Services

Stateful backends live behind typed services in `Services`.

The composition root inserts services once per generation. Plugins fetch them by type:

```rust
let resolver = deps.services.require::<crate::providers::ProviderResolver>()?;
```

If a trait object is needed, wrap it in a concrete handle owned by the feature, then
store that handle in `Services`. Do not add fields to a shared dependency struct for a
new plugin's backend.

This is how the spike keeps source independence: file config, GitOps, Postgres, Redis,
OTEL sinks, credential stores, and cassette stores are all backend choices behind ports,
not facts the gateway core consumes directly.

## Routing strategies

Routing is not a middleware when it needs live routing state. A routing plugin contributes
a `RoutingStrategy`, receives a scoped `RoutingView`, and returns a `RoutePlan`.

Use this for:

- sequential fallback
- fan-out
- future health/cost/load-aware routing
- circuit breakers or traffic policy

The plugin produces a value. The dispatch kernel owns the bounded loop, concurrent fan-out,
attempt accounting, and the guarantee that every candidate re-runs the full pipeline.

## Response transformers and selectors

Use `ResponseTransformer` when the client-visible answer changes before delivery:

- translation serializes the upstream answer back into the client's wire format
- sanitize redacts PII

Use `Selector` when several completed fan-out candidates must become one answer:

- deterministic longest-answer selector in the spike
- future LLM judge as a managed sub-call through the dispatch kernel

Neither should dial an upstream directly. Provider calls go through the dispatch kernel.

## Control-plane routes

A plugin can contribute management routes with `RouteBundle`.

Example shape:

```rust
PluginParts {
    routes: vec![RouteBundle { prefix, router }],
    ..Default::default()
}
```

The server mounts plugin routes beside the proxy fallback. Handlers should be thin:
extract input, call one service method, map the result to HTTP. Authentication and
authorization should reuse the same `AuthService` / `AuthzEngine` vocabulary as data-plane
traffic, with a management target such as `Management { resource, action }`.

## Wire formats and providers

A new provider or wire format is not a middleware feature.

Add a provider when the gateway needs a new upstream identity: host, route projection,
credential scheme, default wire format, and model/tool catalog. Provider identity is code;
config mounts or selects it.

Add a wire adapter when the gateway needs to understand an encoding:

- `extract_model`
- `parse_request` / `serialize_request`
- `parse_response` / `serialize_response`
- `extract_usage`

The middle of the gateway works over domain values such as `Target`, `UnifiedCall`,
`TranslationVerdict`, and plugin-owned extensions. It should not grow provider-specific
branches.

## Testing a feature

Prefer chapter-style tests:

- inline TOML config
- inline scenario YAML
- `decide` for plan/chain/action assertions
- `execute` for served bytes, forward attempts, and post-effect extensions
- cassettes when a real answer matters
- unit tests for pure services, parsers, stores, and adapters

The scenario harness is intentionally generic. New plugin output is asserted as:

```yaml
expect:
  extension:
    kind: "my-plugin.value/v1"
    value: { score: 42 }
```

If a new plugin requires a new harness field, treat that as an architecture smell unless
the field is a genuinely generic testing primitive.

## Checklist

- New plugin file under `src/plugins/`.
- One `pub mod` packaging line.
- `register` + `inventory::submit!`.
- Typed config read via `deps.plugin_config`.
- Fingerprint includes every config input consumed by the plugin.
- Shared state fetched through `Services`, not a new global field.
- Feature state uses `ContextUpdate::Extension` with a plugin-owned `ContextValue::kind`.
- Ordering uses plugin-owned capability strings unless the capability is truly core.
- No edits under `src/core/` for ordinary features.
- Scenario tests prove the behavior from the outside of the gateway.
