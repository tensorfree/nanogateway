# Chapter 1 — Passthrough

← [Back to tour](README.md) · Next: [Enrichment](02-enrichment.md)

> **Code references in this chapter:**
> [`src/passthrough.rs`](../src/passthrough.rs) (the Gateway — `decide` + `serve`) ·
> [`src/core/transport/forward.rs`](../src/core/transport/forward.rs) (the `Forwarder` + `HttpForwarder`) ·
> [`src/providers/anthropic.rs`](../src/providers/anthropic.rs) ·
> [`src/domain/provider.rs`](../src/domain/provider.rs)

## Calling Haiku through the gateway

A developer has an app that calls **Claude Haiku** with the Anthropic SDK and
their **own Anthropic API key**. They want to route it through our gateway. The
*only* change they make:

```python
client = anthropic.Anthropic(
    api_key="sk-ant-…",                              # their OWN key, unchanged
    base_url="https://tensorzero.acme.com/v1/proxy/anthropic",  # ← the one line that changed
)
client.messages.create(
    model="claude-haiku-4-5",
    max_tokens=100,
    messages=[{"role": "user", "content": "hi"}],
)
```

The SDK does exactly what it always does — it just aims at a different host. The
request that lands on the gateway is the **normal Anthropic request**, prefixed
with where it's going:

```
POST https://tensorzero.acme.com/v1/proxy/anthropic/v1/messages
x-api-key: sk-ant-…
anthropic-version: 2023-06-01
content-type: application/json

{"model":"claude-haiku-4-5","max_tokens":100,"messages":[{"role":"user","content":"hi"}]}
```

