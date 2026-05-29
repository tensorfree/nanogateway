# Chapter 1 — Passthrough

← [Back to tour](README.md) · Next: [Auth & credentials](02-auth.md)

> The honest minimum: front your LLM provider with one line of config, change
> nothing in your app — and get something no other gateway gives you: a way to
> **validate the gateway's decision before you ship it.**

## One line to adopt

You have an app calling Claude with the Anthropic SDK and your own key. Point it
at the gateway — change **one line**:

```python
client = anthropic.Anthropic(
    api_key="sk-ant-…",                                          # your own key, unchanged
    base_url="https://tensorzero.acme.com/v1/proxy/anthropic",   # ← the only change
)
client.messages.create(model="claude-haiku-4-5", max_tokens=100,
                       messages=[{"role": "user", "content": "hi"}])
```

The SDK does exactly what it always did; it just aims at a different host. Your
code, your tests, your retries — untouched.

## What you get: a faithful relay

The gateway fronts the provider — your app addresses it *as if it were
Anthropic*. It reads the provider from the path (`/v1/proxy/**anthropic**/…`),
forwards the request to `api.anthropic.com` with the body and headers exactly as
received, and streams the answer straight back — a single JSON body, or SSE
chunks if you asked to stream. Byte for byte, nothing touched.

That's table stakes, and it's the floor: a gateway that can't relay *cleanly* —
every header, your key, the SSE framing — has no business doing anything fancier.
Chapter 1 clears the bar.

## Config that grows with you

Going live is **one table**:

```toml
# config.toml
[providers.anthropic]      # public Anthropic, all defaults
```

You name the provider; the code already knows its host, transport, and SDK
paths. Naming it is what makes `/v1/proxy/anthropic/…` exist — no provider, no
route.

Need to re-host it — a corporate proxy, a PrivateLink endpoint, a self-hosted
Anthropic-compatible backend, a CI mock? Add **one key**. Same syntax, and your
app's `base_url` doesn't change — the swap is transparent:

```toml
[providers.anthropic]
base_url = "https://vllm.internal/v1"    # re-host in place; the SDK never knows
```

**Code ships the defaults; config overrides only when you need to.** That's the
pattern for everything in this system — each later chapter adds one more line to
this same file.

---

## ⭐ The differentiator — validate your gateway *before* you ship

Here's the part nobody else has. Treat the gateway's **decision as a value** and
you can write a scenario suite that checks the *whole* decision — routing *and*
governance — on every config change, **with no server and no network**:

```yaml
# scenarios/chapter-1/passthrough.yaml
scenarios:
  - name: wrong provider → 404
    request: { method: POST, path: /v1/proxy/nope/v1/messages }
    expect:  { reject: 404 }
  - name: no API key → 401
    request: { method: POST, path: /v1/proxy/anthropic/v1/messages }
    expect:  { reject: 401 }
  - name: valid → forward to the real upstream
    request: { method: POST, path: /v1/proxy/anthropic/v1/messages,
               headers: { x-api-key: "sk-ant-test" } }
    expect:  { forward: { host: api.anthropic.com, path: /v1/messages } }
```

> ## **No other gateway ships this.**
> Envoy's route-check tests **routes**. OPA/Cedar test **policy decisions**.
> KrakenD has integration specs. **None** lets a customer write a scenario suite
> that validates the **entire gateway decision — routing *and* governance —** on
> a config change, with no server stood up. That is the payoff of treating the
> decision as a value, and it is the reason to build on this.

You run the same scenarios two ways:

**Inside — assert the decision.** The harness runs the request through the
middleware pipeline and hands you back **the Actions it produced** — the decision
as a value: `Reject(404)`, `Reject(401)`, `Forward { api.anthropic.com/v1/messages }`.
No client, no socket, no upstream. *(This middleware evaluation is also, exactly,
the gateway's per-request **overhead** — the work it adds on top of the upstream
call — so this same path is what the load bench measures.)*

```rust
let gw = Gateway::with_providers(&["anthropic"]);
run(&gw, SCENARIOS, Mode::Internal).await;     // asserts the Action per request
```

**Outside — assert the execution.** Same scenarios, but now something *performs*
the `Forward`. A `RecordingForwarder` stands in for the network: it returns a
canned response and records **exactly which upstream was dialed** (and proves a
rejected request dials *nothing*). Still no network.

```rust
run(&gw, SCENARIOS, Mode::External).await;     // asserts the real status + the upstream dialed
```

**Record & replay real calls — by *run*.** When you *do* hit a real upstream, the
forwarder is also where you record. Because LLM responses are non-deterministic,
recordings are keyed by **run**: capture the same call many times
(`TENSORZERO_CASSETTE_RUN_ID = a, b, …`) and replay any run deterministically —
the rung between "one lucky live call" and a full eval.

**Hot reload — validate the *new* config.** A gateway is built *from* config, so
"ship a new config" is just building the next one and re-running the suite. Flip
`base_url` and the same request forwards somewhere new — proven inside and out,
before it ever reaches production.

---

## What you can build right now

- ✅ Call any Anthropic model through the gateway with your own key — a working
  drop-in proxy, integration cost: one line.
- ✅ Re-host transparently — corporate proxy, PrivateLink, self-hosted backend,
  CI mock — without touching the app.
- ✅ Transport-level controls: TLS termination, connection pooling, size limits.
- ✅ Ship config changes with confidence — the scenario suite gates every one.

*(Curious how it works? It's ~100 lines: `src/passthrough.rs` decides,
`src/core/transport/forward.rs` relays. But you don't need to read them to use
it — that's the point.)*

## What's missing — and why Chapter 2 matters

Look again at that first request: your app is sending its **own Anthropic API
key** straight through the gateway. That's fine for one developer; it does not
scale and it is not safe. You don't want every caller holding the provider's
key, and you want to know *who* is calling before you forward anything.

So the next thing the gateway must do is **stop sharing the token**: authenticate
the **caller** (who is this?) and hold the **upstream credential** itself, so the
caller never sends the provider key at all.

That's **Chapter 2 — auth & credentials.**
