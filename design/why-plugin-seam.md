# Why a Plugin Seam — the Case for an LLM Gateway

> **Reading time: 15 minutes.** This document makes a case for an
> architectural direction. Where claims are sourced, citations are
> inline (file paths, grep commands, public docs). Where they aren't,
> treat them as opinion, not fact.
>
> A fact-checking pass has been done on this version (May 2026) —
> external URLs fetched, third-party project claims verified against
> public docs, in-repo references confirmed against the codebase,
> quoted artifact text checked against the source. If you find
> anything that's wrong, overstated, or unsourced, please flag it —
> accuracy matters more than the argument winning.

## TL;DR

Most production gateways converge on a plugin system as they grow:
Envoy, Nginx, Kong, Traefik, Tyk, APISIX, HAProxy in the HTTP world;
LiteLLM, Cloudflare AI Gateway in the LLM-specific world. The
exceptions tend to be pure proxies that grow some form of plugin
system once they ship cross-cutting features.

The question this document tries to address isn't *whether* to build
a plugin seam, but *when*. Building it now — while the gateway has
~5 features — is modest work. Building it later — once features are
deeply entangled in `main.rs` — is a multi-quarter undertaking that
ships nothing new during.

The doc proceeds outside-in: what gateway projects have done, why the
pattern keeps emerging, two worked examples (pricing and request
persistence), what "configurable vs. extensible" means for
`nanogateway` today, what changes about testing, and a candid
appendix on why the demonstration PR was shaped as a 10K-LOC kitchen
sink and what was wrong with that choice.

## 1. Every successful gateway has a plugin system

### General HTTP / API gateways

