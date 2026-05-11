# Tier 3b → proxy-wasm Migration

## Why migrate

Today (`nanogateway-plugin-wasm` + `nanogateway-plugin-wasm-example`) we ship a hand-rolled WASM host ABI: one `add_header(name_ptr, name_len, value_ptr, value_len)` import, an `alloc(size) -> ptr` and `on_request(path_ptr, path_len) -> i32` export. ~200 LOC end-to-end. Works for the demo; not a contract anyone outside this gateway can target.

**proxy-wasm** is the de facto standard host ABI for WASM filters in HTTP proxies (Envoy, Istio, Kuma, MOSN, Apache APISIX). Specification: [proxy-wasm/spec](https://github.com/proxy-wasm/spec). Migrating means:

- Customer plugins they wrote for Envoy run unchanged on nanogateway.
- Customer plugins they write for nanogateway run unchanged on Envoy / Istio / Kuma.
- We stop owning a guest-facing ABI; we own a host-side adapter against an external contract.

That portability is the entire point of Tier 3b — without it, a customer plugin is locked to nanogateway, which negates the value of WASM sandboxing.

## What changes

### Guest side (`nanogateway-plugin-wasm-example`)

Replace the hand-rolled imports/exports with the `proxy-wasm` Rust SDK.

```toml
# crates/nanogateway-plugin-wasm-example/Cargo.toml
[dependencies]
proxy-wasm = "0.2"
log = "0.4"
```

```rust
// crates/nanogateway-plugin-wasm-example/src/lib.rs
use proxy_wasm::traits::{Context, HttpContext, RootContext};
use proxy_wasm::types::{Action, ContextType};

proxy_wasm::main! {{
    proxy_wasm::set_log_level(proxy_wasm::types::LogLevel::Trace);
    proxy_wasm::set_root_context(|_| -> Box<dyn RootContext> {
        Box::new(DemoRoot)
    });
}}

struct DemoRoot;

impl Context for DemoRoot {}

impl RootContext for DemoRoot {
    fn get_type(&self) -> Option<ContextType> {
        Some(ContextType::HttpContext)
    }
    fn create_http_context(&self, _id: u32) -> Option<Box<dyn HttpContext>> {
        Some(Box::new(DemoFilter))
    }
}

struct DemoFilter;

impl Context for DemoFilter {}

impl HttpContext for DemoFilter {
    fn on_http_request_headers(&mut self, _n: usize, _end: bool) -> Action {
        self.set_http_request_header("x-demo-wasm-plugin", Some("hello-from-wasm"));
        Action::Continue
    }
}
```

That's the entire guest. Compiled to `wasm32-unknown-unknown`, runs identically on Envoy and on our host.

### Host side (`nanogateway-plugin-wasm`)

This is the load-bearing piece. proxy-wasm defines roughly 30 ABI functions the host must implement. For an HTTP-filter-only host (no L4 filter, no shared queues, no clusters), the subset is:

**Lifecycle (mandatory)**
- `proxy_on_context_create(context_id, parent_context_id)`
- `proxy_on_context_finalize(context_id) -> i32`
- `proxy_on_done(context_id) -> i32`
- `proxy_on_log(context_id)`
- `proxy_set_effective_context(context_id) -> i32`

**HTTP filter (mandatory for our use case)**
- `proxy_on_request_headers(context_id, num_headers, end_of_stream) -> i32`
- `proxy_on_request_body(context_id, body_size, end_of_stream) -> i32`
- `proxy_on_request_trailers(context_id, num_trailers) -> i32`
- `proxy_on_response_headers(context_id, num_headers, end_of_stream) -> i32`
- `proxy_on_response_body(context_id, body_size, end_of_stream) -> i32`
- `proxy_on_response_trailers(context_id, num_trailers) -> i32`

**Header manipulation (called by the guest's `set_http_request_header`)**
- `proxy_get_header_map_value(map_type, key_ptr, key_size, return_value_ptr, return_value_size) -> i32`
- `proxy_set_header_map_value(map_type, key_ptr, key_size, value_ptr, value_size) -> i32`
- `proxy_add_header_map_value(map_type, key_ptr, key_size, value_ptr, value_size) -> i32`
- `proxy_remove_header_map_value(map_type, key_ptr, key_size) -> i32`
- `proxy_get_header_map_pairs(map_type, return_ptr, return_size) -> i32`
- `proxy_replace_header_map_pairs(map_type, ptr, size) -> i32`

**Memory + logging (mandatory utilities)**
- `proxy_log(level, ptr, size) -> i32`
- `proxy_get_buffer_bytes(buffer_type, start, length, return_ptr, return_size) -> i32`
- `proxy_set_buffer_bytes(buffer_type, start, length, ptr, size) -> i32`
- `proxy_get_buffer_status(buffer_type, return_length_ptr, return_flags_ptr) -> i32`

**Properties (used by the SDK; can stub to "not found")**
- `proxy_get_property(path_ptr, path_size, return_ptr, return_size) -> i32`
- `proxy_set_property(path_ptr, path_size, value_ptr, value_size) -> i32`

That's ~22 ABI functions for a header-injection-class filter. Each is a `wasmtime::Func::wrap` definition; the implementations are mechanical (read bytes from guest memory, do the operation, write bytes back).

### Mapping into our existing plugin trait

`proxy-wasm`'s `Action::Continue` / `Action::Pause` / "send local reply" map onto our `Decision::Continue` / `Decision::Respond`. The bridging plugin:

```rust
pub struct ProxyWasmPlugin {
    engine: wasmtime::Engine,
    module: wasmtime::Module,
    // One Store per request — proxy-wasm contexts aren't safe to share
    // concurrently across requests in v0.2.x of the SDK.
}

#[async_trait]
impl Plugin for ProxyWasmPlugin {
    fn phases(&self) -> &[Phase] { &[Phase::PostAuth] }

    async fn on_request(&self, ctx: &mut RequestCtx, _phase: Phase) -> Decision {
        let mut host_state = HostState::new(ctx);
        let mut store = Store::new(&self.engine, host_state);
        let instance = self.linker.instantiate(&mut store, &self.module).unwrap();
        let context_id = next_context_id();
        instance.get_typed_func::<(u32, u32), ()>(&store, "proxy_on_context_create")
            .unwrap()
            .call(&mut store, (context_id, 0))
            .unwrap();
        // Push the request headers into the host state so the guest can
        // read them via proxy_get_header_map_pairs.
        store.data_mut().push_headers(&ctx.request.headers);
        let action = instance.get_typed_func::<(u32, u32, u32), i32>(&store, "proxy_on_request_headers")
            .unwrap()
            .call(&mut store, (context_id, ctx.request.headers.len() as u32, 1))
            .unwrap();
        // Pull any header mutations / new entries back out of host state
        // into ctx.request.headers.
        let mutated = store.data_mut().take_request_headers();
        ctx.request.headers = mutated;
        match action {
            0 => Decision::Continue,         // Action::Continue
            _ => /* StopIteration etc. */ Decision::Continue,
        }
    }
}
```

The `HostState` is the load-bearing piece: it holds the request/response headers, body buffers, properties, and dispatches the proxy-wasm imports against them. Concretely a struct like:

```rust
struct HostState<'a> {
    request_headers: HeaderMap,
    response_headers: HeaderMap,
    request_body: BytesMut,
    response_body: BytesMut,
    properties: HashMap<String, Vec<u8>>,
    // Borrowed from RequestCtx for path/method.
    ctx_ref: &'a mut RequestCtx,
}
```

## Effort estimate

- Guest example: ~30 LOC (above). 30 minutes.
- Host adapter: ~600–800 LOC of wasmtime `Func::wrap` definitions + `HostState` plumbing. 1–2 days of careful work.
- Compatibility tests: spin up the official proxy-wasm test suite (`proxy-wasm-test-framework`) against our host to validate ABI compliance. 1 day.
- Removing the custom ABI: deleting our `nanogateway.add_header` import + `on_request` export + `alloc`. Trivial after the new host works.

Total: 3–5 engineer-days for a host that runs the proxy-wasm SDK's "header inject" tutorials end-to-end. **Not** a complete proxy-wasm implementation — full coverage (L4 filters, shared queues, gRPC dispatch) would be weeks.

## What this unlocks

- **Customer plugins are portable.** A plugin a customer ships against Envoy runs unchanged on us. We become a deployment-target choice, not a lock-in.
- **Existing proxy-wasm tutorials and examples just work.** Customers don't have to learn nanogateway-specific WASM patterns.
- **Tooling is shared.** `wasm-pack`, `proxy-wasm-test-framework`, and the broader proxy-wasm ecosystem all apply.

## What this doesn't unlock (still gaps)

- Async-in-guest. proxy-wasm's `on_http_call_response` callback model is the standard way for guests to do async I/O (Redis lookups, external auth), but it's substantial host work to implement. Defer.
- Shared state across guest instances. proxy-wasm has `proxy_get_shared_data` / `proxy_set_shared_data`; mapping these onto our `StateBackend` is straightforward but not in the v0.2 scope.
- Per-tenant resource limits. proxy-wasm doesn't natively limit CPU/memory per filter; we'd add wasmtime resource limiters on the host. Independent of ABI choice.

## When to do it

After the rest of the plugin foundation lands and we have at least one customer or internal team asking for portability. A speculative migration without a real use case adds 800 LOC of host code and a non-trivial maintenance surface for a property no one is currently exercising. The current hand-rolled ABI proves the wasmtime-sandbox-per-request model works; that's the v0.1 deliverable.
