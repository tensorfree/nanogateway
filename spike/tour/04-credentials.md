# Chapter 4 — Credentials

[← Tour home](README.md) · Prev: [Delegation](03-delegation.md) · Next: [Usage](05-usage.md) · **Tests:** [`tests/chapter_4_credentials.rs`](../tests/chapter_4_credentials.rs)

> Chapter 1 forwarded the caller's *own* provider key. Now the caller authenticates **to the
> gateway** (Ch2–3) and the gateway swaps in **its own upstream key** before forwarding — so the
> caller never sees, never sends, the real provider key.

## Intro

**What we look at.** The **outbound** credential: which upstream key a call uses, how it's attached
to the wire, and how the gateway proves it injected the right one **without ever logging the value**.

**Concepts introduced:**
- The second **Service** (after auth's `AuthService`) — a **`Credentials` service** with a tiny
  contract and a swappable backend (env-vars here, a secret-manager / key-mint later).
- **`Secret` by construction** — a value that renders as a *hint* everywhere except the wire.
- **`RewriteRequest`** — a generic, pre-Effect action that mutates the outbound request.

**Why it matters (architecture + product).** This is the Plugin-vs-Service split (Ch2) put to the
test: a *second* stateful capability stands up beside auth and adds **zero edits** to the auth files.
**Product:** centralize provider keys server-side, scope them per tenant/env, and — the direction
this points — have the gateway **mint and rotate** them, so cost/usage slices the same way at the
gateway *and* at the provider's own dashboard.

---

## Part 1 — what it does

Credentials is **not auth.** Auth (Ch2–3) is the *inbound* identity — *who is calling, may they.*
This chapter is the *outbound* key, a pure function once identity is known:

> **`(Execution Context, target) → which secret, why it matched, how to attach it`**

It sits **pre-Effect** (the line from Chapter 1): after `authorize`, just before the relay dials — it
mutates the *outbound request*, then the Effect forwards it.

### Start from the scenarios (this is the product)

**① Inject the gateway's key, strip the caller's.** The caller sends *their* gateway credential;
Anthropic receives the *gateway's* key, and the caller's is gone. Proven by what the upstream
**received** (real transport):

```yaml
request:
  headers: { tensorzero-api-key: sk-alice }          # the caller's gateway credential
  body: '{"model":"claude-opus-4-8","messages":[]}'
expect:
  forward:
    host: api.anthropic.com
    path: /v1/messages
    received_headers: { x-api-key: "…eway" }         # the gateway's key arrived (asserted by HINT, never plaintext)
    absent_headers: [authorization]                  # the caller's creds never leaked
```

**② The key schema is the provider's.** Same plugin, different wire shape — the *provider* declares
how its key attaches. OpenAI → `Authorization: Bearer <key>`; Anthropic → `x-api-key: <key>`. (One
line of config each; overridable per rule for an odd provider.)

**③ Scope the key.** A rule scopes by `provider` + an optional **CEL** predicate over identity/target
— the *same* vocabulary as authz. The common pattern, BYOK-per-tenant with a gateway default (first
match wins):

```toml
[[credentials]]  # acme brings its own key
provider = "anthropic"
cel      = 'identity.tenant == "acme"'
env      = "ACME_ANTHROPIC_KEY"

[[credentials]]  # everyone else → the gateway's key
provider = "anthropic"
env      = "ANTHROPIC_API_KEY"
```

**④ The decision records *which* key + *why* — never the secret.** At the decision level the injected
value is a `Secret`: it renders as its **hint** (`…cret`, the last-4) and carries an audit-safe
`source` (which env var + matched scope). A companion test serializes the whole trace and proves the
plaintext is **absent**.

```yaml
expect:
  actions:
    - enrich:  { id: alice, tenant: acme }
    - injects: { header: x-api-key, value: "…cret", source: 'tenant == "acme"' }   # which key + WHY, by hint
    - forward: { host: api.anthropic.com, path: /v1/messages }
```

**⑤ Mock, frozen, and real.** Hermetic end-to-end (a localhost mock records the received headers,
secrets from an injected map — no real keys); a cassette (`cassette_credential_injection_real`); and
a `#[ignore]` live cell that injects the **real** key and hits Anthropic.

Each is a real test in [`tests/chapter_4_credentials.rs`](../tests/chapter_4_credentials.rs).

> **⭐ Feature — secrets redacted by construction.** Every assertion (wire *and* audit) names a key by
> its hint (`…eway`), so the plaintext is never written in a test, a log, or the audit envelope — yet
> a *different* key shows a *different* hint, so you can still prove **which** key was used.

### The Credentials service — contract + backend

This is the **Plugin vs Service** split again. The **service** owns one contract and its state; the
**plugin** is a thin caller that turns the result into one action:

```mermaid
flowchart LR
  plugin["credentials plugin (thin)"] -- "(ExecutionContext, target)" --> svc
  subgraph svc ["Credentials service — owns rules + backend, behind a port"]
    rules["[[credentials]] rules + compiled CEL scope"]
  end
  svc -- "ResolvedCredential { header, value: Secret, source }" --> plugin
  plugin --> rw["RewriteRequest: set provider header, strip caller's"]
  rules --> store["CredentialStore (port)"]
  store -.-> env["EnvSource — process env / injected map (here)"]
  store -.-> sm["secret manager / key-mint (production)"]
```

- **The API:** `Credentials::resolve(ExecutionContext, target) → Option<ResolvedCredential>` — *which*
  key (a `Secret`), *why* (`source`), *how* (`header`/format). It owns the `[[credentials]]` rules
  and the backend behind a `CredentialStore` **port**.
- **The backend (here):** an **`EnvSource`** — the value lives in the gateway's environment (process
  env in production; an injected map in tests, so credential tests are hermetic and non-flaky). A
  secret-manager or key-minting backend slots in behind the same port.