| Gateway | Plugin mechanism | Source |
|---|---|---|
| **Envoy** | HTTP filter chain — native C++ filters + `proxy-wasm` for safe customer code | [Envoy docs — HTTP filters](https://www.envoyproxy.io/docs/envoy/latest/configuration/http/http_filters/http_filters); [proxy-wasm spec](https://github.com/proxy-wasm/spec). Istio, Cloudflare's gateway, Google Cloud ESPv2 all run Envoy underneath specifically because of the filter system. |
| **Nginx** | Static modules (compiled in) + dynamic modules (`load_module`) + NJS for runtime JavaScript | [Nginx dynamic modules](https://nginx.org/en/docs/ngx_core_module.html#load_module); [NJS](https://nginx.org/en/docs/njs/) |
| **Kong** | Native plugin model in Lua, with Go / JS / Python via separate plugin-server runners | [Kong custom plugins reference](https://developer.konghq.com/custom-plugins/); [Kong Plugin Hub](https://developer.konghq.com/plugins/) — the catalog currently lists ~120 plugins across 11 categories; the plugin model is core to the product. |
| **APISIX** | Lua + `proxy-wasm` | [APISIX Plugin Hub](https://apisix.apache.org/plugins/) — documented as 80+ plugins. |
| **Traefik** | Yaegi (Go interpreter, plugins load without recompile) | [Traefik plugin catalog](https://plugins.traefik.io/); [Yaegi announcement](https://traefik.io/blog/announcing-yaegi-263a1e2d070a) |
| **Tyk** | Native Go plugins (recommended), plus JS via JSVM and other languages via gRPC | [Tyk plugins](https://tyk.io/docs/plugins/) |
| **HAProxy** | Lua scripting + SPOE (Stream Processing Offload Engine — out-of-band workers over the SPOP binary protocol) | [HAProxy SPOE blog post](https://www.haproxy.com/blog/extending-haproxy-with-the-stream-processing-offload-engine); [SPOE.txt spec](https://www.haproxy.org/download/2.0/doc/SPOE.txt) |

### LLM-specific gateways

| Gateway | Plugin mechanism | Source |
|---|---|---|
| **LiteLLM** | Python `input_callbacks` / `success_callbacks` / `failure_callbacks` system — pre/post-call hooks. Plugin-shaped in OO clothing. | [LiteLLM callbacks](https://docs.litellm.ai/docs/observability/callbacks); the [`litellm/integrations/`](https://github.com/BerriAI/litellm/tree/main/litellm/integrations) directory ships 50+ integration modules conforming to the same interface. |
| **Portkey** | "Guardrails" built on top of their gateway as composable checks + actions (deny, log, fallback, retry). | [Portkey guardrails](https://portkey.ai/docs/product/guardrails) |
| **Cloudflare AI Gateway** | Cloudflare's managed LLM-gateway product (caching, retries, fallback, rate-limit, multi-provider). Implementation details aren't public; the user-facing surface is plugin-shaped. | [Cloudflare AI Gateway docs](https://developers.cloudflare.com/ai-gateway/) |
| **Helicone** | OpenAI-compatible unified-API gateway with async logging; proxy-style middleware. | [Helicone docs](https://docs.helicone.ai/) |
| **agentgateway / kgateway** (Solo.io) | Pure Rust data plane, AI-native (MCP, A2A, LLM routing). Not Envoy-based — built from scratch in Rust. | [agentgateway](https://agentgateway.dev/); [kgateway on GitHub](https://github.com/kgateway-dev/kgateway) |

### The inverse question

Which production gateways *don't* have a plugin system? Mostly pure
proxies, and often only until they need their second cross-cutting
feature. The pattern isn't universal — there are perfectly good
proxies that don't expose plugin surface (e.g., the ones used as
narrow shims in front of fixed backends). But for gateways aimed at
the "platform layer in front of variable downstream behavior" role —
which is what `nanogateway` is building toward — the plugin shape is
the dominant convergent design.

## 1b. What plugins actually look like — reference implementations

It's one thing to say "these gateways have plugin systems"; it's
more useful to read the actual plugin code. Each link below is a
small, canonical plugin in the relevant system. Anyone evaluating
this design direction should skim a few — five minutes per system
is enough to see how each shape feels in practice.

### General gateways

- **Envoy — native C++ filter.** `envoyproxy/envoy-filter-example`
  is the official starter repo; it adds a custom HTTP header and
  ships with integration tests.
  → [envoyproxy/envoy-filter-example](https://github.com/envoyproxy/envoy-filter-example)
  ([http-filter-example README](https://github.com/envoyproxy/envoy-filter-example/blob/main/http-filter-example/README.md))

- **Envoy — `proxy-wasm` filter in Rust.** The proxy-wasm Rust SDK's
  HTTP-filter example. Implements `HttpContext::on_http_request_headers`,
  reads/sets headers, returns `Action::Continue`. This is the shape
  customer plugins would target across Envoy / Istio / Kuma / our
  Tier 3b once proxy-wasm migration is done.
  → [proxy-wasm/proxy-wasm-rust-sdk](https://github.com/proxy-wasm/proxy-wasm-rust-sdk)

- **Kong — Lua plugin.** `key-auth` is the canonical "look at a real
  plugin in production use" example. `handler.lua` does the auth
  check, `schema.lua` declares the config surface. Small, complete,
  used in every Kong deployment.
  → [Kong/kong — `plugins/key-auth/handler.lua`](https://github.com/Kong/kong/blob/master/kong/plugins/key-auth/handler.lua) and [`schema.lua`](https://github.com/Kong/kong/blob/master/kong/plugins/key-auth/schema.lua)
  → Template repo for custom plugins: [Kong/kong-plugin](https://github.com/Kong/kong-plugin)

- **APISIX — Lua plugin.** `limit-req` is the rate-limit equivalent —
  comparable in scope to what we built. APISIX also ships an
  `example-plugin.lua` specifically as a "minimum viable plugin"
  reference.
  → [apache/apisix — `plugins/limit-req.lua`](https://github.com/apache/apisix/blob/master/apisix/plugins/limit-req.lua)
  → [apache/apisix — `plugins/example-plugin.lua`](https://github.com/apache/apisix/blob/master/apisix/plugins/example-plugin.lua)

- **Traefik — Yaegi plugin.** Plain Go source, interpreted at
  runtime (no recompile). `traefik/plugindemo` is the official
  reference shape: `demo.go` + `demo_test.go` + `go.mod`.
  → [traefik/plugindemo](https://github.com/traefik/plugindemo)

- **Tyk — Go plugin.** Two flavors: native Go (compiled against the
  Tyk binary) and gRPC-based (any language). `custom-go-plugin` is
  the starter; `tyk-plugin-demo-golang` is the canonical header-
  injection example.
  → [TykTechnologies/custom-go-plugin](https://github.com/TykTechnologies/custom-go-plugin)
  → [TykTechnologies/tyk-plugin-demo-golang](https://github.com/TykTechnologies/tyk-plugin-demo-golang)
  → [TykTechnologies/custom-plugin-examples](https://github.com/TykTechnologies/custom-plugin-examples)

- **Nginx — dynamic module.** The headers-more module is the most
  widely-deployed third-party Nginx module; loadable via
  `load_module` since Nginx 1.9.11.
  → [openresty/headers-more-nginx-module](https://github.com/openresty/headers-more-nginx-module)

### LLM-specific gateways

- **LiteLLM — Python callback.** A "custom callback" is a Python
  class extending `CustomLogger` with hooks like `log_success_event`
  / `log_failure_event` (sync) and `async_log_success_event` /
  `async_log_failure_event` (async). LiteLLM's official doc walks
  through one end-to-end.
  → [LiteLLM custom callback docs / source](https://github.com/BerriAI/litellm/blob/main/docs/my-website/docs/observability/custom_callback.md)
  → [`litellm/integrations/`](https://github.com/BerriAI/litellm/tree/main/litellm/integrations) (50+ shipped integrations conforming to the same interface)

### Why this matters for our review

Skimming any one of these makes the design space concrete in ways
this document can't. Specifically:

- **The shape is consistent across systems.** Every plugin has some
  combination of: a config schema, a request-phase callback, a
  response-phase callback (sometimes), and access to shared
  capabilities (state, logging, metrics) supplied by the framework.
  The trait surface in the demo branch is in this family.
- **Sizes are modest.** A real plugin in production use is hundreds
  of lines, not thousands. Most of the references above are <500
  lines of plugin-specific logic.
- **Customers can write them.** Every one of these systems supports
  customer-authored plugins in their respective language. That's
  the property `nanogateway` today doesn't have, and the property
  the demo branch establishes.

If we're going to spend serious time deciding whether to adopt a
plugin direction, looking at how other production systems shaped
their plugin interfaces is the highest-leverage input we can get.

---

## 2. Why the pattern keeps emerging

Gateways are cross-cutting infrastructure. The list of behaviors
customers want is unbounded and per-customer different. Concrete
examples from publicly documented LLM-gateway customer requests:

- **10 different auth shapes** — API key, JWT (with N IdP integrations
  each), mTLS, OAuth, SAML-fronted, custom enterprise IdP. See
  [Kong's authentication plugin category](https://developer.konghq.com/plugins/?category=authentication)
  for the breadth of what real customers need.
- **5 different rate-limit shapes** — per-key, per-user, per-org,
  per-model, tag-based. Even within "rate limit" the requirements vary
  by customer.
- **Caching** — exact match, semantic, provider-native passthrough.
  Anthropic's [prompt caching](https://docs.anthropic.com/en/docs/build-with-claude/prompt-caching),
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
  ([OpenAI Chat Completions API reference](https://developers.openai.com/api/reference/resources/chat/subresources/completions/methods/create));
  Anthropic uses `usage.input_tokens` / `usage.output_tokens` /
  `usage.cache_read_input_tokens` /
  `usage.cache_creation_input_tokens`
  ([Anthropic Messages API](https://docs.anthropic.com/en/api/messages));
  Google uses `usageMetadata.promptTokenCount` /
  `usageMetadata.candidatesTokenCount`
  ([Google Gemini generateContent API](https://ai.google.dev/api/generate-content#UsageMetadata)).
  New providers ship regularly.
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

## 4. "Configurable" vs. "Extensible" — what nanogateway v1 supports today

Two related but distinct properties:

- **Configurable**: you can tune the behaviors the vendor shipped. Knobs.
- **Extensible**: you can add behaviors the vendor didn't ship.

`nanogateway` on `main` is configurable — TOML, env vars, on/off flags
for auth, observability, providers. That's appropriate for the
behaviors it ships. What it doesn't currently offer is extensibility:
there's no way to add a new request-side gate without editing the
binary's source code and shipping a new release. This isn't a
criticism of the current shape — it's a fair tradeoff at this stage —
but it's a property worth being explicit about, because growing the
roadmap probably means we'll want both.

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

### In the v1 hardcoded model (hypothetical sketch)

*The code below is a hypothetical sketch of how pricing would likely
land in the v1 shape — it doesn't exist on `main`. The actual edits
would depend on how the feature was scoped; this is meant to show the
typical shape, not predict the exact diff.*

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

**Realistic estimate: touches 4–5 files in the binary** (`main.rs`,
the new module, `nanogateway-config`, possibly `proxy.rs`, possibly
the auth plumbing). The new module is on the order of a few hundred
lines; the cross-file glue is small. The exact numbers depend on how
the feature is scoped.

The trickiest part is streaming-aware response observation. Doing it
naively (buffering the whole response before forwarding) breaks
streaming for the client; doing it right requires a tee mechanism.
The work itself is bounded, but if it's built inside the pricing
module it can't be reused by the next response-observing feature
(audit logging, response redaction, etc.) without refactoring. None
of this is *bad* — it's just the shape the hardcoded approach
encourages.

### In the plugin model (what the demo branch shows)

The demonstration code on the `feat/plugin-seam-ratelimit` branch —
`crates/nanogateway-plugin-pricing/src/plugin.rs:13`:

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

The write should not block the request path (LLM calls shouldn't wait
on the analytical store).

### In the v1 hardcoded model (hypothetical sketch)

*The code below is illustrative of how persistence would typically
land in the v1 shape — it doesn't exist on `main`. The exact diff
would depend on scoping decisions.*

A reasonable implementation would be a separate crate
`nanogateway-persistence`, wired as a tower layer or via a background
channel:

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

## 7. Testability — what gets tested, and what doesn't

This is the argument that's hardest to make in the abstract and easy
to make once you look at actual test infrastructure.

### What v1 testing looks like today

`nanogateway` on `main` has **460 tests** (verified:
`find crates -name "*.rs" | xargs grep -c "#\[tokio::test\]\|#\[test\]"
| awk -F: '{s+=$2} END {print s}'`). That's not nothing — it's
substantially more test coverage than most early-stage projects have.
Most of those tests are in
`crates/nanogateway/tests/e2e/` and they all share one pattern.

The canonical test setup (`crates/nanogateway/tests/e2e/helpers.rs:78`):

```rust
pub struct GatewayProcess {
    child: Child,
    port: u16,
}
// ... spawn the gateway binary, wait for it to bind, hit it with HTTP
```

Each test spawns the gateway as a **subprocess**, waits for it to bind
a port, and then hits the running binary with `reqwest`. This pattern
is appropriate for testing the assembled binary as a unit, and it does
catch real regressions — provider routing, header handling, auth
behavior end-to-end.

What this shape is good at: it validates the assembled binary
end-to-end. The auth flow, header handling, provider routing —
everything that depends on the actual binary's wiring is exercised
under realistic conditions. That's a real asset and we should keep
it.

What this shape is less good at:

- **Auth tests need Postgres.**
  `crates/nanogateway/tests/e2e/auth.rs:7` is explicit:
  *"Tests require `NANOGATEWAY_POSTGRES_URL` to point at a reachable
  Postgres — `docker compose up postgres -d` from the repo root works."*
  Without Postgres, the auth tests in that file fail in CI.
- **Provider tests need provider credentials.** The provider e2e
  tests across Anthropic, OpenAI, Google, Bedrock fail without API
  keys. (Existing CI works around this with proxy/cassette infra —
  see §7's discussion of the external proxy.)
- **Subprocess + binary build adds overhead per test.** I haven't
  measured precisely, but each test in the e2e suite has to wait for
  the gateway to bind a port before issuing requests; running the
  full e2e suite takes appreciably longer than the underlying
  assertions need.
- **Middleware composition is hardcoded.** The order of layers is a
  property of `main.rs`, so "what happens when A and B are swapped"
  is hard to test without restructuring.
- **Behavior under specific conditions is hard to provoke.** "What if
  the auth cache says one thing and Postgres says another?" — there's
  no clean injection point through the e2e harness today.

None of this means the e2e tests should go away. It means the unit of
test in v1 is "the whole gateway," and that unit is the right level
for some questions but not others.

### What plugin-based testing adds

The plugin trait's input/output shape is small and well-defined:
`async fn on_request(&self, ctx: &mut RequestCtx, phase: Phase) -> Decision`.
That makes plugins trivially unit-testable — you build a `RequestCtx`,
call the method, assert on the `Decision`. No subprocess, no Postgres,
no real HTTP.

The rate-limit plugin in the demo branch has **12 lib tests** in its
own crate (`cargo test -p nanogateway-plugin-ratelimit --lib`), and
the framework crate (`nanogateway-plugin`) ships its own unit tests
for the chain, CEL, and state backend. Each plugin-level test runs
in well under a millisecond (the 12 lib tests complete in ~0.01s
total). They cover scenarios that are harder to express in the e2e
shape:

- "Allow until limit, then reject" — direct call to `on_request` in a
  loop.
- "Limits are per-scope-key (alice's overflow doesn't block bob)" —
  two `Identity` values, same plugin instance.
- "Tier-aware limit via CEL ternary, free tier blocks at 10, pro tier
  blocks at 100" — set `Identity.tier`, observe behavior.
- "Fail-mode fail-open vs fail-closed when the state backend errors" —
  inject a backend that returns errors.

That's the *unit* of test the plugin shape unlocks: one plugin, one
condition, one assertion. Subprocess not required.

### The integration story: in-process gateway harness

The plugin trait also enables in-process **integration** testing —
testing multiple plugins composed through the real chain middleware,
without spawning the binary.

`crates/nanogateway-plugin/src/test_support.rs:53` ships a
`TestGateway` builder:

```rust
let gateway = TestGateway::builder()
    .plugin(build_ratelimit_plugin("2"))
    .build();

let resp = gateway
    .send(request_as(alice(), Method::POST, "/v1/messages"))
    .await;
assert_eq!(resp.status, StatusCode::OK);
```

`crates/nanogateway-plugin-ratelimit/tests/in_process.rs` (121 lines)
demonstrates three scenarios — limit enforcement, per-identity
isolation, empty chain — all through the **real** chain middleware,
no subprocess, no Postgres.

What this enables that v1 cannot:

- **Test plugin compositions.** Want to verify "auth then rate-limit
  then VCR replay" works end-to-end? Build three plugins, register
  them, send requests. ~30 lines.
- **Test multi-gateway scenarios.** Multi-pod shared rate-limit?
  Construct two `TestGateway` instances sharing a `StateBackend`,
  send 60 requests to each, assert the 121st gets 429. No
  docker-compose required.
- **Test rare failure modes.** "What if Redis times out during a
  rate-limit check on the third request only?" — inject a flaky
  `StateBackend`. Impossible with subprocess testing.
- **Tests run anywhere, instantly.** No external infra, no startup
  cost. The 3 harness tests in the demo branch run in 1.6 seconds total.

### What the hardcoded shape doesn't easily express

A few test patterns are awkward under the v1 shape without
restructuring:

- **"Does middleware ordering A→B differ from B→A?"** Under the
  hardcoded shape, ordering is a property of `main.rs`. Parametrizing
  it for tests is possible but not natural. Under the plugin shape,
  ordering is a property of the chain the test constructs.
- **"What's the behavior with N plugins where N ∈ {0, 1, 2, …}?"**
  Parametrizing the chain size is straightforward in the plugin shape;
  in `main.rs` it requires reshaping the entry point.
- **"Run plugin X but with a mock state backend that returns these
  specific errors."** Direct in the plugin shape (the trait takes
  `Arc<dyn StateBackend>`); requires more surgery in the hardcoded
  shape.

### Honest summary

v1 has 460 tests and they catch real bugs. The critique isn't "v1 is
untested" — it's that v1 leans heavily on one test pattern (spawn
the binary, hit it with HTTP), which is great for end-to-end
validation and less great for fine-grained verification or
parameterized scenarios.

The plugin shape adds *inner-loop* tests (per-plugin units, ~0.01s
for a dozen tests) and *integration* tests through an in-process
harness (the 3 harness tests in the demo branch run in ~1.6 seconds total),
without taking anything away from the e2e subprocess pattern. Both
matter; the plugin shape covers the gap.

## 8. The maintenance argument, honestly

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

## 9. The Tier-3 argument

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

## 10. Why now, not later

"We can add a plugin system later when we need one" sounds reasonable.
It's the path of most regret. Two failure modes when you defer:

**The hardcoded codebase fights the migration.** By the time you have
20 features wired into `main.rs`, the types are entangled across
modules, the test infrastructure assumes the hardcoded shape, the
config schema is married to specific middleware semantics. Untangling
is a multi-quarter project that ships nothing new during.

Public precedent: Nginx's dynamic-module support landed in
[version 1.9.11 (Feb 2016)](http://nginx.org/en/CHANGES) — years
into the project's life — and shipping it required navigating years
of accumulated module assumptions. Earlier introduction of the
mechanism would likely have been less constrained, though that's
counter-factual rather than something we can prove.

**The features themselves become non-portable.** A rate-limit middleware
that reads `auth::Runtime` directly is structurally married to how auth
works today. A plugin reading `ctx.identity` doesn't care. If you
migrate later, every existing middleware needs to be rewritten to
consume `ctx.identity` instead of its current direct references — and
someone has to coordinate that across all feature owners.

The cost of building the seam now, when there are 4–5 features to plug
in, is modest. The cost of building it later, when there are 20, is
enormous.

## 11. The "we don't have customers asking for this" objection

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

If we don't build the plugin system, those 53 stories need a
different path: either they slip past V2.0, or they land as
hardcoded middlewares in `main.rs`. Both options are defensible —
the first costs scope, the second costs structure. The plan as
drafted assumes plugins; flipping that assumption is a real
decision, just one worth making consciously rather than by default.

## 12. The pitch in one paragraph

> Most production gateways converge on a plugin system as they grow —
> Envoy, Kong, Nginx, Traefik, Tyk, APISIX, LiteLLM, Cloudflare AI
> Gateway. Configurable and extensible are related but distinct
> properties; nanogateway today is configurable, and a plugin seam
> would add the extensibility piece. Building it now, with ~5 features,
> is modest work; building it later, after many features are
> entangled in `main.rs`, is significantly larger and ships nothing
> new during. The v2 plan as drafted tags 53 of 97 V2.0 stories
> (55%) as `PLUGIN-T2` (§4.2), so the assumption of a plugin system
> is implicit in the roadmap. The question worth deciding consciously
> is whether to build that seam intentionally, or end up shaping it
> ad-hoc as features accumulate.

## Appendix A. Why the demo branch was shaped the way it was (and what's worth criticizing about that)

The branch posted as PR #126 is a single ~10K-LOC demonstration
containing six plugins, the framework crate, the test harness, hot
reload, two design docs, and a Tier 3a + Tier 3b demonstration. The
PR description states explicitly that **it is not a merge candidate**
— the intent is to use it as a proof-of-concept for the plugin
framework, then split it into 5–9 small, mergeable PRs (or discard
it entirely if the direction isn't right).

That shape was deliberate. It's also worth criticizing on its own
terms. Both directions are written below.

### The argument *for* a kitchen-sink artifact

A sharper way to frame the principle: **architecture decisions are
most useful when they make predictions you can test by building.**
A trait diagram, on its own, doesn't predict anything specific. A
spike implementation predicts something concrete — "if I build a
second plugin against this trait, will it compose cleanly, or will
I find a primitive that's missing?" — and the answer is verifiable
in code.

This is not a new observation. Fred Brooks made it the title of
Chapter 11 of *The Mythical Man-Month* (1975) — **"Plan to Throw
One Away"** — and stated the principle directly:

> "The management question, therefore, is not *whether* to build a
> pilot system and throw it away. You will do that. The only
> question is whether to plan in advance to build a throwaway, or
> to promise to deliver the throwaway to customers. […] Hence plan
> to throw one away; you will, anyhow."
>
> — Frederick P. Brooks Jr., *The Mythical Man-Month* (1975),
> Ch. 11, p. 116

Brooks's "pilot system" is what we'd call a spike today. His point
is that the first attempt at any non-trivial system is *the design
process*, not an early version of the final product — the act of
building it is what teaches you what the final design needs to be.

The point is especially sharp for **framework** design, which the
literature treats as a distinct, harder discipline than building
applications. The canonical statement is in the *Design Patterns*
book — the Gang of Four explicitly call this out:

> "applications are hard to design, toolkits are harder, and
> frameworks are the hardest to design."
>
> — Gamma, Helm, Johnson, Vlissides, *Design Patterns: Elements of
> Reusable Object-Oriented Software* (1994), Introduction

And the canonical prescription for **how** to design a framework
comes from Don Roberts and Ralph Johnson's "Evolving Frameworks: A
Pattern Language for Developing Object-Oriented Frameworks" (1996),
whose first pattern is **"Three Examples"**:

> "The general rule is: build an application, build a second
> application that is slightly different from the first, and
> finally build a third application that is even more different
> than the first two. Provided that all of the applications fall
> within the problem domain, common abstractions will become
> apparent."
>
> — Roberts & Johnson, *Evolving Frameworks*, PLoP 1996

This is the literature's settled answer to "how do you design a
framework?" — you don't, directly. You build three applications,
look at what they share, and *extract* the framework from them.
The frameworks that compose well are the ones that emerged from
multiple concrete uses; the ones that don't are the ones designed
top-down from a single use case or no use case at all. This is
the rule of three for framework abstraction — closely related to
(and originating) the rule of three for refactoring, which Martin
Fowler later popularized in *Refactoring*.

Our cross-plugin coordination doc is doing exactly the Three
Examples exercise — walking the trait through 15 plugin scenarios
to see which primitives are common, which are missing, which are
specific to one plugin and shouldn't be in the trait. The demo
branch with six concrete plugins is the *Plan to Throw One Away*
pilot. Together they're the framework-design discipline Brooks,
the GoF, and Roberts-Johnson all spent decades arguing for.

Most up-front architectural work doesn't generate that kind of
learning, which is why design discussions can feel productive
without changing outcomes much. The teams that ship coherent
frameworks (Tokio, axum, Bevy, the Rust language itself) tend to
treat "build N things against this and see what breaks" as part of
the design process, not a follow-up to it. The Rust RFC process
captures this institutionally: reference implementations are
expected before stabilization, in part because the language team
found that design-by-discussion alone produces traits that don't
compose well in practice.

Linus Torvalds said the same thing more compactly on the Linux
kernel mailing list (May 2, 2000):

> "Talk is cheap. Show me the code."
>
> — Linus Torvalds, [LKML, 2000-05-02](https://lkml.org/)

Framework work is uniquely susceptible to "one-use-case design
disease." When you build a framework around a single application of
it, every assumption you make is shaped by that one application's
needs. You don't know which parts of your trait are load-bearing and
which are accidents until a second use case forces the question. The
only way to find out is to build the second use case.

The history of widely-used Rust crates is full of this pattern:

- **`tower::Service`** evolved across multiple iterations as its
  authors worked out how the trait should compose. The current shape —
  with `poll_ready` for capacity/backpressure signaling separate from
  `call` for request execution — was designed deliberately rather than
  retrofitted; the [Tokio team's "Inventing the Service trait"
  blog](https://tokio.rs/blog/2021-05-14-inventing-the-service-trait)
  walks through the design reasoning. The broader lesson holds: the
  trait took time to stabilize across multiple uses before its shape
  felt settled, and the [trait
  reference](https://docs.rs/tower-service/latest/tower_service/trait.Service.html)
  documents the result.
- **`std::future::Future`** — Rust intentionally delayed stabilizing
  async/await to let multiple executor implementations and
  application shapes inform the trait's surface before locking it in.
- **`tokio::AsyncRead` / `AsyncWrite`** were redesigned in the
  [tokio 0.3 release](https://tokio.rs/blog/2020-10-tokio-0-3) — the
  new `ReadBuf` shape replaced the old `&mut [u8]` argument to fix
  soundness issues around uninitialized memory that became evident
  only after the original design was in widespread use.
- **React Hooks** were a retrofit of class-component behavior. They
  exist because the class-component design — built when there was
  effectively one model of stateful component — couldn't accommodate
  use cases (memoization, side-effect cleanup, composition) that
  surfaced after years of class-component code.

The principle this points at: **a framework's surface area is only
trustworthy after it's been pressure-tested against multiple
applications.** If you ship the framework + one plugin, you almost
certainly have a framework over-fit to that one plugin. When the
second plugin lands, you discover that the trait needs a method you
didn't include, a phase you didn't model, a mutation that wasn't
allowed.

### How the demo branch helped validate the trait shape

Each plugin built on the demo branch surfaced something the framework
as initially drafted didn't have, or hadn't gotten right:

1. **Rate-limit** drove the initial trait shape — `Phase::PostAuth`,
   `Decision::{Continue, Reject}`, `RequestCtx::tags`. Looked complete.
2. **VCR** required `Decision::Reject` to be renamed `Decision::Respond`
   because cassette replay returns success responses, not denials.
   It also required a *response-side* phase, which didn't exist —
   adding `Phase::OnResponseEnd` was the change.
3. **Pricing** required the response phase to support **streaming**
   responses, not just buffered ones. That drove the tee channel
   (`STREAM_CHANNEL_DEPTH = 8`) and the
   `wants_buffered_response` opt-in.
4. **Bearer auth** required plugins to publish typed values into the
   downstream request's `http::Extensions`. That added
   `RequestCtx::pending_extensions` to the framework.
5. **Tier 3a (abi_stable)** drove the `BuiltPlugin::with_handle` /
   `take_handle` pattern for type-erased handles (VCR exposes its
   `BlobStore` so the admin port can serve cassette deletion).
6. **Tier 3b (WASM)** mostly exercised the existing shape rather than
   forcing changes; the design-doc work surfaced the open questions
   around proxy-wasm host adapters that would come up at production
   time, but didn't drive framework deltas in this round. (Honest
   accounting: this one is the weakest of the six in terms of
   forcing framework change.)

Five-ish framework changes that wouldn't have surfaced from rate-limit
alone. If we'd shipped the framework with only rate-limit behind it,
each of the others would have arrived as a "we also need to change
the framework to support X" PR — repeated framework churn, all
landing post-V2.0 commitment. Building several plugins on one branch
*before* settling the framework lets the trait surface be informed
by multiple use cases rather than one. That's not "battle-tested" —
six plugins isn't a stress test — but it's informed by more than one
example, which is more than rate-limit-alone would give.

### The argument *against* the kitchen-sink shape

The shape has real costs, and they're worth naming honestly.

**It's hard to review.** "10K LOC is unreviewable" is a fair
observation even when the artifact is explicitly labelled "not for
review." Senior engineers gate the codebase, and a large branch with
a "trust me, just look" framing is a hard ask regardless of intent.
The procedural objection isn't necessarily deflection — it can be a
real constraint, and probably was at least partly.

**It can invite procedural deflection.** Even reviewers who would
otherwise engage with the architecture have an easy exit ramp ("this
is too big to evaluate"). That makes the conversation harder than
it needed to be, and the artifact's shape contributes to that.

**It can hide bad early decisions.** When a lot of working code lands
in one place, the mass can obscure that the trait shape was wrong
somewhere. Six specific plugins is also not a representative sample
of all plugins customers will eventually want — the trait is informed
by what was built, not by what wasn't, and there's selection bias in
that.

**The plugins themselves vary in quality.** Bearer auth has no unit
tests in its own crate. The VCR design diverged from the original
spec partway through. The Tier 3a `mem::transmute` lifetime extension
is a documented soundness shortcut. Each of these would likely have
been caught in a smaller, focused PR with a single reviewer; the
larger shape spread attention thin, and quality on the periphery
suffered as a result.

**The framing in the commit message and PR description was sharper
than it needed to be.** The commit opens with *"We need to do TOP
WORK on this and stop shipping the hardcoded-middleware status quo"*
and the PR description echoes *"We need to stop shipping hardcoded
middleware and commit to a plugin-delivery direction."* The technical
content of both lines is defensible, but "status quo" reads as a
characterization of whoever wrote the current code — and they're
sitting in the review. Less rhetorical sharpening would have made the
substantive argument easier to land.

### A better shape, in retrospect

A more disciplined version of the same exercise would have been:

1. **Three or four "spike" branches**, each ~500-1000 LOC, each
   implementing a single plugin against a deliberately minimal
   trait. **Explicitly throwaway** — not merge candidates, not even
   review candidates. Each spike is a question: "would the trait need
   to change to support this?" The output is a list of trait deltas,
   not code.
2. **A short design doc** — the kind a reviewer can read in 20 minutes
   — that consolidates the trait deltas, picks the final shape, and
   explains the tradeoffs. Some version of this exists in the
   `tensorzero-v2-plugin-trait-impl-summary.md` doc but is more
   abstract.
3. **A single small PR landing the framework** with one canonical
   plugin (rate-limit). Reviewable in 2 hours. Lands the trait surface
   as the seam decision, separate from any feature decisions.
4. **Subsequent PRs landing one plugin per PR**, each ~1-2K LOC, each
   reviewed by a feature owner. Each PR builds confidence the framework
   shape was right.

That order ships the seam in a reviewable form *first*, validates it
plugin-by-plugin *afterward*, and never asks a reviewer to swallow
10K LOC. The substance of the work is the same; the delivery shape
is what changed.

The honest reason the demo branch didn't take that shape: it was
easier to keep building plugins than to stop, write the consolidated
design doc, and open the procedural conversation up front. That's a
tactical choice, not a strategic one. The strategic argument
(framework work benefits from multiple use cases) holds up; the
validation method (one large branch instead of three smaller spikes)
is the part worth doing differently next time.

For future architectural work of this shape, the
spikes → design-doc → small-PR sequence is probably the more
reviewable path, even if it takes more upfront discipline. The
substance survives either way; what changes is whether reviewers can
engage with it.

### The harder version of the point

A practical reframing, worth keeping handy for any future "should
we build a plugin system?" conversation:

**A conversation about whether to build a plugin system is most
useful once a few spikes exist to discuss.** When the spikes have
been built, the design conversation has concrete material: which
primitives were needed, which weren't, which gaps surfaced. When
the spikes haven't been built, the conversation tends to circle
back to opinions about the abstract shape, which is harder to
converge on.

The cross-plugin coordination doc
(`design/cross-plugin-coordination.md`) is what doing this kind of
work generates — 15 use cases walked through, three concrete gaps
identified in the trait (`Phase::OnError`, `ChunkDecision::Terminate`,
typed `ctx.shared`), each gap predicting a specific class of plugin
the current trait can't express. Those predictions are testable:
build one of those plugins, see whether the trait composes for it.
That's the kind of architectural work that tends to change outcomes
the most per hour spent.

The work that tends to change outcomes the least — diagrams without
spikes, PRO/CON tables without implementations, roadmaps without
prototypes — is the kind that's easy to produce and easy to debate
without converging. Worth being honest that a fair fraction of what
this document set produced over its drafting history was that kind,
and that the load-bearing parts are the ones grounded in concrete
code: the reference implementations in §1b, the cross-plugin worked
example in `cross-plugin-coordination.md` §2b, the demo branch's
actual trait and its actual plugins.
