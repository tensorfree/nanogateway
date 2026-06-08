# spike - v3 architecture in code

A Rust spike that builds the nanogateway v3 architecture one chapter at a time.
Each chapter adds one capability to the same engine and proves it through the same
gateway path the server uses. There is no separate simulator path for the happy story:
`evaluate` decides, `serve` executes, and the HTTP server drives that gateway.

Two disciplines run through the spike:

- a string is not a type; every leaf identifier is a newtype
- the core never names a concrete plugin or provider; features ride explicit seams

The point is architecture clarity. The spike is not production-ready, but it is meant
to answer a production question: can hard gateway features keep landing as plugins,
services, providers, wire adapters, and scenario tests without turning the handler into
a rigid feature switchboard?

## Why rebuild? The 10x argument

This is not "nicer Rust." The reason to rebuild is **velocity**: we need to ship gateway
capabilities roughly **10x faster than we have**, and **10x faster than the competition**.
Honestly, that can't be done on the current architecture — modularity isn't there,
much of the functionality is up in the air, everything is tied to implementation details,
and a lot of the surface enterprise buyers expect is simply missing.

The bet of v3 is that every gateway feature becomes an **additive unit**: a *plugin* + a
*service seam* + a *typed extension* + a *scenario test* — landing without touching the
frozen core. When the 50th feature costs like the 5th because the foundation doesn't move,
you outrun a monolith where each feature edits the handler, the config, and the dispatch
path at once.

**Circuit breaking is the canonical stress test for this claim** (see the roadmap): breaker
state lives behind a service / `RoutingState`, routing skips open deployments, dispatch and
post-effect record the outcomes — and the core request handler stays unchanged. The same
shape covers the rest of the enterprise checklist — resilience (timeout · retry+backoff ·
fallback · breaker · health-aware routing · hedging · load-shed), isolation (per-tenant
concurrency · bulkheads · bounded resources), governance, accounting, durable effects, a
versioned control plane, and observability/audit. Each is one more additive unit, not a
core rewrite. That additivity *is* the 10x.

## Start with the tour

The [tour](tour/README.md) is the main walkthrough. Each chapter is product- and
test-driven: scenario first, then concepts, then the seam that made the feature additive.

| # | Chapter | Plugin / seam | The idea |
| --- | --- | --- | --- |
| 1 | [Passthrough](tour/01-passthrough.md) | `resolve` `relay` `recorder` | Front a provider, validate the decision, record/replay real calls in CI. |
| 2 | [Auth](tour/02-auth.md) | `apikey` `idp` `authorize` | Authenticate callers and authorize data-plane plus management-plane actions with one vocabulary. |
| 3 | [Delegation](tour/03-delegation.md) | `delegation` | Carry the RFC 8693 on-behalf-of chain while authority stays anchored on the human Principal. |
| 4 | [Credentials](tour/04-credentials.md) | `credentials` | The gateway owns and injects upstream provider credentials; callers never send them. |
| 5 | [Usage](tour/05-usage.md) | `usage` | Extract token usage from the answer on the post-effect plane. |
| 6 | [Pricing](tour/06-pricing.md) | `pricing` | Price usage through a capability edge: `usage.extracted` before `pricing.cost`. |
| 7 | [Timeout](tour/07-timeout.md) | `timeout` | Choose a per-call deadline by CEL over the target and enforce it over the whole stream. |
| 8 | [Translation](tour/08-translation.md) | `translate` | Use `UnifiedCall` as the wire-format pivot: N adapters, not N squared translation paths. |
| 9 | [OTEL](tour/09-otel.md) | `unified` `otel` | Export OpenInference-style observability from the same canonical call/response state. |
| 10 | [Fallback](tour/10-fallback.md) | `fallback` | Re-dispatch through the whole pipeline on failure, proven by different credentials per attempt. |
| 11 | [Fan-out](tour/11-fanout.md) | `fanout` `Selector` | Run governed candidates concurrently and reconcile them: best-of-N, first-of-N, future quorum. |
| 12 | [Sanitize](tour/12-sanitize.md) | `sanitize` `ResponseTransformer` | Redact the answer before delivery while preserving the raw response for accounting. |
| 13 | [Tool / MCP governance](tour/13-mcp.md) | `mcp` | Govern tool traffic with the same authz/CEL/forwarder machinery as LLM traffic. |
| 14 | [Audit](tour/14-audit.md) | `audit` | Emit replayable audit records with both authorship and delegation chains. |
| 15 | [Rate-limit](tour/15-ratelimit.md) | `ratelimit` | Limit LLM and MCP traffic with the same middleware over a uniform target key. |
| 16 | [Refine](tour/16-refine.md) | `[[refine]]` | Remove a plugin from a call's chain per-request after auth (on-call bypasses rate-limit). |
| 17 | [Guard](tour/17-guard.md) | `guard` | Reject or truncate oversized requests (CEL-scoped) before auth/routing/dispatch. |
| 18 | [Tags](tour/18-tags.md) | `tags` | Carry advisory client cost-attribution labels on the open extension seam. |
| 19 | [Quotas](tour/19-quota.md) | `quota` | Per-tenant request quotas + fairness, on the generic `Meter` (ch15 keyed by tenant). |
| 20 | [Budgets](tour/20-budget.md) | `budget` | Per-tenant spend cap — reserve pre-dispatch / settle post-dispatch (402), on the `Meter`. |
| 21 | [Admission](tour/21-admission.md) | `admission` | Protect the gateway at the pre-auth door: IP/DDoS blocklist → 403, a new control point. |
| 22 | [Concurrency](tour/22-concurrency.md) | `concurrency` | Global in-flight cap → 503 — the `AdmissionController` core seam (request-spanning slot). |

