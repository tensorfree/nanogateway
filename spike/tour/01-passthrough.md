# Chapter 1 — Passthrough

← [Back to tour](README.md) · Next: [Enrichment](02-enrichment.md)

> **Code references in this chapter:**
> [`src/providers/anthropic.rs`](../src/providers/anthropic.rs) ·
> [`src/domain/provider.rs`](../src/domain/provider.rs) ·
> [`src/wire/passthrough.rs`](../src/wire/passthrough.rs)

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
4. Stream the SSE response back, byte for byte.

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
  (streamed), and (later) gRPC, stdio. The NoOp reads exactly one bit — *did the
  caller ask to stream?* — **from the request** (the client's per-call choice),
  and pipes the response to match. (Not a Provider fact; whether a deployment
  *supports* streaming is a capability for later.) *Used this chapter.*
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
**Transport**.* The NoOp short-circuits all of it — it reads the Transport shape
and relays bytes to the Provider.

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
// A Provider is just a destination: an id, where it lives, and HOW bytes reach
// it (the Transport). That is all a NoOp passthrough needs.
pub struct LlmProvider {
    pub id: ProviderId,        // "anthropic" — the URL segment that selects it
    pub hostname: Hostname,    // api.anthropic.com
    pub protocol: Protocol,    // how we connect: HTTP (gRPC / stdio later).
                               // NOTE: streaming (SSE) is per-REQUEST, not here.
    // ...Deployments (Model × WireFormat) come later; a passthrough needs none.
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

The relay never parses the call's *semantics* — no `UnifiedCall`, no wire
format, no model. The **one** thing it reads is the **transport shape: did the
caller ask to stream?** That's the client's per-call choice, signaled in the
**request** (`stream: true` / `Accept: text/event-stream`) — so we detect it
*there*, not from Provider config (streaming isn't a Provider property; some
deployments support it, some don't — a capability concern for later). Knowing
the shape, the relay pipes the response back the matching way: one body, or SSE
chunks as they arrive.

```rust
async fn proxy(req: Request, provider: &LlmProvider) -> Response {
    // The ONE transport-shape fact, read from the REQUEST (the caller opts into
    // streaming). NOT from provider config; NOT the call's semantics.
    let streaming = req.wants_streaming();   // `stream: true` / Accept header
    relay(req, provider, streaming).await    // SSE pipe if streaming, else unary
}
```

## How do we test this?

Two layers — and you almost never need the second.

**Inside / logical — assert the *decision*.** A request is just data; the
gateway's job is to decide *what to do* with it. So we hand it a request and
read the **Action** it produces — `Reject(404)`, `Reject(401)`, `Forward(…)` —
with **no client, no socket, no upstream.** A scenario is `{request} → expected
Action`, and the whole test file is one line; the expectations live in YAML
([`scenarios/01-passthrough.yaml`](../scenarios/01-passthrough.yaml)):

```yaml
providers: ["anthropic", "openai"]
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

```rust
#[test]
fn decisions() { passthrough::check("scenarios/01-passthrough.yaml"); }
```

This is the gateway's `opa test`: test the *config's behavior* without running
it. (Envoy's route-check tool tests routes; OPA/Cedar test policy decisions; we
test the gateway's whole decision — routing *and* governance — the same way.)
It works because **producing an Action is separate from executing it** — the
decision is a value you can assert.

**Outside / real — assert the *execution*.** Executing a `Forward` means relaying
to the upstream. That relay sits behind a trait — a **`Forwarder`** — because
*how* it relays (connection pools, TLS, reqwest/hyper, retries) will change and
the gateway shouldn't care:

```rust
#[async_trait]
trait Forwarder { async fn forward(&self, req: &Request, upstream: &Upstream) -> Response; }
```

Production ships an `HttpForwarder`. Tests swap a **`RecordingForwarder`** — the
[`httptest.NewRecorder`](https://pkg.go.dev/net/http/httptest#NewRecorder) analog:
it records what the gateway dialed and returns a canned response, **no network**.
The *same* YAML drives it — now asserting the real response status and that the
gateway dialed exactly the right upstream (and a rejected request dials *nothing*):

```rust
#[tokio::test]
async fn served() { passthrough::check_served("scenarios/01-passthrough.yaml").await; }
```

The split mirrors the architecture: the **decision** (Action) is tested logically
from the inside; the **execution** (the Forwarder) is tested through a recorder
from the outside. Most chapters only ever touch the inside layer.

## What this admits — use cases + tests possible now

**Use cases you can build at this stage:**

- ✅ Call Haiku (or any Anthropic model) through the gateway with your own key —
  a working NoOp proxy. The customer's integration cost is one line: `base_url`.
- ✅ Add a second provider (`openai`) — config references it by name; the route
  `/v1/proxy/openai/…` appears, projected from the provider. No core change.
- ✅ TLS termination, connection pooling, request-size limits — transport-level,
  not call-semantics.
- ✅ Swap the destination for tests — `forward` is just a function over a Provider.

**Tests you can write at this stage** — no HTTP server needed; it's a function:

```rust
#[tokio::test]
async fn passthrough_forwards_bytes_unchanged() {
    let provider = anthropic::build();      // the known destination, from code
    let input = b"any opaque payload".to_vec();
    let out = proxy(input.clone(), &provider).await;
    assert_eq!(out, mock_provider_echo(input));   // bytes survive the trip
}
```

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

A NoOp passthrough is real and useful — but **blind**. It acts on transport
facts (the provider in the URL, TLS, size); it cannot act on anything *inside*
the call. The moment you want to attribute cost to "that Haiku call," route to a
cheaper model, or rate-limit `gpt-5` separately from `claude-haiku`, you must
learn something about the call — starting with the cheapest possible thing:
**observe the response without changing the request.** That's Chapter 2.
