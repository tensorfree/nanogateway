# Chapter 13 — Tool / MCP governance

[← Tour home](README.md) · Prev: [Sanitize](12-sanitize.md) · Next: [Audit](14-audit.md) · **Tests:** [`tests/chapter_13_mcp.rs`](../tests/chapter_13_mcp.rs)

> The architecture's central wager (`tool-governance.md`): *"if an LLM rate-limit / ACL / audit
> middleware can't be used on an MCP tool call without modification, transport and domain are still
> conflated."* This chapter runs the falsification test — and it fails to falsify.

## Intro

**What we look at.** A `tools/call` (MCP JSON-RPC) governed by the **same** identity, policy, and
dispatch machinery as an LLM call — including **argument-level** policy — with the core unchanged.

**Concepts introduced:**
- **`Target::McpTool`** — a tool call as a first-class target, with a uniform cross-cutting key.
- **Argument-level authorization** — a rule gates not just *which tool* but *with what arguments*.
- **Governance generic over traffic shape** — `authorize` builds the right `AuthzTarget` by shape; `evaluate` is shared.

**Why it matters (architecture + product).** An agent makes hundreds of tool calls/session, each an
authorization moment with side effects (a tool call rewrites a DB row; an LLM call only leaks tokens).
**Product:** this is the moat — a competitive scan (mid-2026) found arg-level policy *rare* and a
*structurally*-unified engine essentially absent. The proof is what **doesn't** change: the core stays
byte-for-byte frozen (`core_is_frozen.rs` green) when a whole new traffic shape lands.

---

## Part 1 — what it does

### Start from the scenarios (this is the product)

**① Argument-level deny — the moat.** A rule scopes a `server` (+ optional `tool`); its CEL reads
`target.args.*`. `create_issue` against `acme/production` is **denied by the same engine + CEL that
gates LLM calls**:

```toml
[providers.github]   # code-owned MCP server: list_issues, create_issue, search_code
[plugins.apikey]
[plugins.mcp]
[[authz.rules]]
server = "github"
tool   = "create_issue"
cel    = 'target.args.repo == "acme/sandbox"'   # ARGUMENT-level — the thing an LLM-only gateway can't express
```

```yaml
request: { path: /v1/proxy/github/mcp,
           body: '{"jsonrpc":"2.0","method":"tools/call","params":{"name":"create_issue","arguments":{"repo":"acme/production"}}}' }
expect:  { reject: 403 }     # wrong repo
```

**② The same rule allows the permitted arguments** — `create_issue` on `acme/sandbox` → served. Same
engine, same rule, opposite args, opposite verdict (`the_same_rule_allows_the_permitted_arguments`).

**③ Allowed → governed and served** — `list_issues` resolves, authorizes, dials the MCP server (mock),
and the client gets the tool result, the *same* path an LLM call takes
(`an_allowed_tool_call_is_governed_and_served`).

**④ The keystone + defaults hold for tools** — anonymous at a ruled tool → **401** (not 403);
an unruled tool is **public** (like an unruled model); a malformed call (no `params.name`) → **400**
before any dial (`an_anonymous_tool_call_is_rejected_401`, `an_unruled_tool_is_public`,
`a_malformed_tool_call_is_rejected_400`).

**⑤ The uniform key** — `Target::key()` is `mcp:github:create_issue` vs `llm:gpt-5`: one
variant-agnostic string a rate-limit / audit middleware reads with **no** traffic-shape branch
(`the_target_key_is_uniform_across_traffic_shapes`; proven behaviorally in [Chapter 15](15-ratelimit.md)).

Each is a real test in [`tests/chapter_13_mcp.rs`](../tests/chapter_13_mcp.rs) — including a
real-transport `LocalHttp` cell (no MCP-specific mock; it rides the byte-blind forwarder).

> **⭐ Feature — argument-level tool governance on the same engine.** Not "which tool can this agent
> call" but "*with what arguments*" — and the *same* authz/CEL/audit/rate-limit that governs LLM
> traffic, proven by the frozen core.

