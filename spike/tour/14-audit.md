# Chapter 14 — Audit

[← Tour home](README.md) · Prev: [Tool / MCP governance](13-mcp.md) · Next: [Rate-limit](15-ratelimit.md) · **Tests:** [`tests/chapter_14_audit.rs`](../tests/chapter_14_audit.rs)

> The named differentiator. A competitive scan (mid-2026) found the field logs a tool name and its
> arguments — but **nobody assembles a record built to be replayed** that carries *both* chains.
> This chapter wires the dormant `AUDIT_EMIT` seam to do exactly that.

## Intro

**What we look at.** One record per call carrying **both chains** — authorship (who created this
Identity, rooted at a human) and delegation (who acted for whom, RFC 8693) — plus the bounded
dimensions the call resolved, built to be **replayed**, not just tailed.

**Concepts introduced:** the **two chains** as audit surface, **bounded-cardinality dimensions**, and
audit-as-just-another-post-effect-middleware (the `usage` twin) on the dormant `AUDIT_EMIT` seam.

**Why it matters (architecture + product).** **Product:** replayable, tamper-ready audit is the
delegated-control moat — the competitive scan found *no one* ships it with a verifiable mechanism.
Architecturally it's the cheapest kind of chapter: audit reads chains other plugins already resolved,
so the core stays frozen and the cost is one middleware.

---

## Part 1 — what it does

### Start from the scenarios (this is the product)

**① A plain LLM call is audited** — principal, authorship (`created_by: null` — alice is a human, the
chain's root), and bounded dimensions:

```toml
[providers.openai]
[plugins.apikey]
[plugins.audit]      # emits one audit.record/v1 per call
```

```yaml
expect:
  extension:
    kind: "audit.record/v1"
    value:
      delegation_chain: { principal: alice, actors: [] }
      authorship_chain: { identity: alice, created_by: null }
      dimensions: { provider: openai, model: gpt-5, traffic-kind: llm-call }
```

**② The differentiator — a delegated call records the full actor chain.** Alice acting through Claude
→ `principal: alice` **and** `actors: [claude]` — the who-acted-for-whom trail, assembled from the
chain Chapter 3 resolved (`a_delegated_call_records_the_full_actor_chain`).

**③ A tool call is audited identically** — the *same* middleware records `target: mcp:github:list_issues`
and `traffic-kind: tool-call`; audit is generic over traffic shape (the Chapter 13 claim, extended).

Each is a real test in [`tests/chapter_14_audit.rs`](../tests/chapter_14_audit.rs), asserted the same
generic `extension: { kind, value }` way as any plugin value.

> **⭐ Feature — a replayable record with both chains.** Token counts and cost are *metrics* (the
> usage/cost sinks); audit dimensions are bounded (target/provider/traffic-kind/model). The record is
> the audit-replay anchor — the thing the field's "log the tool name" doesn't give you.

### The concept: two chains + bounded dimensions, assembled cheaply

```mermaid
flowchart LR
  id["ctx.identity (Principal's context)"] --> rec
  dc["ctx.delegation_chain (Ch3)"] --> rec
  tgt["ctx.target.key() / provider / model"] --> rec
  rec["audit @ AUDIT_EMIT<br/>build AuditRecord"]
  rec --> ext["Extension audit.record/v1 (assertable)"]
  rec --> emit["ImperativeAction::EmitAudit → destination"]
```

The two chains are kept distinct (`auditability-and-control.md`): **authorship** (static — who
created this Identity, a human's `created_by` is `null`) and **delegation** (dynamic — who acted for
whom on *this* call). Audit is **just another post-effect middleware** — the `usage`/`pricing` twin at
the latest Stage (after usage/cost so it can reference them), reading what the chain already resolved.
The core names audit nowhere; the four frozen-core guards stay green.

### What you can build right now

✅ One audit record per call (both chains + bounded dimensions) · ✅ the full actor chain on delegated
calls · ✅ tool calls audited identically (uniform `target.key()`) · ✅ assertable generically; emitted
to a destination.

---

## Part 2 — under the hood

`audit` (Surface::Observability at `AUDIT_EMIT`) assembles the record from `ctx` and emits **two**
actions: `ContextUpdate::Extension(AuditValue)` (assertable, on the open seam) and the core's
**dedicated `ImperativeAction::EmitAudit(AuditRecord)`** action. That second one is deliberate: unlike
`usage` (a generic feature value riding the open `Custom` plane to its own sink), `AuditRecord` /
`EmitAudit` are core **governance** surface — the replay anchor the docs commit to, like
`AuthorizationDecision` and `DelegationSource`. The core still names no audit *plugin*; the executor
routes `EmitAudit` to the destination (a log floor here; a durable store later). Chain assembly:
delegation from `ctx.delegation_chain` (else the resolved Principal); authorship from
`ctx.identity.authorship`; dimensions from `target.key()` / provider / traffic-kind / model.

### The map

| Piece | In the spike |
| --- | --- |
| `AuditValue` (kind `audit.record/v1`) + assemble both chains → emit | `src/plugins/audit.rs` |
| The record SHAPE + the dedicated emit action | `AuditRecord` / `ImperativeAction::EmitAudit` in `core/runtime/action.rs` |
| The audit destination (log floor; durable later) | the `EmitAudit` arm in `core/runtime/executor.rs` |

## From spike to production

| Stubbed / open | Production build | Behind the seam |
| --- | --- | --- |
| log-floor destination | a **durable / tamper-evident** WORM/append-only store + replay tooling (the open competitive whitespace) | the `EmitAudit` executor arm |
| `policies_fired` empty | the **full per-Action trace** (every Action + its `DelegationSource`) | assembled at the decision-trace layer |
| `authorization` field empty | populated once `authorize` **emits its decision** (`ContextUpdate::AuthorizationDecision`) — *deferred: costs ~26 exact-sequence assertion updates* | the `authorization_decision` ctx slot |

**The architecture consequence.** Audit cost one post-effect middleware reading chains other plugins
already produced — so the differentiating capability (a replayable, two-chain record) is *additive*,
and the production work (a WORM sink, the full trace) is behind a seam, built by a compliance team
without touching the engine. The moat is the record's *shape* + its *replayability*, both proven here.

## Next

A second cross-cutting concern proves the Chapter-13 claim *behaviorally*: the **same** rate-limit
middleware governs an LLM provider and an MCP tool server, no traffic-shape branch:
**[Chapter 15 — Rate-limit →](15-ratelimit.md)**.
