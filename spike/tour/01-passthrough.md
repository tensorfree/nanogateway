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

Here's the part nobody else has. The gateway's core is one function:

> **`evaluate(request)`** → the **Action** the plugin chain produces (Reject /
> Forward), plus the **chain**: the request's evaluated path through the plugin
> DAG.

That is **the exact code the running gateway executes** — there is no test
double. The HTTP server is just `evaluate` + *execute that Action*, behind a
socket. So a test doesn't simulate anything: it **calls the same `evaluate`** and
asserts what comes back — no server, no network, identical code path.

```yaml
# scenarios/chapter-1/passthrough.yaml — { request } → expected decision
scenarios:
  - name: wrong provider → 404
    request: { method: POST, path: /v1/proxy/nope/v1/messages }
    expect:  { reject: 404 }
  - name: valid → forward to the real upstream
    request: { method: POST, path: /v1/proxy/anthropic/v1/messages }
    expect:  { forward: { host: api.anthropic.com, path: /v1/messages } }
```

> ## **No other gateway ships this.**
> Envoy's route-check tests **routes**. OPA/Cedar test **policy decisions**.
> KrakenD has integration specs. **None** lets a customer write a scenario suite
> that validates the **entire gateway decision — routing *and* governance —** on
> a config change, by running the *real gateway code* with no server stood up.

You exercise the same gateway two ways:

**Inside — call `evaluate`, assert the decision.** Hand it a request, read back
the terminal **Action** (`Reject(404)` or `Forward { api.anthropic.com/v1/messages }`)
and the **chain** — the path the request took through the DAG (`[relay]` here;
once auth lands, `[auth]` / `[auth, credential]` / `[auth, credential, relay]` —
the length *is* the decision path). No client, no socket. This is literally the
gateway's per-request work, so it's also exactly what the overhead bench measures.

```rust
let gw = Gateway::with_providers(&["anthropic"]);
let decision = gw.evaluate(request).await;    // the SAME call the HTTP server makes — no execution
// decision.action == Forward { … } ; decision.chain == [relay]
```

**Outside — call `serve`, assert the execution.** `serve` *is* `evaluate` + execute
the Action — the exact thing the HTTP server does. A `RecordingForwarder` stands
in for the network: it returns a canned response and records which upstream was
dialed (a rejected request dials nothing). Still no network, still the same code.

```rust
let response = gw.serve(request, &RecordingForwarder::…).await;
```

(The scenario suite just loops these two calls over the YAML above — it adds no
code path of its own.)

**Record & replay real model calls — on the gateway itself.** Send a request with
a `tensorzero-vcr: <id>` header and the `recorder` plugin joins the chain: the
first time it forwards to the real model and **tees the raw response** into a
cassette (keyed by the id + a hash of the request); the next time it serves that
recording as a Shortcut and **never dials the upstream** — the chain's terminal
Action flips from `Forward` to `FetchRecording`, provably (the dial count stays
at one). That makes **LLM CI testing a feature of the gateway you ship**: record
once against the model, replay deterministically in CI, on the same binary — no
separate test harness (raw bytes, stream or unary; no parsing).

**Hot reload — validate the *new* config.** A gateway is built *from* config via a
factory, so a new config event just rebuilds it and hot-swaps the live one (`main`
does exactly this). "Ship a new config" → re-run the suite against the rebuilt
gateway: flip `base_url` and the same request forwards somewhere new — proven
inside and out, before it reaches production.

---

## What you can build right now

- ✅ Call any Anthropic model through the gateway with your own key — a working
  drop-in proxy, integration cost: one line.
- ✅ Re-host transparently — corporate proxy, PrivateLink, self-hosted backend,
  CI mock — without touching the app.
- ✅ Transport-level controls: TLS termination, connection pooling, size limits.
- ✅ Ship config changes with confidence — the scenario suite gates every one.
- ✅ Record real model calls and replay them deterministically in CI — built into
  the gateway (a `tensorzero-vcr` header), no separate test harness.

*(Curious how it works? `src/gateway.rs` is the gateway — `evaluate` (the chain)
and `serve` (chain + execute); `src/server.rs` is the axum server that `main`
boots (just `serve` behind a socket); `src/core/transport/forward.rs` relays. But
you don't need to read them to use it — that's the point.)*

## What's missing — and why Chapter 2 matters

Look again at that first request: your app is sending its **own Anthropic API
key** straight through the gateway. That's fine for one developer; it does not
scale and it is not safe. You don't want every caller holding the provider's
key, and you want to know *who* is calling before you forward anything.

So the next thing the gateway must do is **stop sharing the token**: authenticate
the **caller** (who is this?) and hold the **upstream credential** itself, so the
caller never sends the provider key at all.

That's **Chapter 2 — auth & credentials.**
