# Connection Pools vs Rate Limits: How to Key Them

A common design question when building an LLM gateway (or any multi-tenant proxy): should connection pools match rate-limit buckets one-to-one, or should there be a single global pool?

**Short answer:** neither extreme is right. You want a small number of pools keyed by the connection-relevant dimensions, not by the rate-limit-relevant dimensions.

## The key insight: pools and rate limits optimize different things

Rate limits are about **logical accounting** — who gets to consume how much. The key is `(identity, model)` because that's what you're metering.

Connection pools are about **physical resource reuse** — keeping TCP/TLS sessions warm to specific upstream hosts. The key is `(upstream_host, port, TLS_params)` because that's what defines a reusable connection.

These two key spaces overlap but aren't the same. Mapping pools one-to-one to rate-limit buckets means you're partitioning a physical resource along a logical axis it doesn't care about.

## Why one-to-one with rate-limit buckets is wrong

If you create a pool per `(identity, model)`:

- **Pool explosion.** 10,000 tenants × 20 models = 200,000 pools. Each pool holds idle connections to amortize TLS handshake cost; with that many pools, you either hold a connection per pool (memory blow-up) or you hold near-zero per pool (no amortization, you're doing fresh TLS on every request, defeating the point).
- **Cold-start penalty per tenant.** A new tenant's first request to GPT-5 pays a full TLS handshake even though you have 500 warm connections to OpenAI sitting in other tenants' pools. That's wasted capacity.
- **No connection sharing across the thing that physically matters.** Every request to `api.openai.com:443` goes to the same TLS endpoint regardless of which tenant sent it. Splitting them into separate pools provides zero isolation benefit because the upstream sees them as one fungible stream anyway.

## Why a single global pool is also wrong

If you have one giant pool for everything:

- **Head-of-line blocking across upstreams.** A slow Anthropic endpoint shouldn't be able to starve connections destined for OpenAI. They're different hosts.
- **No per-upstream tuning.** OpenAI might want HTTP/2 with high stream concurrency; a self-hosted vLLM deployment might want HTTP/1.1 with more parallel connections; an Azure deployment might need specific TLS settings or client certs. One pool can't express this.
- **Hard to reason about saturation.** "The pool is full" tells you nothing about which upstream is sick.

## The right granularity: pool per upstream endpoint

The standard pattern in production gateways (Envoy, nginx, Linkerd, every cloud provider's frontend) is:

**Pool key = `(scheme, host, port, TLS context, HTTP version)`** — sometimes called the "upstream cluster" in Envoy terminology.

For an LLM gateway that probably means roughly one pool per:

- OpenAI (one pool for `api.openai.com:443`, possibly per-region if they expose regional endpoints)
- Anthropic (`api.anthropic.com:443`)
- Each Azure deployment endpoint (Azure gives you per-deployment hostnames in many configurations, so this might naturally split)
- Each self-hosted model server (`vllm-1.internal:8000`, `vllm-2.internal:8000`)
- Each Bedrock/Vertex regional endpoint

That's tens of pools, not hundreds of thousands. Each pool can be sized appropriately, tuned for its protocol characteristics, and observed independently.

## Where rate limits and pools meet

They meet at the **dispatch stage**, not the pool layer. Here's the right separation:

- **RateLimit stage** decides "is this caller allowed to consume one more unit against bucket `(org, gpt-5)`?" — purely logical accounting, no connections involved
- **Routing stage** picks which physical deployment serves the logical model — `gpt-5` → `openai-primary` or `azure-mirror-eastus`
- **Dispatch stage** acquires a connection from the pool keyed by the chosen deployment's upstream endpoint

The rate limiter and the pool never share a key. The pool doesn't know or care which tenant the connection is being borrowed for. The rate limiter doesn't know or care which TCP socket gets used.

## What about fairness and isolation?

This is the real question hiding underneath the original one. "Should pools match rate-limit buckets one-to-one?" is often really "how do I prevent a noisy tenant from starving everyone else's connection capacity?"

The answer is **not** to partition the pool by tenant. The answer is to handle fairness at a different layer:

- **Rate limits themselves** are the primary tool — if Tenant A can't exceed their TPM, they can't hog the pool by definition
- **Concurrent request limits per tenant** (a counting semaphore, sometimes called inflight limits) — separate from the pool, applied before pool acquisition; this prevents one tenant from holding 500 connections worth of in-flight requests even if their TPM allows it
- **Queue fairness at the dispatch stage** — if the pool is saturated, the wait queue should be fair (weighted round-robin per tenant, or at least FIFO) rather than letting one tenant's burst monopolize newly-freed connections
- **Circuit breakers per upstream** — if OpenAI is slow, shed load to that pool before it backs up

This is the Envoy / Finagle / Hystrix model: **pool by destination, isolate by semaphore, fairness by queue policy, rate-limit by logical bucket.** Four orthogonal concerns, four different mechanisms, each keyed differently.

## One nuance: HTTP/2 changes the math

OpenAI and Anthropic both serve HTTP/2. A single HTTP/2 connection multiplexes many concurrent streams (often 100+). This means:

- You need *far fewer* connections per pool than you'd think — maybe 2–8 connections to OpenAI handles thousands of concurrent requests
- Pool sizing is more about parallelism and failure-domain spreading than throughput
- The cost of "wrong pool granularity" is more memory-shaped than latency-shaped, because HTTP/2 amortizes handshake across many requests on each connection

If your upstreams are HTTP/1.1 (some self-hosted setups), the calculus shifts and you need more connections per pool, but the key structure stays the same — still per upstream, not per tenant.

## Summary

| Concern                  | Keyed by                                       | Mechanism                       |
| ------------------------ | ---------------------------------------------- | ------------------------------- |
| Rate limiting            | `(identity, model)`                            | Token bucket / sliding window   |
| Concurrency isolation    | `(identity)` or `(identity, model)`            | Semaphore                       |
| Connection pooling       | `(upstream host, port, TLS, HTTP version)`     | Pool with min/max idle          |
| Fairness under contention| `(identity)`                                   | Queue policy at dispatch        |
| Failure isolation        | `(upstream)`                                   | Circuit breaker per pool        |

Pools belong to upstreams. Rate limits belong to identities. Don't conflate them.
