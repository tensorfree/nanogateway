# `nanogateway-plugin`

The plugin framework for the nanogateway request pipeline. Every Tier 2
extension (rate limiting, caching, VCR, guardrails, audit, ...) implements
the [`Plugin`] trait, runs at one or more named [`Phase`]s, and composes
into a [`PluginChain`] mounted as axum middleware.

## What's in here

| Module | Purpose |
|---|---|
| `plugin` | `Plugin` trait, `Phase`, `Decision` |
| `ctx` | `RequestCtx`, `Identity`, `RequestSnapshot`, `EvalContext` |
| `state` | `StateBackend` trait (counter / KV primitives) |
| `state_memory` | `InMemoryStateBackend` — single-pod default |
| `cel` | `CelEvaluator` — declarative policy expressions over the request |
| `chain` | `PluginChain` + the axum middleware that drives it |

Out-of-tree implementations:

- `nanogateway-plugin-state-redis` — multi-pod / restart-durable state.
- `nanogateway-plugin-ratelimit` — the reference plugin. Read it for a
  worked example that exercises `StateBackend` + `CelEvaluator` together.

## Writing a plugin

Three steps:

### 1. Implement the trait

```rust
use async_trait::async_trait;
use nanogateway_plugin::{Decision, Phase, Plugin, RequestCtx};

pub struct HelloPlugin {
    greeting: String,
}

const PHASES: &[Phase] = &[Phase::PostAuth];

#[async_trait]
impl Plugin for HelloPlugin {
    fn id(&self) -> &str {
        "hello"
    }

    fn phases(&self) -> &[Phase] {
        PHASES
    }

    async fn on_request(&self, ctx: &mut RequestCtx<'_>, _phase: Phase) -> Decision {
        if ctx.request.path == "/hello" {
            Decision::Reject {
                status: http::StatusCode::OK,
                body: format!("{}, world!\n", self.greeting),
                headers: vec![],
            }
        } else {
            Decision::Continue
        }
    }
}
```

That's the whole plugin. ~25 lines, no framework boilerplate.

### 2. Surface a config struct

Plugins are instantiated from a `[plugins.{id}]` TOML section. Define a
serde struct for whatever knobs the plugin exposes:

```rust
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HelloConfig {
    pub greeting: String,
}

impl HelloPlugin {
    pub fn from_config(cfg: HelloConfig) -> Self {
        Self { greeting: cfg.greeting }
    }
}
```

### 3. Register in the binary

The factory dispatch lives in `crates/nanogateway/src/plugins.rs`:

```rust
match id.as_str() {
    "ratelimit_standard" => { /* existing */ }
    "hello" => {
        let cfg: HelloConfig = raw.clone().try_into()?;
        chain.push(Arc::new(HelloPlugin::from_config(cfg)));
    }
    other => return Err(PluginInitError::InvalidConfig { ... }),
}
```

Then in the gateway config:

```toml
[plugins.hello]
greeting = "Hi"
```

`curl http://localhost:3000/hello` returns `Hi, world!`.

## The two capabilities plugins share

Plugins that need state or policy reach into `RequestCtx`:

- **`ctx.state_backend: Arc<dyn StateBackend>`** — atomic counters
  (`incr_by` with TTL-on-create) and small KV. Rate-limit uses this for
  per-key counters; budgets, sessions, and caches will too.
- **`ctx.cel: Arc<CelEvaluator>`** — compile CEL expressions at
  construction time, evaluate them per-request. The evaluator binds four
  variables: `identity`, `request`, `tags`, `state` (plugin-populated).

See `nanogateway-plugin-ratelimit/src/plugin.rs` for the full pattern:
fetch a counter, populate `state.count`, evaluate `limit > state.count`,
act on the result.

## When to evolve the framework, when to stay in your plugin

- **Plugin-specific** behavior → in your plugin crate. Don't touch
  `nanogateway-plugin`.
- **A new request-side phase** (e.g. `PreRoute`, `PreUpstream`) → add to
  `Phase` enum (it's `#[non_exhaustive]`). Existing plugins keep working.
- **Response-side hooks** (capture, mutate the response) → not yet in the
  trait. The VCR plugin will introduce this as an opt-in method with a
  default no-op impl, so existing plugins stay zero-change.
- **A new framework capability** (something every plugin might need) →
  raise it before adding to `RequestCtx`. Most concerns are plugin-local
  and don't belong on the shared surface.

## Conventions

- **`#[non_exhaustive]` on `Phase` and `Decision`** — both can grow
  without breaking downstream `match` arms.
- **`Send + Sync + 'static`** — plugins are constructed once at startup
  and shared across all requests via `Arc<dyn Plugin>`.
- **Compile expensive work at construction time.** Rate-limit pre-compiles
  every CEL expression in `from_config`; the request path never reaches
  the parser.
- **Surface failures via `tracing::warn!` and continue.** A misconfigured
  CEL expression should never panic the request path. The standard
  pattern is `Err(e) → tracing::warn!(...) → return Decision::Continue`
  (skip the broken rule, log loudly).
