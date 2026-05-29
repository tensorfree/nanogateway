# Chapter 1 — Passthrough

← [Back to tour](README.md) · Next: [Enrichment](02-enrichment.md)

> **Code references in this chapter:**
> [`src/providers/anthropic.rs`](../src/providers/anthropic.rs) ·
> [`src/domain/provider.rs`](../src/domain/provider.rs) ·
> [`src/wire/passthrough.rs`](../src/wire/passthrough.rs)

## Start from a concrete example

A developer has an app that calls **Claude Haiku** with the Anthropic SDK and
their **own Anthropic API key**. They want to route it through our gateway. The
*only* change they make:

```python
client = anthropic.Anthropic(
    api_key="sk-ant-…",                              # their OWN key, unchanged
    base_url="https://gw.acme.com/v1/proxy/anthropic",  # ← the one line that changed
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
POST https://gw.acme.com/v1/proxy/anthropic/v1/messages
x-api-key: sk-ant-…
anthropic-version: 2023-06-01
content-type: application/json

{"model":"claude-haiku-4-5","max_tokens":100,"messages":[{"role":"user","content":"hi"}]}
```

What should the gateway do? For this chapter: **nothing to the call itself.** It
is a **NoOp** — a faithful relay:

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

Four nouns will carry the whole tour. The Haiku example already contains all of
them — Chapter 1 only *uses* the first:

- **Provider** — a hosted upstream we send to (`anthropic` → `api.anthropic.com`).
  Defined in **code** (its host, transport, catalog are vendor facts); config
  only references it by name. *This chapter needs only this.*
- **Model** — what the caller asked for (`claude-haiku-4-5`). A *capability*
  name. The NoOp never reads it.
- **Wire Format** — the on-the-wire encoding (Anthropic Messages, OpenAI Chat
  Completions). The "bridge" between raw bytes and parsed meaning. The NoOp
  stays on the bytes side and never crosses it.
- **Deployment** — the operational binding **Model × Provider × Wire Format**
  (`claude-haiku-4-5 @ anthropic` speaking Anthropic Messages). This is where
  routing, cost, and translation will attach in later chapters.

The shape to remember: *the caller wants a **Model**; the gateway dispatches to a
**Deployment** (that Model on a **Provider** in a **Wire Format**).* The NoOp
short-circuits all of it — it just relays to the Provider.

## The configuration

The operator's config for this chapter is one line of intent — *which Providers
to expose* — and **no plugins**:

```toml
# config.toml — a pure NoOp passthrough gateway.

# Expose these (code-defined) providers. Each projects /v1/proxy/{name}/… onto
# the gateway surface. No provider, no route. The vendor's host/transport/
# catalog are NOT here — config references, code defines (F13).
providers = ["anthropic"]

# The middleware chain is EMPTY — nothing observes or governs the call yet.
# Later chapters turn behavior on by adding names here; never by editing code.
enable = []
```

That's the whole gateway: a destination, and an empty pipeline. Everything the
rest of the tour adds shows up as **a name in `enable`** (a plugin) or **a name
in `providers`** (a backend) — the core never changes.

## The code

**The provider is the destination — and it's defined in code, not config.** That
`anthropic` resolves to `api.anthropic.com` over HTTP+SSE is a *fact about
Anthropic*; the operator never types it. Config only *references* the provider
by name (`providers = ["anthropic"]`), and the route surface
`/v1/proxy/anthropic/…` is a projection of it: **no provider, no route.**

→ [`src/providers/anthropic.rs`](../src/providers/anthropic.rs) ·
[`src/domain/provider.rs`](../src/domain/provider.rs)

```rust
// A Provider is just a destination: an id, where it lives, and HOW bytes reach
// it (the Transport). That is all a NoOp passthrough needs.
pub struct LlmProvider {
    pub id: ProviderId,        // "anthropic" — the URL segment that selects it
    pub hostname: Hostname,    // api.anthropic.com
    pub transport: Transport,  // how bytes travel: HTTP+SSE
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

The relay declines to parse. The `Pass-Through` Wire Format is honest that it
understands nothing — `model: None`, because we never looked:

→ [`src/wire/passthrough.rs`](../src/wire/passthrough.rs)

```rust
impl WireFormatAdapter for Passthrough {
    fn parse_request(&self, bytes: &[u8]) -> Result<UnifiedCall> {
        Ok(UnifiedCall {
            kind: CallKind::LlmInference,
            model: None,                 // ← we don't know it's Haiku. We didn't look.
            messages: vec![Message { role: "raw".into(),
                                     content: String::from_utf8_lossy(bytes).into_owned() }],
            tool: None,
            max_tokens: None,
        })
    }
    fn serialize_request(&self, call: &UnifiedCall) -> Result<Vec<u8>> {
        Ok(call.messages.first().map(|m| m.content.as_bytes().to_vec()).unwrap_or_default())
    }
}
```

And the gateway at this stage is, conceptually, one line over the resolved
provider:

```rust
async fn proxy(bytes: Vec<u8>, provider: &LlmProvider) -> Vec<u8> {
    forward(bytes, provider).await   // provider from the URL; bytes untouched
}
```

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