- **How to attach:** the provider's `CredentialSchema` (`x-api-key` vs `Bearer`) — vendor knowledge,
  like the hostname, overridable per rule.

> **⭐ State ingestion, again.** As with the auth directory, the backend is config/map-seeded — a
> scenario stands up "acme's key vs the gateway default" with no secret store, then asserts the right
> key on the wire. The same in-memory-backend convention every Service follows.

### What you can build right now

✅ Hold provider keys server-side; the caller never sends one ·
✅ strip the caller's inbound credential (no upstream leak) ·
✅ per-vendor key schema, automatically ·
✅ scope keys by tenant / env / workspace / model (CEL) ·
✅ audit *which* key + *why*, never the value.

---

## Part 2 — under the hood

### A pre-Effect transform + a generic `RewriteRequest`

`credentials` runs at `Stage::FULFILL` (after authz/translate, just before `EFFECT`). It resolves the
credential and emits a **`RewriteRequest`** — set the provider's auth header, remove the caller's
inbound credential. The header **value is a `Secret`** (renders as a hint in trace/audit; only the
executor's `.expose()` reads the bytes, to put them on the wire), and the action carries the
audit-safe `source`. `RewriteRequest` is a *generic* header op — the core names no plugin.

```mermaid
flowchart LR
  req["request<br/>tensorzero-api-key: sk-alice"] --> a["apikey @ AUTH_RESOLVE<br/>→ Identity(alice)"]
  a --> az["authorize @ PRE_EFFECT_POLICY<br/>may alice use this target?"]
  az --> c["credentials @ FULFILL<br/>RewriteRequest: set x-api-key=⟨gw⟩, strip caller's"]
  c --> e["relay @ EFFECT<br/>Forward → api.anthropic.com"]
  e --> w["the REWRITTEN request on the wire<br/>(gateway's key; caller's gone)"]
```

### Why it isn't auth's `Enrich` (two enrichers, two targets)

Both are "enrichment," of *different* targets: auth's `Enrich` is `ContextUpdate::Identity` — it
enriches the **call's context** (the *who*). Credentials' `RewriteRequest` enriches the **outbound
request** (the provider key on the wire). A provider key is not identity and doesn't belong in the
context — reusing the Identity enrich would be wrong, not DRY. Two enrichers, the one Plugin-vs-Service
pattern. And it's a *separate plugin*, not bolted onto the Provider: the Provider declares only the
*schema* (where a key goes); the Credentials service owns *which* key.

### Where each level is tested

| Level | What | Test |
| --- | --- | --- |
| **Tier-1** (in-process) | env + schema + CEL scoping; missing-env → none; unscoped → keyless | `src/credentials/` |
| **`decide`** | the `injects` action (hint + source); the secret absent from the trace | `decide_shows_the_redacted_credential_action`, `the_secret_never_appears_in_the_decision_trace` |
| **`execute` LocalHttp** | gateway's key received, caller's stripped, per-vendor schema | `gateway_injects_…`, `injection_uses_the_provider_key_schema_openai`, `callers_inbound_credential_is_stripped` |
| **`execute` LocalHttp (scope)** | BYOK per tenant / per env | `credential_is_scoped_by_tenant`, `credential_scoped_per_environment_dev_and_prod` |
| **cassette / live** | a real injected-key call, frozen + against Anthropic | `cassette_credential_injection_real`, `live_credential_injection_against_anthropic` |

## From spike to production

| Stubbed here | Production build | Behind the seam |
| --- | --- | --- |
| `EnvSource` (process env) | a **secret manager** (Vault / cloud KMS) backend | the `CredentialStore` port — `resolve` doesn't change |
| keys managed offline, gateway references them | **gateway-side key minting + rotation**, automatic per env/workspace → double-layer accountability (gateway *and* provider dashboards slice the same) | the same `resolve` contract — the backend becomes a mint service |
| single-field schema (header/Bearer) | multi-field schemes (e.g. **AWS SigV4** signing) | `CredentialSchema` on the Provider |

**The architecture consequence.** Every step is a backend behind the `CredentialStore` port or a
richer `CredentialSchema` — `resolve`'s contract, the `RewriteRequest` action, and the relay are
untouched. A secrets team builds the Vault backend, a platform team the minting service, in parallel,
with no change to auth or the engine. The whole point of Chapter 4: standing up a *second* Service
beside auth cost **zero** edits to the auth files — the Plugin-vs-Service split paying off exactly as
designed.

## Next

The caller authenticates to us, is authorized per target, and never touches the provider's key. From
here the gateway does real work *with* the resolved identity + target — starting with reading **token
usage off the answer**, the first **post-Effect** plugin: **[Chapter 5 — Usage →](05-usage.md)**.