What should the gateway do? For this chapter: **nothing to the call itself.** The
basics — a **NoOp reverse proxy**: a faithful relay that fronts the upstream
provider. (*Reverse* proxy because it fronts the *servers* — the customer
addresses it *as if it were Anthropic*; a *forward* proxy fronts clients and is
configured on the caller's side. The `base_url` swap is exactly "address the
reverse proxy as the service.") Concretely it:

1. Read the path `/v1/proxy/anthropic/v1/messages`. The first segment after
   `/v1/proxy/` is the **provider**: `anthropic`. The rest — `/v1/messages` — is
   the SDK-native path, untouched.
2. Look up `anthropic` → its real host, `api.anthropic.com`.
3. Forward `POST api.anthropic.com/v1/messages` with the body **and headers
   (including the caller's `x-api-key`) exactly as received**.
4. Stream the response back, byte for byte — a single JSON body, or SSE chunks
   if the caller asked to stream (`stream: true`). The relay pipes whatever comes.

The gateway never reads the body. It doesn't know the model is Haiku, doesn't
touch the credentials, doesn't parse anything. It moves bytes.

## What the example forces — and what it doesn't

Walk the NoOp and ask *what is the minimum the gateway must know* to do it:

| To do this… | …the gateway needs | …it does NOT need |
| --- | --- | --- |
| Pick the destination host | the **provider name from the URL** (`anthropic` → `api.anthropic.com`) | to parse the body |
| Forward body + headers | nothing — relay the bytes | the model, the messages, the token count |
| Pass auth through | nothing — the caller's own key rides along | to mint or verify a key |
| Return the response | nothing — relay the bytes back | to understand the response shape |

So the whole chapter needs exactly **one concept: a destination.** The v3 docs
call it a **Provider**. Everything business-domain — the model, a parsed
request, cost, identity — is **not needed yet**, so we don't introduce it.

The tempting wrong answer is to parse the call into a structured request type at
ingress "so we're ready." That's premature: parsing is a cost you pay to
*govern* or *translate*, and we have no reason to yet. A NoOp forwarder lives
entirely on the **network-primitives side** — it has a destination and relays
bytes; it never crosses into "what's inside."

| Option | Foundational object | Why not (yet) |
| --- | --- | --- |
| Parse into a structured request at ingress | `UnifiedCall` first | Premature — we don't need the model or messages to relay. We pay for parsing when we translate (a later chapter). |
| Vendor-specific request structs | `AnthropicRequest`, … | Worse — N×M translation later, for zero benefit now. |
| **Provider + relay the bytes** | the destination | The honest minimum. A working forwarder needs *where to send*, not *what's inside*. |

## The vocabulary (just enough)

A handful of nouns carry the whole tour. The Haiku example already contains them
— Chapter 1 only *uses* the first two:

- **Provider** — a hosted upstream we send to (`anthropic` → `api.anthropic.com`).
  Defined in **code** (host, transport, catalog are vendor facts); config only
  references it by name. *Used this chapter.*
- **Transport** — *how the bytes move*: HTTP request/response (unary) vs SSE
  (streamed), and (later) gRPC, stdio. The NoOp doesn't even *read* it — the
  forwarder pipes the upstream's response bytes back as they arrive, which is the
  same code path for a single JSON body and an SSE stream. (Streaming is the
  client's per-call choice, carried in the body the relay forwards untouched;
  whether a deployment *supports* streaming is a Provider/Deployment capability
  for later.) *Used this chapter.*
- **Model** — what the caller asked for (`claude-haiku-4-5`). A *capability*
  name. The NoOp never reads it. *Later.*
- **Wire Format** — the *body encoding* (Anthropic Messages, OpenAI Chat
  Completions): the bridge between raw bytes and parsed meaning. Distinct from
  Transport — one is *what the body says*, the other is *how bytes travel*. The
  NoOp stays on the bytes side and never crosses it. *Later.*
- **Deployment** — the operational binding **Model × Provider × Wire Format**
  (`claude-haiku-4-5 @ anthropic`, Anthropic Messages). Where routing, cost, and
  translation will attach. *Later.*

The shape to remember: *the caller wants a **Model**; the gateway dispatches to a
**Deployment** (that Model on a **Provider** in a **Wire Format**), over a
**Transport**.* The NoOp short-circuits all of it — it relays bytes to the
Provider and pipes the answer back.

## The configuration

We build the config up one step at a time. Step one — a NoOp for a provider is
**one line**:

```toml
# config.toml
providers = ["anthropic"]      # public Anthropic, all defaults
```

You name the provider; the code already knows the rest (its host, how to reach
it). Listing it is what makes `/v1/proxy/anthropic/…` exist — no provider, no
route. That's the common case, done.

Step two — **override the defaults** when you need to: a corporate proxy, a
PrivateLink endpoint, a regional gateway, a self-hosted Anthropic-compatible
backend, or a CI mock. The *kind* keeps the format + catalog; the *instance*
overrides the operational bits:

```toml
[providers.my-claude]
kind     = "anthropic"                  # speaks Anthropic Messages, its catalog
base_url = "https://vllm.internal/v1"   # override the default host
```

**Code ships the default (public); config overrides when you need to.** That's
the pattern for everything in this system — and the only two knobs you've met so
far. Each later chapter adds one more step to this same config.

## The code

The provider's vendor facts — the wire format it speaks, its model catalog, and
its default host — live in **code**, shipped by the provider itself. That's why
config only needs a *name*: the defaults are already there.

→ [`src/providers/anthropic.rs`](../src/providers/anthropic.rs) ·
[`src/domain/provider.rs`](../src/domain/provider.rs)

```rust
// A Provider is a code-owned destination. For a NoOp the gateway needs only the
// id (the URL segment that selects it), the hostname, and the Transport. The
// catalog + sdk_paths are vendor facts used to PROJECT the route; a passthrough
// reads no further (never the body).
pub struct LlmProvider {
    pub id: ProviderId,                     // "anthropic" — the URL segment that selects it
    pub hostname: Hostname,                 // api.anthropic.com
    pub transport: Transport,               // HTTP + SSE (gRPC / stdio later)
    pub deployments: Vec<ModelDeployment>,  // Model × WireFormat catalog — NOT read by a NoOp
    pub sdk_paths: Vec<RoutePath>,          // SDK-native paths accepted (/v1/messages)
}
```

Two fields you might expect are deliberately **absent** (the spike surfaced both
as doc bugs):

- **No `region`** (FINDING F27). The v3 vocabulary is **Data Boundary** /
  Jurisdiction — a compliance concept. A cloud region is an infra detail of
  *where a Deployment runs*, not a Provider primitive.
- **No `speaks: Vec<WireFormatId>`** (FINDING F28). Wire format is a property of
  a **Deployment** (the `Model × Provider × WireFormat` binding) — Claude is
  Anthropic-Messages@anthropic *or* Converse@bedrock, fixed by the (Model,
  Provider) pair, not a list on the Provider. And a NoOp needs no wire format at
  all: it never parses.

The gateway produces exactly one **decision** per request — a `ReactiveAction` —
and never parses the body:

```rust
// src/passthrough.rs
pub fn decide(&self, req: &Request) -> ReactiveAction {
    // 1. No provider serves this path → Reject(404).
    let Some(provider) = self.provider_for(&req.path) else {
        return ReactiveAction::Reject { status: StatusCode(404), .. };
    };
    // 2. A passthrough relays the caller's OWN key; none present → Reject(401).
    if !req.headers.has_api_key() {
        return ReactiveAction::Reject { status: StatusCode(401), .. };
    }
    // 3. Forward to the provider's host + the SDK path (proxy prefix stripped).
    ReactiveAction::Forward { upstream: /* host + /v1/messages */ }
}
```

Executing a `Forward` is the only place bytes touch the network — and it sits
behind the `Forwarder` seam. The live `HttpForwarder` relays the request (body +
headers, the caller's key along for the ride) and **streams the response back
chunk-by-chunk** — the *same* code path whether the upstream answers with one
JSON body or an SSE stream. It never reads `stream: true`; piping the bytes works
for both.

```rust
// src/core/transport/forward.rs — the real relay (abridged)
async fn forward(&self, req: &Request, upstream: &Upstream) -> Response {
    let resp = self.client.request(method, url).headers(..).body(req.body).send().await?;
    let mut stream = resp.bytes_stream();          // unary AND SSE, one path
    while let Some(chunk) = stream.next().await { /* pipe bytes through */ }
}
```

## How do we test this?

We gave the gateway a **way to validate its own configuration** — a suite of
scenarios you run on every config change. A scenario is `{request} → expected
Action`, and you run it against a **gateway you pass in**, in either of two
layers, over the same YAML
([`scenarios/chapter-1/passthrough.yaml`](../scenarios/chapter-1/passthrough.yaml)):

```yaml
scenarios:
  - name: wrong provider → 404
    request: { method: POST, path: /v1/proxy/nope/v1/messages }
    expect:  { reject: 404 }
  - name: no API key → 401
    request: { method: POST, path: /v1/proxy/anthropic/v1/messages }
    expect:  { reject: 401 }
  - name: valid → forward
    request: { method: POST, path: /v1/proxy/anthropic/v1/messages,
               headers: { x-api-key: "sk-ant-test" } }
    expect:  { forward: { host: api.anthropic.com, path: /v1/messages } }
  - name: change the URL → a different provider
    request: { method: POST, path: /v1/proxy/openai/v1/chat/completions,
               headers: { authorization: "Bearer sk-oai" } }
    expect:  { forward: { host: api.openai.com, path: /v1/chat/completions } }
```

> **A capability no other gateway ships.** Envoy's route-check tool tests
> *routes*; OPA/Cedar test *policy decisions*; KrakenD has integration specs —
> but none let a customer write a scenario suite that validates the **whole
> gateway's decision** (routing *and* governance) on config change, with no
> server. That's the point of treating the decision as a value.

**Inside / logical — assert the *decision*.** Hand the gateway a request, read
the **Action** it produces — `Reject(404)`, `Reject(401)`, `Forward(…)` — with
no client, no socket, no upstream. It works because **producing an Action is
separate from executing it**: the decision is a value you can assert.

```rust
#[tokio::test]
async fn decisions() {
    let gw = Gateway::with_providers(&["anthropic", "openai"]);   // the subject under test
    run(&gw, SCENARIOS, Mode::Internal).await;
}
```

**Outside / real — assert the *execution*.** Executing a `Forward` means relaying
to the upstream. That relay sits behind a trait — a **`Forwarder`** — because
*how* it relays (connection pools, TLS, retries) will change and the gateway
shouldn't care:

```rust
#[async_trait]
trait Forwarder { async fn forward(&self, req: &Request, upstream: &Upstream) -> Response; }
```

Production ships an `HttpForwarder`; tests pass a **`RecordingForwarder`** — it
records what the gateway dialed and returns a canned response, **no network**.
The *same* scenarios now assert the real response status and that the gateway
dialed exactly the right upstream (and a rejected request dials *nothing*):

```rust
#[tokio::test]
async fn served() {
    let gw = Gateway::with_providers(&["anthropic", "openai"]);
    run(&gw, SCENARIOS, Mode::External).await;   // same YAML, different lens
}
```

**External, with real calls — record & replay by *run*.** When you *do* call a
real upstream, the `Forwarder` is also where you **record**: `Recorder` wraps the
real forwarder, times it (latency, free), and persists the response; `Replayer`
serves it back later — `Fulfill` with no network. And because LLM responses are
non-deterministic, recordings are keyed by **run**: record the *same* call many
times (`TENSORZERO_CASSETTE_RUN_ID = a, b, …`), then replay any run
deterministically — the rung between "one live call (might get lucky)" and a
full eval. (See `tests/recorder.rs`, FINDING F32.)

Because the **gateway is the input**, the same scenarios validate any config —
which is exactly what makes the next part work.

**Hot reload — validate the *new* config.** A gateway is built **from config**
(`Gateway::from_config`), so "send a new config" is just building the next
generation. Override anthropic's `base_url` and the *same request* forwards
somewhere new — proven inside and outside:

```rust
let gen1 = Gateway::with_providers(&["anthropic", "openai"]);          // → api.anthropic.com
let gen2 = Gateway::from_config(&reloaded);   // anthropic base_url = my-proxy.internal
run(&gen2, RELOADED, Mode::Internal).await;   // → my-proxy.internal
run(&gen2, RELOADED, Mode::External).await;   // and the recorder confirms the dial moved
```

The split mirrors the architecture: the **decision** is tested logically from
the inside; the **execution** through a recorder from the outside; and a config
change is just a new gateway you re-run the suite against. Most chapters only
ever touch the inside layer.

## What this admits — use cases + tests possible now

**Use cases you can build at this stage:**

- ✅ Call Haiku (or any Anthropic model) through the gateway with your own key —
  a working NoOp proxy. The customer's integration cost is one line: `base_url`.
- ✅ Add a second provider (`openai`) — config references it by name; the route
  `/v1/proxy/openai/…` appears, projected from the provider. No core change.
- ✅ TLS termination, connection pooling, request-size limits — transport-level,
  not call-semantics.
- ✅ Swap the destination for tests — `forward` is just a function over a Provider.

**Tests you can write at this stage** — no HTTP server needed; the decision is a
value and the relay is behind a trait:

```rust
let gw = Gateway::with_providers(&["anthropic", "openai"]);
run(&gw, SCENARIOS, Mode::Internal).await;   // decision, no socket: 404 / 401 / Forward
run(&gw, SCENARIOS, Mode::External).await;   // execution, no network: assert the exact upstream dialed
```

And a real end-to-end call (key from `$ANTHROPIC_API_KEY`) lives in
[`examples/anthropic_sse.rs`](../examples/anthropic_sse.rs) — a single response
plus a live SSE stream, through this same gateway.

**Use cases you CANNOT build at this stage** (these motivate the rest of the tour):

- ❌ Route to a *cheaper* model than the caller asked for — we never read the
  model. → needs **enrichment** (Chapter 2) then **routing**.
- ❌ Let an OpenAI-SDK customer reach an Anthropic backend — needs understanding
  *both* formats and translating. → **Chapter 4**.
- ❌ Rate-limit or attribute cost per model — same reason: nothing parsed. →
  **Chapter 2 → 3**.
- ❌ Authenticate the caller and reject — no decision / short-circuit mechanism.
  → **Chapter 3**.

## What we noticed

A faithful reverse proxy is the **floor**, not a footnote. It relays the request
and streams the response back byte-for-byte — every header, the caller's key, the
SSE framing, untouched. A gateway that can't do *that* cleanly has no business
doing anything fancier. Chapter 1 clears the bar.

But it's **blind**: it relays the bytes without ever reading them *as data*. It
acts on transport facts (the provider in the URL, TLS, size) and never parses
what's inside the call — or the response. The moment you want to attribute cost
to "that Haiku call," route to a cheaper model, or rate-limit `gpt-5` separately
from `claude-haiku`, you have to learn something about the call — starting with
the cheapest possible thing: **observe the response without changing the
request.** That's Chapter 2.