### The concept: same machinery, a new shape

```mermaid
flowchart LR
  tc["tools/call (MCP JSON-RPC)"] --> mcp["mcp plugin @ INGRESS<br/>→ Target::McpTool + UnifiedCall{tool,args}"]
  mcp --> az["authorize: AuthzTarget by SHAPE<br/>McpTool{server,tool,args} vs Llm{provider,model}"]
  az --> eng["the SAME AuthzEngine / CEL / Deny→Reject<br/>(args-level: target.args.repo)"]
  eng --> disp["the SAME Forward + Forwarder<br/>(an MCP client is just a transport)"]
```

Three things, all on **existing** seams: the `mcp` plugin emits `Target::McpTool` + a canonical
`UnifiedCall` (no new `ContextUpdate`); `authorize` builds the `AuthzTarget` from the call's *shape*
and runs the **shared** `evaluate`; dispatch uses the **same** `Forward`/`Forwarder` — there is
deliberately **no MCP wire adapter**.

### What you can build right now

✅ Govern tool calls with the same identity + CEL as LLM calls · ✅ **argument-level** allow/deny ·
✅ anonymous→401, unruled→public (the LLM semantics, for tools) · ✅ a uniform `target.key()` for
rate-limit/audit · ✅ malformed calls rejected before any dial.

---

## Part 2 — under the hood

- **Resolve** (`src/plugins/mcp.rs`, INGRESS): parse `params.name`/`arguments` → emit
  `ContextUpdate::Target(Target::McpTool{upstream,tool})` + `ContextUpdate::UnifiedCall{tool,args}` —
  existing seams, no new variant. LLM traffic flows past untouched; malformed → 400.
- **Authorize** (`src/plugins/authorize.rs`): `build_authz_target` picks `McpTool{server,tool,args}`
  vs `Llm{provider,model}` by shape; then the **same** `decide`/CEL/`Deny→Reject`. The `AuthzEngine`
  gained an `McpTool` scope + a JSON→CEL projection (so a rule reads `target.args.repo`), but
  `evaluate` is shared; `decide_mcp` default-**allows** when no rule applies (data-plane public).
- **Dispatch**: the same `Forward` + `Forwarder` — a mock upstream returns the tool result.

### The map

| Piece | In the spike |
| --- | --- |
| `tools/call` → `Target::McpTool` + `UnifiedCall` | `src/plugins/mcp.rs` |
| `AuthzTarget::McpTool` + args→CEL + `decide_mcp` | `src/auth/authz.rs` |
| Build the target by traffic shape | `src/plugins/authorize.rs` |
| The uniform cross-cutting key | `Target::key()` in `src/domain/targets.rs` |
| MCP server provider (tools, no wire format) | `src/providers/github.rs` |
| `authorize` enabled by a `server` rule | `ConfigSnapshot::active_plugins` |

## From spike to production

| Stubbed / open | Production build | Behind the seam |
| --- | --- | --- |
| mock tool result | a **real MCP client** — JSON-RPC over Streamable HTTP / stdio / SSE | the `Forwarder` (an MCP client is just a transport) |
| govern by rule | **`tools/list` filtering by identity** (hide unauthorized tools) | the same authz engine, applied to the list response |
| arg CEL today | the moat to lean on — **arg-level policy + unified engine + replayable audit** (the field combines none of these) | `target.args.*` + Ch14 audit |

**The architecture consequence.** A whole new traffic shape landed with the core unchanged — the
single strongest demonstration of the rebuild's thesis. A real MCP transport is a `Forwarder` impl; a
real authz workflow is more rules on the same engine; both ship without the engine moving. Governance
turned out to be generic over *what* is governed — which is exactly the claim a from-scratch
architecture had to make true.

## Next

Tool calls are where audit value concentrates — next, one replayable record per call carrying both
chains, on the dormant `AUDIT_EMIT` seam: **[Chapter 14 — Audit →](14-audit.md)**.
