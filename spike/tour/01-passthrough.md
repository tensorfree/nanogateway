# Chapter 1 — Passthrough

← [Back to tour](README.md) · Next: [Crossing the bridge](02-unified-call.md)

> **Code references in this chapter:**
> [`src/domain/targets.rs`](../src/domain/targets.rs) ·
> [`src/wire/passthrough.rs`](../src/wire/passthrough.rs)
>
> **Design docs grounding this chapter:**
> [`targets.md` → Provider](../../design/abstractions-v3/targets.md) ·
> [`targets.md` → Wire Format](../../design/abstractions-v3/targets.md) ·
> [`product.md` → Beyond a proxy](../../design/abstractions-v3/product.md)

## The problem

You want to build a gateway. Bytes come in from a customer, the gateway forwards them to an upstream LLM (OpenAI, Anthropic, whatever), bytes come back, the gateway returns them.

What's the *minimum* you need to express this?

## The design choice

There's a tempting wrong answer: *"parse the call into a structured request type, then forward it."* That's premature. A passthrough gateway never needs to understand what's in the call. It needs exactly one thing: **somewhere to send the bytes.**

The doc names that somewhere a **Provider** ([`targets.md`](../../design/abstractions-v3/targets.md)):

> *"A Provider is a hosted upstream service that exposes some Models over some Wire Formats. Has a hostname, credential mechanism, region…"*

And it names the gap between "raw bytes on the wire" and "structured request we understand" the **Wire Format** — explicitly *"the bridge between network primitives and business-domain concepts."* The crucial corollary, also in the doc:

> *"…provides a generic `Pass-Through` wire format for everything else."*

So the foundational picture is:

```
client ──bytes──▶  gateway ──(Pass-Through wire format)──▶  Provider
                            the bridge is NOT crossed —
                            bytes stay bytes, never parsed
```

The passthrough gateway lives **entirely on the network-primitives side of the bridge.** It has a Provider (a destination) and the `Pass-Through` Wire Format (the bridge it declines to cross). It does *not* have — and does not need — a parsed `UnifiedCall`, a Model, or anything business-domain.

This is the **"gateway as proxy"** baseline, and the strategy doc ([`product.md`](../../design/abstractions-v3/product.md)) is explicit that it's the *narrow* frame everyone starts at:

> *"A classic HTTP proxy attaches at one surface (the LLM call on the wire) using one mechanism per axis — the bytes it sees, the bytes it modifies."*
> *"Anyone who keeps the model rooted in 'gateway for HTTP requests' loses the battle for mission control of AI."*

**Chapter 1 is the narrow frame. The rest of the tour is the journey out of it** — each chapter adds something the passthrough can't express, and shows what concept earns its place to support it.

**What we considered:**

| Option | Foundational object | Why not (yet) |
| --- | --- | --- |
| Parse into a structured request type at ingress | `UnifiedCall` first | Premature — crosses the Wire Format bridge before we have a reason to. A forwarder doesn't need the model, the messages, or the tool. Parsing is cost you pay to *govern* or *translate* — we pay it in Chapter 2. |
| Vendor-specific request structs | `AnthropicRequest`, `OpenAIRequest` | Even more premature, and creates N×M translation later. |
| **Provider + Pass-Through Wire Format** | The destination | The honest minimum. A working forwarder needs *where to send*, not *what's inside*. |

## The code

The destination, per `targets.md`:

→ [`src/domain/targets.rs`](../src/domain/targets.rs)

```rust
pub struct Provider {
    pub id: ProviderId,
    pub hostname: Hostname,        // api.anthropic.com
    pub region: Region,
    pub speaks: Vec<WireFormatId>, // which wire formats it accepts
}
```

The `Pass-Through` Wire Format — the bridge the passthrough declines to cross. It carries opaque bytes and is honest that it understands nothing:

→ [`src/wire/passthrough.rs`](../src/wire/passthrough.rs)

```rust
impl WireFormatAdapter for Passthrough {
    fn parse_request(&self, bytes: &[u8]) -> Result<UnifiedCall> {
        // We carry the bytes; we don't interpret them.
        Ok(UnifiedCall {
            kind: CallKind::LlmInference,
            model: None,            // ← we don't know. We didn't cross the bridge.
            messages: vec![Message { role: "raw".into(),
                                     content: String::from_utf8_lossy(bytes).into_owned() }],
            tool: None,
            max_tokens: None,
        })
    }

    fn serialize_request(&self, call: &UnifiedCall) -> Result<Vec<u8>> {
        // Round-trip: the raw bytes are exactly what we forward.
        Ok(call.messages.first().map(|m| m.content.as_bytes().to_vec()).unwrap_or_default())
    }
}
```

`model: None` is the whole point. The passthrough is a carrier, not a parser. The conceptual gateway at this stage:

```rust
async fn proxy(bytes: Vec<u8>, provider: &Provider) -> Vec<u8> {
    forward(bytes, provider).await   // one Provider; bytes untouched
}
```

> **Spike honesty note.** The spike's `ModelDeployment` currently requires a concrete `model: ModelId`, which doesn't perfectly model the "Model unknown" passthrough case. `targets.md` actually allows this — *"the inner Model may be hidden… the Model is a visibility property"* — so a faithful implementation would make `Deployment.model: Option<ModelId>`. This is a real finding the tour surfaces; see [Chapter 6](06-targets.md) where Deployment is introduced properly.

## What this admits — use cases + tests possible now

**Use cases you can build at this stage:**

- ✅ Forward all traffic to a single configured Provider — a working proxy.
- ✅ TLS termination, connection pooling, request-size limits — transport-level, not call-semantics.
- ✅ Route by *URL path* (`/anthropic/*` → Anthropic Provider) — routing by ingress shape, not call content.
- ✅ Swap the Provider for tests — `forward` is just a function over `Provider`.

**Tests you can write at this stage:**

```rust
#[tokio::test]
async fn passthrough_forwards_bytes_unchanged() {
    let provider = Provider { id: "anthropic".into(), hostname: "api.anthropic.com".into(), .. };
    let input = b"any opaque payload".to_vec();
    let out = proxy(input.clone(), &provider).await;
    assert_eq!(out, mock_provider_echo(input));   // bytes survive the trip
}
```

**Use cases you CANNOT build at this stage** (these motivate the rest of the tour):

- ❌ Route by the *model* the customer asked for — we never crossed the bridge, so we don't know the model. → **Chapter 2**.
- ❌ Let an OpenAI-SDK customer reach an Anthropic backend — needs understanding *both* formats and translating. → **Chapter 2 + Chapter 8**.
- ❌ Rate-limit / attribute cost per-model — same reason: no model in hand. → **Chapter 2**.
- ❌ Authenticate the caller and reject — no decision/short-circuit mechanism. → **Chapters 3–4**.

## What we noticed

A passthrough is real and useful — but *blind*. It acts on transport facts (URL, TLS, size); it cannot act on anything *inside* the call. The moment you want to route to a cheaper model, rate-limit `gpt-5` separately from `claude-haiku`, or let one customer SDK reach many Providers, you must **cross the bridge** — parse the opaque bytes into business-domain concepts: a `model`, a `messages` list, "is this inference or a tool call."

And once you want to do that across *multiple* Providers — and translate between their formats — parsing each into a vendor-specific struct is an N×M mess. You need **one canonical shape** that every Wire Format parses *into* and serializes *out of*.

That canonical shape — the business-domain side of the bridge — is `UnifiedCall`. It earns its place the moment we have a reason to understand the call and more than one Provider to choose between.

→ [Chapter 2: Crossing the bridge](02-unified-call.md)
