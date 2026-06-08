# Chapter 3 — Delegation

[← Tour home](README.md) · Prev: [Identity](02-auth.md) · Next: [Credentials](04-credentials.md) · **Tests:** [`tests/chapter_3_delegation.rs`](../tests/chapter_3_delegation.rs)

> Chapter 2 resolved **one** Identity per call. But a real agentic call is rarely one actor — a
> human talks to an agent, which calls a tool, which spawns another agent. Chapter 3 carries the
> **whole chain of who acted for whom**, however deep, while authority stays anchored on the human.

## Intro

**What we look at.** Authentication that resolves a **chain**, not a name — `Alice → Claude → tool →
sub-agent` — and proving that *authority* keys only on Alice (the human Principal) while the full
actor trail is carried for audit.

**Concepts introduced:**
- **The delegation chain** (RFC 8693 nested `act`) — `Principal` + ordered `actors`, arbitrary depth.
- **Authority-on-Principal** — agents in the chain *attenuate* scope, never add authority.
- **The privilege firewall** — an actor's roles never leak into the decision.

**Why it matters (architecture + product).** Agentic traffic is exactly where "one caller" breaks:
by the time a request lands, several agents have touched it, and collapsing that to "the last agent
called" destroys the only fact policy and audit need — *this is **Alice's** work*. **Product:** this
is the visibility enterprises will demand for agents (who, transitively, did this?) and — to our
knowledge — **no LLM gateway carries it** today; they resolve a single identity. Architecturally it's
the same authentication seam from Chapter 2 resolving a richer value, with **zero change to authz**.

---

## Part 1 — what it does

### The shape of the problem

The gateway doesn't sit only at the end of the chain — **every hop is a gateway-mediated call**, and
each adds one link to the delegation token:

```mermaid
flowchart LR
  alice([Alice · human]) -- "LLM call<br/>sub=alice" --> g1{{gateway}}
  g1 --> claude([Claude · agent])
  claude -- "MCP tool call<br/>+act=claude" --> g2{{gateway}}
  g2 --> tool([MCP tool · agent])
  tool -- "spawns / calls<br/>+act=tool" --> g3{{gateway}}
  g3 --> sub([sub-agent])
  sub -- "+act=sub-agent" --> g4{{gateway}} --> up([upstream])
```

Because the gateway sees **each** hop, it can accumulate the full trail. The carrier is one header,
`tensorzero-delegation`, holding a JWT in the RFC 8693 **nested-`act`** shape — `sub` is the
Principal, the outermost `act` the most-recent actor, the nesting *is* the audit trail:

```jsonc
{ "sub": "alice",
  "act": { "sub": "sub-agent", "act": { "sub": "mcp-tool", "act": { "sub": "claude" } } } }
```

### Start from the scenarios (this is the product)

**① Resolve the chain** — `enrich` carries the Principal (authority); `delegation` carries the full
ordered trail (audit). No depth limit — the chain is exactly as deep as the call was.

```yaml
request: { headers: { tensorzero-delegation: "<jwt: alice → claude → mcp-tool → sub-agent>" } }
expect:
  actions:
    - enrich:     { id: alice }                                                  # authority = Principal
    - delegation: { principal: alice, actors: [claude, mcp-tool, sub-agent] }     # the full trail
    - forward:    { host: api.anthropic.com, path: /v1/messages }
```

**② Authority keys on the Principal — with teeth.** The *same* call (Alice through Claude), the
*same* rule shape: it forwards when the rule names the **Principal**, and 403s when it names the
**actor** — Claude is right there in the chain, yet can never authorize.

```toml
cel = 'identity.id == "alice"'    # the Principal decides                         → forward
cel = 'identity.id == "claude"'   # Claude is in the chain, but never authorizes  → 403
```

**③ The privilege firewall** — not just the actor's *id* is ignored, its *privileges* are. If Claude
(actor) is `admin` and Alice (Principal) is not, an `admin`-gated target is **denied** as *Alice
through Claude* — yet **allowed** when Claude calls **directly** as himself. Same human, opposite
outcomes, because `ctx.identity` is the **Principal's** context, never an actor's.

**④ A forged or broken chain is absent, not an error** — a bad signature, or a validly-signed but
structurally-broken chain, simply doesn't resolve (resolve-or-absent); a restricted target then 401s.
Authentication never 500s on a bad credential.

**⑤ Frozen replay** — a delegated real call records to a cassette and replays deterministically
(`cassette_delegated_real_call`), same as any other call.

Each is a real test in [`tests/chapter_3_delegation.rs`](../tests/chapter_3_delegation.rs).

> **⭐ Feature — arbitrary-depth delegation, carried to policy *and* audit.** The reason to build it:
> agentic work is multi-hop across trust boundaries, and the gateway is the one place that sees every
> hop. Authorization didn't change — Chapter 2's CEL judges Alice exactly as before.

### The concepts behind it

**Delegation is still authentication** — it resolves *who* — but it resolves a `DelegationChain {
principal, actors }`, forcing two questions apart:

