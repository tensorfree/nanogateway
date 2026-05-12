# Why a Plugin Seam — the Case for an LLM Gateway

> **Reading time: 15 minutes.** Every claim has a citation. Every code
> example is either pulled from this repo or from a public upstream
> project; file paths and line numbers are inline. If a claim isn't
> sourced, treat it as opinion, not fact.

## TL;DR

Every production gateway, general HTTP or LLM-specific, has a plugin
system. Envoy, Nginx, Kong, Traefik, Tyk, APISIX, HAProxy, LiteLLM,
Cloudflare AI Gateway. The ones that don't are pure proxies that haven't
shipped their second cross-cutting feature yet.

The question isn't *whether* to build a plugin seam. It's *when*: now
while the gateway has six features, or in a year when it has twenty and
untangling the hardcoded version is a multi-quarter project.

This document makes the case from the outside-in: what every successful
gateway has done, why the pattern keeps emerging, two concrete worked
examples (a pricing feature and a request-persistence feature), and what
"configurable vs. extensible" means concretely for `nanogateway` today.

## 1. Every successful gateway has a plugin system

### General HTTP / API gateways

| Gateway | Plugin mechanism | Source |
|---|---|---|
| **Envoy** | HTTP filter chain — native C++ filters + `proxy-wasm` for safe customer code | [Envoy docs — HTTP filters](https://www.envoyproxy.io/docs/envoy/latest/configuration/http/http_filters/http_filters); [proxy-wasm spec](https://github.com/proxy-wasm/spec). Istio, Cloudflare's gateway, Google Cloud ESPv2 all run Envoy underneath specifically because of the filter system. |
| **Nginx** | Static modules (compiled in) + dynamic modules (`load_module`) + NJS for runtime JavaScript | [Nginx dynamic modules](https://nginx.org/en/docs/ngx_core_module.html#load_module); [NJS](https://nginx.org/en/docs/njs/) |
| **Kong** | Plugin trait surface in Lua, with Go / JS / Python via separate runners | [Kong plugin development](https://docs.konghq.com/gateway/latest/plugin-development/); [Kong Hub catalog](https://docs.konghq.com/hub/) — ~200 built-in plugins, "plugin-first" is the product. |
| **APISIX** | Lua + `proxy-wasm` | [APISIX plugins](https://apisix.apache.org/docs/apisix/plugins/) — ~80 built-ins. |
| **Traefik** | Yaegi (Go interpreter, no recompile) | [Traefik plugins](https://plugins.traefik.io/) |
| **Tyk** | gRPC plugins in JS / Lua / Python; native Go | [Tyk plugins](https://tyk.io/docs/plugins/) |
| **HAProxy** | Lua scripting + SPOE (Stream Processing Offload Engine, external workers) | [HAProxy SPOE](https://www.haproxy.com/documentation/haproxy-runtime-api/reference/spoe/) |

### LLM-specific gateways

| Gateway | Plugin mechanism | Source |
|---|---|---|
| **LiteLLM** | Python `callbacks` system — pre/post-call hooks. Plugin-shaped in OO clothing. | [LiteLLM callbacks](https://docs.litellm.ai/docs/observability/callbacks); [`litellm/integrations/`](https://github.com/BerriAI/litellm/tree/main/litellm/integrations) ships 30+ integration modules each conforming to the same interface. |
| **Portkey** | Config-based pipelines, composable "guardrails" as building blocks | [Portkey guardrails](https://portkey.ai/docs/product/guardrails) |
| **Cloudflare AI Gateway** | Built on top of Workers, which use the WASM filter model | [Cloudflare AI Gateway](https://developers.cloudflare.com/ai-gateway/) |
| **Helicone** | Middleware pattern around the proxy; growing toward more plugin surface | [Helicone async logging](https://docs.helicone.ai/) |
| **kgateway / agentgateway** (Solo.io) | Envoy-based; uses Envoy's HTTP filters directly | [agentgateway docs](https://docs.solo.io/gateway/main/about/) |

### The inverse question

Which production gateways *don't* have a plugin system? The honest
answer is: pure proxies, and only until they want to add a second
cross-cutting feature. OpenRouter started as a pure proxy and is
currently [adding programmable routing](https://openrouter.ai/docs).
The set of "successful production gateway with hardcoded middleware
only" is empirically empty.

## 2. Why the pattern keeps emerging

Gateways are cross-cutting infrastructure. The list of behaviors
customers want is unbounded and per-customer different. Concrete
examples from publicly documented LLM-gateway customer requests:

- **10 different auth shapes** — API key, JWT (with N IdP integrations
  each), mTLS, OAuth, SAML-fronted, custom enterprise IdP. See
  [Kong's auth plugins](https://docs.konghq.com/hub/?category=authentication)
  for the breadth of what real customers need.
- **5 different rate-limit shapes** — per-key, per-user, per-org,
  per-model, tag-based. Even within "rate limit" the requirements vary
  by customer.
- **Caching** — exact match, semantic, provider-native passthrough.
  Anthropic's [prompt cache](https://docs.claude.com/en/docs/build-with-claude/prompt-caching),
  Bedrock's [prompt caching](https://docs.aws.amazon.com/bedrock/latest/userguide/prompt-caching.html),
  OpenAI's auto-cache all work differently.
- **Observability** — Datadog, Honeycomb, Splunk, Grafana, internal-built.
- **Transformation** — PII redaction, prompt injection detection,
  model downgrade, header injection (`design/tensorzero-v2-plan.md` §4.2,
  stories D1–D5).
- **Compliance** — audit log shapes vary by industry; EU AI Act tagging
  differs from SOC 2 (stories K1–K7).
- **Customer-specific business logic** — internal cost-center chargeback,
  MCP server enforcement, tool-call governance (stories M1–M11, E8).

Two consequences:

**Without plugins**, the gateway becomes a swiss-army knife of
`if config.feature_X.enabled { ... }` blocks. After six features
`main.rs` is unreadable. After twenty, you can't ship a release without
breaking something. Every new feature is a multi-file PR touching shared
types.

**With plugins**, the gateway core stays small (routing + the seam).
The long tail moves into independent crates that ship on their own
schedule, by different people, without merge conflicts.

The deeper point: **the gateway vendor cannot know what every customer
wants.** A platform team at a large enterprise has internal audit
systems, internal cost accounting, internal compliance tagging. None of
that ships in the gateway box. If the gateway doesn't let them inject
their own behavior, they fork it or sidecar it.

## 3. Why LLM gateways have this *worse* than HTTP gateways

HTTP gateways deal with bounded primitives — paths, headers, status
codes. LLM gateways add a whole new dimension of variability:

- **Token accounting** — every provider returns usage differently.
  OpenAI uses `usage.prompt_tokens` /
  `usage.completion_tokens`
  ([OpenAI API ref](https://platform.openai.com/docs/api-reference/chat/object));
  Anthropic uses `usage.input_tokens` / `usage.output_tokens` /
  `usage.cache_read_input_tokens` / `usage.cache_creation_input_tokens`
  ([Anthropic Messages API](https://docs.claude.com/en/api/messages));
  Google uses `usageMetadata.promptTokenCount` /
  `usageMetadata.candidatesTokenCount`
  ([Google Gemini API](https://ai.google.dev/api/generate-content#UsageMetadata)).
  New providers ship every quarter.
- **Cost attribution** — different customers attribute cost differently
  (team, project, tag, business unit, environment). The
  [FOCUS spec](https://focus.finops.org/) gives the shape; the
  customer's actual tags don't.
- **Model routing** — fallback, downgrade, regional preference, A/B
  testing.
- **Streaming guardrails** — inspect SSE deltas, kill stream on policy
  violation. SSE shape varies between OpenAI's `data: {...}\n\n`,
  Anthropic's `event: ...\ndata: ...`, and Bedrock's binary
  framing.
- **Variant testing** — replay traffic against different models/prompts.
- **Session tracking** — agent sessions span dozens of requests across
  hours.

The Envoys and Kongs of the world built plugin systems for less
variability than this. The argument "we don't need a plugin system" is
weaker for an LLM gateway than for any other kind of gateway.

## 4. "Configurable" vs. "Extensible" — what nanogateway v1 actually is

It's tempting to defend the current codebase with "but it's configurable."
That's the wrong word. They are different things:

- **Configurable**: you can tune the behaviors the vendor shipped. Knobs.
- **Extensible**: you can add behaviors the vendor didn't ship.

`nanogateway` v1 (`main` branch as of this writing) is configurable —
TOML, env vars, on/off flags for auth, observability, providers. **It is
not extensible.** There is no way to add a new request-side gate without
editing the binary's source code and shipping a new release.

Concrete evidence — current v1 middleware mount (`crates/nanogateway/src/main.rs:115-143`
on `main`):

```rust
// Build the proxy router. The auth middleware lands between request
// decompression and the body-size limit so it sits inside the trace
// span (its child `tensorzero_auth` span attaches to that parent) but
// skips the body-decompression / size-limit cost when auth fails.
let mut proxy_router =
    router::router(metrics_handle).layer(DefaultBodyLimit::max(100 * 1024 * 1024));
if let Some(ref runtime) = auth_runtime {
    let auth_state = TensorzeroAuthMiddlewareState::new(TensorzeroAuthMiddlewareStateInner {
        unauthenticated_routes: &[],
        auth_cache: runtime.cache.clone(),
        pool: Some(runtime.pool.clone()),
        error_json: false,
        base_path: None,
    });
    proxy_router =
        proxy_router.layer(from_fn_with_state(auth_state, tensorzero_auth_middleware));
}
let app = proxy_router
    .layer(RequestDecompressionLayer::new())
    .layer(from_fn_with_state(
        trace_state.clone(),
        http_trace_middleware,
    ))
    .with_state(state);
```

This is the pattern: every middleware is one conditional + one
`.layer(...)` call wired by hand. Adding a new middleware means editing
this block, importing the new module, wiring its state, picking the
right position in the layer order.

For features that exist today (`auth`, `decompression`, `trace`), this
is tractable. The question is whether it stays tractable past six
features.

## 5. Worked example 1 — adding a pricing feature

This is the pricing feature you mentioned. It's representative: parse
provider usage tokens from the response, compute cost from a config-
driven pricing table, emit a Prometheus histogram, stash cost in
`ctx.tags` so downstream plugins (a future budget enforcer) can read it.

### What this requires the gateway to do

1. Buffer the response body OR observe the stream end (depends on
   whether you want to support streaming).
2. Identify the provider (from request path or response shape).
3. Parse provider-specific JSON (`usage.prompt_tokens` vs
   `usage.input_tokens` vs `usageMetadata.promptTokenCount`).
4. Look up `(provider, model)` in a pricing table.
5. Compute cost.
6. Emit a metric with labels `{provider, model, workspace}`.
7. Optionally stash the result for downstream consumers.

### In the v1 hardcoded model

```rust
// crates/nanogateway/src/main.rs additions:
let pricing_state = if config.pricing.enabled {
    Some(pricing::State::new(
        &config.pricing,
        &metrics_handle,      // for the cost histogram
    )?)
} else {
    None
};

let mut proxy_router = router::router(metrics_handle).layer(...);
if let Some(ref runtime) = auth_runtime {
    // ... existing auth wiring
}
if let Some(ref state) = pricing_state {
    // Where does this go in the layer stack?
    // Pricing needs to see the response — so it has to be a response-side
    // middleware. tower middlewares can do this but the ergonomics are
    // awful: you need a service that wraps `next.run(request).await`,
    // inspects the response, buffers the body OR tees the stream, etc.
    // Most teams reach for a custom tower::Service at this point.
    proxy_router = proxy_router.layer(from_fn_with_state(
        state.clone(),
        pricing::response_middleware,
    ));
}
```

Plus:

- **New file** `crates/nanogateway/src/pricing.rs` (~600 lines):
  - Pricing table loader from TOML
  - Per-provider usage parser (OpenAI / Anthropic / Google)
  - Response-body buffering OR streaming tee — this is the hard part,
    because tower middlewares don't have a clean primitive for
    "observe the response body without breaking streaming."
  - Cost calculation
  - Metric emission via `metrics::histogram!`
- **New config section** in `crates/nanogateway-config/src/lib.rs`:
  ```rust
  pub struct PricingConfig {
      pub enabled: bool,
      pub providers: HashMap<String, ProviderPricing>,
  }
  ```
- **Edits to** `crates/nanogateway/src/proxy.rs` (potentially) — if the
  proxy needs to surface provider/model identification to the pricing
  middleware, you have to plumb a new extension or extract it from the
  path.
- **Edits to** `Identity` / `workspace` plumbing — pricing wants to
  label the metric by workspace.

**Touches 4–5 files in the binary. ~600 lines in a new module,
~50 lines of glue across other files.** Reviewed by whoever owns those
files.

The hardest part is the streaming tee. If you do it wrong, you break
streaming for the customer (buffering the whole response before
forwarding). If you do it right, you've essentially built the
generic streaming-observation mechanism that every future plugin needs
— but you've built it ad-hoc inside the pricing module instead of in
the framework, so the next plugin can't reuse it.

### In the plugin model (what this PR delivers)

The actual code shipped — `crates/nanogateway-plugin-pricing/src/plugin.rs:13`:

```rust
const PHASES: &[Phase] = &[Phase::OnResponseEnd];

pub struct PricingPlugin {
    id: String,
    config: PricingConfig,
}
```

The plugin subscribes to `Phase::OnResponseEnd`. The framework handles
the streaming tee — `crates/nanogateway-plugin/src/chain.rs:197` builds
a bounded mpsc channel (`STREAM_CHANNEL_DEPTH = 8`) and spawns a task
that forwards chunks to the client while also delivering them to
subscribing plugins. Pricing just implements `on_response_end`:

```rust
async fn on_response_end(&self, ctx: &mut RequestCtx, summary: &ResponseSummary<'_>) {
    // summary.body is the buffered response (because we set
    // wants_buffered_response = true).
    let provider = parse_provider_from_path(&ctx.request.path);
    let usage = parser::parse_usage(provider, summary.body)?;
    let cost = self.config.compute_cost(provider, &usage)?;
    ctx.tags.insert("cost.usd".into(), cost.to_string());
    metrics::histogram!("nanogateway_request_cost_usd",
        "provider" => provider, "model" => usage.model,
        "workspace" => identity_workspace(ctx))
        .record(cost);
}
```

And the factory (`crates/nanogateway-plugin-pricing/src/factory.rs`):

```rust
pub struct PricingFactory;

#[async_trait]
impl PluginFactory for PricingFactory {
    fn id(&self) -> &'static str { "pricing" }
    async fn build(&self, _cx: PluginBuildContext<'_>, raw: toml::Value)
        -> Result<BuiltPlugin, PluginBuildError> {
        let cfg: PricingConfig = raw.try_into()...;
        Ok(BuiltPlugin::new(Arc::new(PricingPlugin::new("pricing", cfg))))
    }
}
```

To install it, **one line** in
`crates/nanogateway/src/plugins.rs:35`:

```rust
fn registry() -> Vec<Box<dyn PluginFactory>> {
    vec![
        Box::new(RateLimitFactory),
        Box::new(VcrFactory),
        Box::new(PricingFactory),    // ← this line is the entire wiring change
        Box::new(DynFactory),
        Box::new(WasmFactory),
    ]
}
```

**Zero edits to `main.rs`. Zero edits to `proxy.rs`. Zero edits to
`auth.rs`.** The plugin reads `ctx.identity` (populated by the auth
plugin) and `ctx.request` (populated by the framework). The streaming
tee is built once, in the framework, and every response-observing
plugin reuses it.

The plugin is reviewed in one PR, in one crate, by one reviewer. The
binary doesn't grow.

## 6. Worked example 2 — persisting requests to ClickHouse / Postgres

This is the "log every request to an analytical store" feature.
Standard for any production LLM gateway. Helicone, LiteLLM, Portkey
all do this. Two natural backends: Postgres for OLTP-shaped queries,
ClickHouse for OLAP / cost analytics.

### What this requires

For each completed request, write a row containing:

- Request ID, timestamp, latency
- Identity (user, workspace, team)
- Provider, model
- Token counts, cost
- Status code
- Optionally: request body, response body (PII-redacted)
- Optionally: tags from `ctx.tags`

The write must NOT block the request path. Customers do not want their
LLM call to wait on ClickHouse.

### In the v1 hardcoded model

You'd typically build this as a separate crate `nanogateway-persistence`
and wire it as another tower layer, OR as a background channel:

```rust
// crates/nanogateway/src/main.rs additions:
let (event_tx, event_rx) = tokio::sync::mpsc::channel::<RequestEvent>(1024);

let persistence_handle = if config.persistence.enabled {
    let backend = match config.persistence.backend {
        Backend::Postgres => Box::new(PostgresPersistence::new(...).await?),
        Backend::ClickHouse => Box::new(ClickHousePersistence::new(...).await?),
        // Want both? Compose a fanout. Want a custom backend? Edit this enum.
    };
    Some(tokio::spawn(persistence::run(event_rx, backend)))
} else {
    None
};

let mut proxy_router = router::router(metrics_handle)
    .layer(from_fn_with_state(event_tx.clone(), persistence::emit_middleware));
// ... rest of layers
```

Plus:

- **New crate** `nanogateway-persistence`:
  - `Persistence` trait with `async fn write(&self, event: RequestEvent)`
  - `PostgresPersistence` impl
  - `ClickHousePersistence` impl
  - Schema definitions for each (and migrations for Postgres)
  - A consumer task that drains the channel and writes batched
- **New emit middleware** that observes the response — same streaming-tee
  problem as pricing. If pricing already built its own ad-hoc tee, you
  either reuse that (creating coupling between pricing and persistence)
  or build a second one.
- **New config section** with the backend choice + connection strings.
- **Edits to** `main.rs` to wire the channel, the consumer task, and the
  middleware.

Now consider these realistic follow-ups:

1. **Customer wants S3 (Parquet) instead of ClickHouse.** Edit the
   `Backend` enum, add `S3Persistence`. New PR to the gateway. New
   release. Customer waits weeks.
2. **Customer wants to write to both Postgres AND ClickHouse.** Build a
   `FanoutPersistence` wrapper. Edit the config schema to accept lists.
   New PR.
3. **Customer wants to enrich each event with their internal cost
   center.** Now `RequestEvent` needs a generic-bag field. Or the
   customer needs to fork.

Each of these is a multi-week project that requires the gateway vendor
to participate.

### In the plugin model

A persistence plugin subscribes to `OnResponseEnd`. The framework
already supplies the streaming tee. The plugin gets a `ResponseSummary`
plus `RequestCtx` (with identity, tags, request) and writes
asynchronously:

```rust
const PHASES: &[Phase] = &[Phase::OnResponseEnd];

pub struct ClickHousePlugin {
    client: clickhouse::Client,
    buffer: Arc<Mutex<Vec<Event>>>,
    flusher: tokio::task::JoinHandle<()>,
}

impl Plugin for ClickHousePlugin {
    async fn on_response_end(&self, ctx: &mut RequestCtx, summary: &ResponseSummary<'_>) {
        let event = Event {
            request_id: ctx.request_id(),
            workspace: ctx.identity.workspace.clone(),
            cost_usd: ctx.tags.get("cost.usd").and_then(|s| s.parse().ok()),
            tokens_in: ctx.tags.get("tokens.in").and_then(|s| s.parse().ok()),
            // ... whatever fields make sense
            status: summary.status.as_u16(),
        };
        // Non-blocking: push to in-memory buffer, flusher task drains.
        self.buffer.lock().await.push(event);
    }
}
```

The Postgres variant is a different crate with the same trait — same
`OnResponseEnd` hook, different backend client, different table layout.

**To install:** `Box::new(ClickHouseFactory)` in
`registry()`. To swap to Postgres later: change the line.

To run **both backends in fanout** simultaneously: register both
plugins. Each runs independently in `OnResponseEnd`. They don't have to
know about each other. The framework already orders them.

To run a **customer-specific backend** (their internal data lake):
customer writes a plugin against the public `Plugin` trait, ships a
`.so` (Tier 3a) or `.wasm` (Tier 3b). Drops it into their gateway.
**Zero gateway-vendor involvement.** The customer reads cost out of
`ctx.tags["cost.usd"]` — written by the pricing plugin they're also
running. The plugins compose because they share `RequestCtx`.

### What this example demonstrates

The persistence case is where the plugin argument gets *strongest*,
because:

1. **Multiple backends are normal**, not exotic. Most enterprises want
   ClickHouse-for-analytics + Postgres-for-debugging + a custom S3
   archive. Hardcoding them all as enum variants is wrong-shaped from
   day 1.
2. **Customers will absolutely want their own backend.** Every large
   customer has an internal data lake / observability stack. They will
   want to send to it. The set of "supported backends in the gateway
   binary" is a fundamentally losing race.
3. **Multiple plugins compose**: pricing computes cost → writes to
   `ctx.tags` → persistence reads from `ctx.tags` and writes to
   ClickHouse → a budget plugin reads from ClickHouse later for
   reporting. None of these plugins know about each other; they
   coordinate through a shared context, the same way Envoy filters
   coordinate through filter state.

## 7. The maintenance argument, honestly

The objection that "plugins are more maintenance" deserves a serious
answer.

**Things that are more maintenance with plugins:**
- More `Cargo.toml` files (one per plugin crate).
- Workspace dependency inheritance machinery.
- The plugin trait is now a stable-ish contract — changing it requires
  coordinated updates across plugin crates.

**Things that are *less* maintenance with plugins:**
- `main.rs` doesn't grow. After 20 features it's still small.
- `proxy.rs` doesn't grow. Forwarding logic stays put.
- Cross-cutting types (`Identity`, state backend, metrics) live in one
  place (`RequestCtx`), not threaded through 20 middlewares.
- Feature owners review their own crate, not a 600-line `main.rs` diff
  that conflicts with everyone else's PR.
- Test failures localize to one crate.
- Adding a feature doesn't risk breaking unrelated features.

The math: plugin maintenance is **flat** in feature count (each new
feature is one self-contained crate). Hardcoded-middleware maintenance
is **quadratic** (each feature interacts with all existing ones in
`main.rs`, shared types, layer ordering, conditional config). Past
about 6 features, the plugin approach is genuinely less maintenance,
not more.

## 8. The Tier-3 argument

This is the argument the hardcoded approach can't answer at all.

In hardcoded land, customers literally cannot add behavior to the
gateway. Their options:

1. **Fork** — maintain a divergent gateway forever.
2. **Sidecar** — extra hop, extra latency, extra moving parts to operate.
3. **Convince the vendor to add their feature** — N-month roadmap
   negotiation per request.

With a plugin system + Tier 3a (native `.so` via [abi_stable](https://docs.rs/abi_stable/)) /
Tier 3b (WASM via [proxy-wasm](https://github.com/proxy-wasm/spec)), a
customer at a large enterprise can:

- Write a Rust crate, compile, ship a `.so` to their gateway pods.
- Write WASM in any language (Go, AssemblyScript, Rust, C++) for
  sandboxed customer logic.
- Without touching the gateway source. Without forking. Without a
  sidecar.

**This is the customer story for "platform teams at large enterprises."**
They don't deploy a gateway and accept exactly the features it ships
with. They deploy a gateway and want to inject their internal
compliance, audit, and cost-attribution logic. If the gateway doesn't
let them, they pick a different gateway.

The Envoy ecosystem is the direct case study: customers don't pick
Envoy for its built-in filters. They pick Envoy because [they can write
their own filters](https://www.envoyproxy.io/docs/envoy/latest/extending/extending).
Same for Kong's plugin marketplace, Traefik's catalog, APISIX's WASM
support.

## 9. Why now, not later

"We can add a plugin system later when we need one" sounds reasonable.
It's the path of most regret. Two failure modes when you defer:

**The hardcoded codebase fights the migration.** By the time you have
20 features wired into `main.rs`, the types are entangled across
modules, the test infrastructure assumes the hardcoded shape, the
config schema is married to specific middleware semantics. Untangling
is a multi-quarter project that ships nothing new during.

Direct precedent: Envoy started as Lyft's internal proxy with hardcoded
filters; the move to a generic filter chain happened in the first few
months, before the codebase was large. Nginx's dynamic-module support
landed in [version 1.9.11
(2016)](http://nginx.org/en/CHANGES) — and the migration was
constrained by years of accumulated module assumptions; some module
APIs are still awkward today as a result.

**The features themselves become non-portable.** A rate-limit middleware
that reads `auth::Runtime` directly is structurally married to how auth
works today. A plugin reading `ctx.identity` doesn't care. If you
migrate later, every existing middleware needs to be rewritten to
consume `ctx.identity` instead of its current direct references — and
someone has to coordinate that across all feature owners.

The cost of building the seam now, when there are 4–5 features to plug
in, is modest. The cost of building it later, when there are 20, is
enormous.

## 10. The "we don't have customers asking for this" objection

Customers rarely file tickets requesting infrastructure; they file
tickets requesting features. The infrastructure either makes those
features fast and cheap to deliver, or slow and expensive.

The internal v2 plan is the customer surrogate.
`design/tensorzero-v2-plan.md §4.2` tags every story with an
implementation classification. Counting on the current `main` branch:

```
$ grep "| V2.0 |" design/tensorzero-v2-plan.md | awk -F'|' '{print $5}' | sort | uniq -c
  32  CORE
   9  INFRA
  53  PLUGIN-T2
   3  STORY-ONLY
```

**97 V2.0-tagged stories. 53 of them (55%) are tagged `PLUGIN-T2`** —
meaning the plan itself assumes a Tier-2 plugin system will exist.
32 are `CORE` (must ship in the gateway core, plugin-or-not), 9 are
`INFRA` (Helm charts, SDKs, etc.), 3 are documentation-only.

If we don't build the plugin system, 53 of the 97 V2.0 stories are
either skipped at V2.0 or built ad-hoc into `main.rs` — recreating the
exact problem this document describes. There's no third option.

## 11. The pitch in one paragraph

> Every production gateway has a plugin system. Envoy. Kong. Nginx.
> Traefik. Tyk. APISIX. LiteLLM. Cloudflare AI Gateway. The ones that
> don't, are pure proxies that haven't shipped their second cross-cutting
> feature yet. Configurable is not the same as extensible — customers
> need to inject behavior, not just tune knobs. The cost of building the
> seam now (when we have 4–5 features) is modest. The cost of building
> it later (when we have 20) is enormous and ships nothing new during the
> migration. Our own v2 plan assumes plugins — 53 of the 97 V2.0 stories
> (55%) are tagged PLUGIN-T2 in §4.2 of the plan. The question isn't
> whether to build a plugin seam; it's whether to do it on purpose or
> end up reinventing one ad-hoc in a year.