Chapters 10-12 are the dispatch-boundary proof: sequential fallback, parallel fan-out,
response selection, and response transformation all reuse one dispatch kernel. Chapters
13-15 are the platform proof: tool governance, audit, and rate-limit work across traffic
shapes without an LLM-specific handler branch.

## Run

```bash
cd spike
cargo test
cargo run
```

`cargo test` is the verification surface. The default suite is hermetic; live provider
tests are `#[ignore]` and require real keys.

The examples make real provider calls when keys are present:

```bash
ANTHROPIC_API_KEY=sk-ant-... cargo run --example anthropic_sse
OPENAI_API_KEY=sk-...        cargo run --example openai_embeddings
cargo run --release --example overhead
```

## Files

```text
spike/
├── config.toml             - local boot config
├── src/
│   ├── main.rs             - choose ConfigManager, create GatewayServer, serve
│   ├── gateway.rs          - Gateway: evaluate + serve + dispatch kernel
│   ├── server.rs           - axum server, hot-swap, plugin route mounting
│   ├── core/               - frozen runtime + transport framework
│   │   ├── runtime/        - middleware/action/context/composer/executor/services
│   │   └── transport/      - Forwarder seam and HTTP implementation
│   ├── domain/             - typed vocabulary: auth, targets, request, cost, work
│   ├── plugins/            - one file per plugin; each registers PluginParts
│   ├── providers/          - provider identity and route projection
│   ├── wire/               - wire-format adapters and registry
│   ├── auth/               - AuthService, IdentityStore, AuthzEngine
│   ├── credentials/        - upstream credential resolution
│   ├── usage/              - usage values and sink port
│   ├── pricing/            - pricing service
│   ├── ratelimit/          - rate-limit service state
│   ├── otel/               - span value and sink port
│   ├── config/             - snapshots, config managers, MVCC notes
│   ├── cassette.rs         - record/replay store
│   ├── scenarios/          - decide/execute/fanout/sequence harness
│   └── samples.rs          - typed prompts for examples
├── examples/               - manual provider smoke tests
├── tests/                  - chapter tests, wire roundtrip, frozen-core guards
└── tour/                   - product + architecture walkthrough
```

## Read order

1. [tour/01-passthrough.md](tour/01-passthrough.md) - the smallest gateway path.
2. `tests/chapter_1.rs` - config + scenario + drive level.
3. `src/gateway.rs` - the decision/execution split and dispatch kernel.
4. `src/core/runtime/{middleware,composer,executor,context}.rs` - the frozen runtime contracts.
5. [CORE.md](CORE.md) - what is frozen, what is open, and what the guards enforce.
6. [ADDING.md](ADDING.md) - how to add a plugin without reopening the engine.
7. [ACHIEVEMENTS.md](ACHIEVEMENTS.md) - what the spike currently proves.
8. [ROADMAP.md](ROADMAP.md) - remaining stress tests.
9. [MIGRATION-BRIEF.md](MIGRATION-BRIEF.md) - why this should replace the old root design.

## What this does not prove

The spike does not prove performance, durability, complete provider coverage, or production
backend maturity. In-memory stores, simple forwarders, deterministic selectors, and toy sinks
are intentional where the seam is the thing under test.

The honest gaps live in the roadmap: durable effects, stronger control-plane snapshots,
failure semantics, streaming in-flight control, tenant isolation, managed-agent control,
and compatibility/parity fixtures.