- **Who decides?** Authority keys on the **Principal**. The `delegation` plugin resolves Alice through
  the shared directory (exactly like `idp`), so her real memberships/roles decide the call. This is
  [auth.md commitment #4](../../design/abstractions-v3/auth.md), reaching the data plane.
- **Who did what?** The **full actor chain** is carried for audit — however many hops, across however
  many boundaries. (Chapter 14 emits it in the audit record.)

**Can a delegation *reduce* claims? Yes — only reduce.** An actor may **attenuate** (narrow) the
scope it was handed, never broaden it: `DelegationChain::add_actor` returns `Err` on any actor whose
scope is *wider* than the link it acts for. So authority flows *down* the chain and can only shrink —
amplification is structurally impossible (unit-tested in `domain/auth.rs`). One honest caveat: the
plugin currently hands every actor the Principal's full scope, so the check holds *with equality* —
attenuation is **enforced but inert end-to-end** until per-actor scopes arrive (next, with federation).

### What you can build right now

✅ Carry an N-hop "who acted for whom" chain to policy + audit ·
✅ anchor authority on the human Principal (agents never gain power) ·
✅ firewall actor privileges out of the decision ·
✅ reuse every Chapter-2 authz rule unchanged ·
✅ forged/broken chains fail safe (absent → 401, never 500).

---

## Part 2 — under the hood

The chain rides the *same authentication seam* as Chapter 2 — `delegation` is one more plugin over
the shared `AuthService`, emitting an extra `DelegationChain` alongside the `Identity`:

```mermaid
flowchart LR
  tok["tensorzero-delegation<br/>(nested-act JWT)"] --> dp["delegation plugin"]
  dp -- "resolve Principal" --> svc["AuthService (Ch2)"]
  svc --> id["ctx.identity = Principal's full context<br/><b>(the authority slot — never an actor)</b>"]
  dp --> ch["ctx.delegation_chain = { principal, actors[] }<br/>(audit trail)"]
  id --> authz["authorize — unchanged from Ch2"]
```

`ctx.identity` is the **authority slot**: it always holds the *Principal's* Execution Context, which
is why `identity.*` CEL facts read Alice's roles, not an actor's. The `actors` list is earliest-first
(the order authority was passed outward) and is purely for audit/attenuation — never for the decision.

**Trust today vs. next.** A *single shared secret* signs the whole token here — one trust domain (the
IdP's). That proves the mechanics: resolution, authority-on-Principal, the privilege firewall, full
audit. The deliberate next step is **per-hop trust across different boundaries** — each actor signed
by *its own* domain and validated by [SPIFFE-style federation](https://spiffe.io/docs/latest/spiffe-specs/spiffe_federation/)
(one key per boundary) with a per-link `may_act` grant (the chain-splicing guard). The
`DelegationChain` shape already accommodates it — it's a backend swap (a per-domain keyring) plus
per-link verification.

### Where each level is tested

| Level | What | Test |
| --- | --- | --- |
| **unit** | the attenuation invariant (`add_actor` rejects a wider scope) | `domain/auth.rs` |
| **`decide`** | the chain resolves; authority-on-Principal (forward) vs actor (403); the privilege firewall | `delegation_resolves_…`, `authorization_keys_on_the_principal_…`, `actor_privileges_never_leak_…` |
| **`decide` (depth)** | N-hop chain carried in full | `delegation_chain_carries_every_hop` |
| **`decide` (negatives)** | forged / malformed / tampered / wrong-issuer → absent → 401 | `invalid_…`, `malformed_…`, `tampered_…`, `issuer_is_validated_…` |
| **build-negative** | empty shared secret refuses to build | `empty_shared_secret_refuses_to_build` |
| **cassette** | a delegated real call, frozen | `cassette_delegated_real_call` |

## From spike to production

| Stubbed here | Production build | Behind the seam |
| --- | --- | --- |
| single shared secret signs the whole token | **per-domain keyring** — each actor verified by its own trust boundary (SPIFFE federation) | the delegation backend trait (`shared-secret` is one kind) |
| every actor gets the Principal's scope (attenuation inert) | **per-actor scopes** + per-link `may_act` grants (real attenuation, anti-splicing) | the `DelegationChain` shape already carries per-actor scope |
| — | a **SOTA survey** of delegation in API/LLM gateways (we believe it's near-empty; confirm) | *(research TODO)* |

**The architecture consequence.** Federation and per-actor scope are a *backend swap plus per-link
verification* — the `DelegationChain` value, the authority-slot rule, and **every authorization rule**
are untouched. A security team builds the federation backend in parallel; the policy surface never
moves. The hard, novel thing (carrying authority + a full audit trail across agent hops) is proven
now; what remains is cryptographic plumbing behind a trait.

## Next

The caller authenticates to *us* — as a person, or a whole delegation chain — and still never sees
the provider's key. Next the gateway holds the **upstream** credential and swaps it in:
**[Chapter 4 — Credentials →](04-credentials.md)**.
