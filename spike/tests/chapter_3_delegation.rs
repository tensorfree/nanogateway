//! # Chapter 3 — Delegation: "Claude on behalf of Alice", every hop
//!
//! Chapter 2 resolves a *single* Identity: one credential → one who. But a real call
//! is rarely one actor. A human (Alice) talks to an agent (Claude), which calls an MCP
//! tool, which spawns a sub-agent, which finally hits the gateway. That's still auth —
//! it just asks two questions a single Identity can't answer:
//!   * **Who decides?** — authority keys on the **Principal** (Alice). The agents in
//!     between only ever *attenuate* scope; they never add authority (commitment #4).
//!   * **Who did what?** — the **full chain** of actors is carried for audit, however
//!     many hops, across however many boundaries.
//!
//! This is the *two chains* of `auth.md` (authorship + delegation) meeting the data
//! plane. The carrier is a header `tensorzero-delegation` holding an HS256 JWT in
//! **RFC 8693 nested-`act`** shape — `{ "sub": "alice", "act": { "sub": "claude",
//! "act": … } }`. `sub` is the Principal; the outermost `act` is the most-recent
//! actor; nesting deeper is the prior chain — so the nesting *is* the audit trail. The
//! `delegation` plugin validates it (the signature is the IdP's attestation — one
//! trust domain here; per-hop federation across *different* trust domains,
//! SPIFFE-style with one verification key per boundary, is the next step) and resolves
//! a `DelegationChain`.
//!
//! Plugin under test: `src/plugins/delegation.rs`.

use spike::scenarios::{cassette, decide, execute, mint_hs256, refuses_to_build, Drive, Upstream};

/// Mint a nested-`act` delegation token (RFC 8693) signed by the IdP secret.
fn delegation_token(claims: &str) -> String {
    mint_hs256("idp-secret", claims)
}

/// The two-hop case the chapter opens on: Alice (via the IdP) acting through Claude.
/// The `delegation` plugin resolves the **Principal** (so authorization decides on
/// Alice — `enrich` shows her directory identity) AND the full **chain** (the
/// who-acted-for-whom trail: `alice` acting through `claude`). Same `decide`/`serve`
/// spine as every other authenticator — only the credential shape differs.
#[tokio::test]
async fn delegation_resolves_principal_and_actor_chain() {
    let token = delegation_token(r#"{"sub":"alice","act":{"sub":"claude"}}"#);
    let config = r#"
[providers.anthropic]

[users.alice]
tenant = "acme"
roles  = ["engineer"]

[plugins.delegation]

[plugins.delegation.backend]
kind   = "shared-secret"
secret = "idp-secret"
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { tensorzero-delegation: "__TOKEN__" }
  body: '{"model":"claude-haiku-4-5","messages":[]}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  actions:
    - resolve:    { provider: anthropic }
    - enrich:     { id: alice, tenant: acme, roles: [engineer] }
    - delegation: { principal: alice, actors: [claude] }
    - forward:    { host: api.anthropic.com, path: /v1/messages }
"#
    .replace("__TOKEN__", &token);
    decide(config, &scenario).await;
}

/// **Commitment #4, with teeth.** The *same* call carries Alice (Principal) acting
/// through Claude (Actor). A rule keyed on the **Principal** (`identity.id ==
/// "alice"`) forwards — authority decides on Alice. The *identical* rule keyed on the
/// **Actor** (`identity.id == "claude"`) **denies** — even though Claude is right
/// there in the chain, the agent never drives the decision. Authority anchors on the
/// Principal; actors are audit, not authority.
#[tokio::test]
async fn authorization_keys_on_the_principal_never_the_actor() {
    let token = delegation_token(r#"{"sub":"alice","act":{"sub":"claude"}}"#);

    // Rule on the PRINCIPAL → authorized → forward.
    let on_principal = r#"
[providers.anthropic]

[plugins.delegation]

[plugins.delegation.backend]
kind   = "shared-secret"
secret = "idp-secret"

[[authz.rules]]
provider = "anthropic"
model    = "claude-opus-4-8"
cel      = 'identity.id == "alice"'
"#;
    let on_principal_scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { tensorzero-delegation: "__TOKEN__" }
  body: '{"model":"claude-opus-4-8","messages":[]}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  actions:
    - resolve:    { provider: anthropic, model: claude-opus-4-8 }
    - enrich:     { id: alice }
    - delegation: { principal: alice, actors: [claude] }
    - forward:    { host: api.anthropic.com, path: /v1/messages }
"#
    .replace("__TOKEN__", &token);
    decide(on_principal, &on_principal_scenario).await;

    // The SAME chain, the SAME rule shape — but keyed on the ACTOR. Claude is in the
    // chain, yet authority reads the Principal (alice), so `identity.id == "claude"`
    // is false → 403. The actor cannot authorize the call.
    let on_actor = r#"
[providers.anthropic]

[plugins.delegation]

[plugins.delegation.backend]
kind   = "shared-secret"
secret = "idp-secret"

[[authz.rules]]
provider = "anthropic"
model    = "claude-opus-4-8"
cel      = 'identity.id == "claude"'
"#;
    let on_actor_scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { tensorzero-delegation: "__TOKEN__" }
  body: '{"model":"claude-opus-4-8","messages":[]}'
expect:
  reject: 403
"#
    .replace("__TOKEN__", &token);
    decide(on_actor, &on_actor_scenario).await;
}

/// **Commitment #4, the deep version: the actor's *privileges* never leak.** It isn't
/// just that the actor's *id* fails to match a rule — the actor's whole Execution
/// Context (roles, memberships) is firewalled from the decision. Here Claude (the
/// actor) is an `admin`; Alice (the principal) is not. Against an admin-gated target:
///   * carried as **Alice acting through Claude** → 403 — Claude's `admin` is never
///     consulted, because authority reads Alice's full context, not the caller's;
///   * called **directly as Claude** (his own key, no delegation) → 200 — now Claude
///     *is* the principal, so his `admin` applies.
/// Same human, opposite outcomes — the actor chain is audit, not power. This also
/// exercises `apikey` + `delegation` composed in one gateway.
#[tokio::test]
async fn actor_privileges_never_leak_into_the_decision() {
    let config = r#"
[providers.anthropic]

[users.claude]
tenant      = "acme"
roles       = ["admin"]
credentials = { api-key = ["sk-claude"] }

[users.alice]
tenant = "acme"                 # no admin role

[plugins.apikey]

[plugins.delegation]

[plugins.delegation.backend]
kind   = "shared-secret"
secret = "idp-secret"

[[authz.rules]]
provider = "anthropic"
model    = "claude-opus-4-8"
cel      = '"admin" in identity.roles'
"#;
    // Alice acting THROUGH Claude: authority = Alice (not admin) → 403, even though the
    // immediate actor Claude is an admin. The actor's role does not enter the decision.
    let token = delegation_token(r#"{"sub":"alice","act":{"sub":"claude"}}"#);
    let through_claude = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { tensorzero-delegation: "__TOKEN__" }
  body: '{"model":"claude-opus-4-8","messages":[]}'
expect:
  reject: 403
"#
    .replace("__TOKEN__", &token);
    decide(config, &through_claude).await;

    // The SAME Claude, calling directly (his own key, no delegation): now he IS the
    // principal → his admin role applies → forward.
    let claude_directly = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { tensorzero-api-key: sk-claude }
  body: '{"model":"claude-opus-4-8","messages":[]}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
"#;
    decide(config, claude_directly).await;
}

/// The full chain the chapter promised: a human and *three* agents across as many hops
/// — Alice → Claude → MCP tool → sub-agent → the gateway. The nested `act` carries every
/// link; the resolved chain lists them earliest-first (the order Alice's authority was
/// passed outward). No two-hop limit — the carrier is recursive.
#[tokio::test]
async fn delegation_chain_carries_every_hop() {
    // sub (alice) ← act (claude) ← act (mcp-tool) ← act (sub-agent, most recent).
    let token = delegation_token(
        r#"{"sub":"alice","act":{"sub":"sub-agent","act":{"sub":"mcp-tool","act":{"sub":"claude"}}}}"#,
    );
    let config = r#"
[providers.anthropic]

[plugins.delegation]

[plugins.delegation.backend]
kind   = "shared-secret"
secret = "idp-secret"
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { tensorzero-delegation: "__TOKEN__" }
  body: '{"model":"claude-haiku-4-5","messages":[]}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  actions:
    - resolve:    { provider: anthropic }
    - enrich:     { id: alice }
    - delegation: { principal: alice, actors: [claude, mcp-tool, sub-agent] }
    - forward:    { host: api.anthropic.com, path: /v1/messages }
"#
    .replace("__TOKEN__", &token);
    decide(config, &scenario).await;
}

/// An **invalid** delegation token (wrong secret) is resolve-or-absent, never an
/// error: `delegation` emits nothing, and `authorize` 401s the restricted target —
/// exactly the anonymous case. A forged on-behalf-of claim simply doesn't resolve.
#[tokio::test]
async fn invalid_delegation_token_is_absent_not_an_error() {
    let forged = mint_hs256("not-the-idp-secret", r#"{"sub":"alice","act":{"sub":"claude"}}"#);
    let config = r#"
[providers.anthropic]

[plugins.delegation]

[plugins.delegation.backend]
kind   = "shared-secret"
secret = "idp-secret"

[[authz.rules]]
provider = "anthropic"
model    = "claude-opus-4-8"
cel      = 'identity.id == "alice"'
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { tensorzero-delegation: "__TOKEN__" }
  body: '{"model":"claude-opus-4-8","messages":[]}'
expect:
  reject: 401
"#
    .replace("__TOKEN__", &forged);
    decide(config, &scenario).await;
}

/// A validly-**signed** token whose chain is structurally broken (an `act` with no
/// `sub`) is resolve-or-absent too — parsing **fails closed**, distinct from a bad
/// signature. No principal resolves; the restricted target 401s. A malformed chain is
/// never trusted-by-default.
#[tokio::test]
async fn malformed_chain_is_absent_not_an_error() {
    // Correct secret (signature valid), but the inner `act` carries no `sub`.
    let token = delegation_token(r#"{"sub":"alice","act":{"role":"oops"}}"#);
    let config = r#"
[providers.anthropic]

[plugins.delegation]

[plugins.delegation.backend]
kind   = "shared-secret"
secret = "idp-secret"

[[authz.rules]]
provider = "anthropic"
model    = "claude-opus-4-8"
cel      = 'identity.id == "alice"'
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { tensorzero-delegation: "__TOKEN__" }
  body: '{"model":"claude-opus-4-8","messages":[]}'
expect:
  reject: 401
"#
    .replace("__TOKEN__", &token);
    decide(config, &scenario).await;
}

// ── JWT validation has teeth: tamper, issuer, empty-secret ─────────────────────────

/// A token whose **signature doesn't match its content** is rejected — proving the HMAC
/// is actually verified, not merely parsed. We splice Alice's header+payload onto a
/// *different* token's signature (both signed with the right secret): the structure is
/// valid, the claims say `alice`, but the signature is over other content → no resolve →
/// 401 at a restricted target. (Distinct from the wrong-secret case: here the secret is
/// right but the bytes were altered after signing.)
#[tokio::test]
async fn tampered_token_is_rejected() {
    let alice = delegation_token(r#"{"sub":"alice","act":{"sub":"claude"}}"#);
    let other = delegation_token(r#"{"sub":"mallory","act":{"sub":"x"}}"#);
    // Alice's `header.payload` + the OTHER token's signature → signature ≠ content.
    let alice_hp = alice.rsplit_once('.').expect("jwt has 3 segments").0;
    let other_sig = other.rsplit_once('.').expect("jwt has 3 segments").1;
    let tampered = format!("{alice_hp}.{other_sig}");
    let config = r#"
[providers.anthropic]

[plugins.delegation]
[plugins.delegation.backend]
kind   = "shared-secret"
secret = "idp-secret"

[[authz.rules]]
provider = "anthropic"
model    = "claude-opus-4-8"
cel      = 'identity.id == "alice"'
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { tensorzero-delegation: "__TOKEN__" }
  body: '{"model":"claude-opus-4-8","messages":[]}'
expect:
  reject: 401
"#
    .replace("__TOKEN__", &tampered);
    decide(config, &scenario).await;
}

/// When `issuer` is configured, the token's `iss` must match: a matching `iss` resolves
/// and forwards; a foreign `iss` is resolve-or-absent → 401. (The `issuer` knob was
/// plumbed but untested.)
#[tokio::test]
async fn issuer_is_validated_when_configured() {
    let config = r#"
[providers.anthropic]

[plugins.delegation]
[plugins.delegation.backend]
kind   = "shared-secret"
secret = "idp-secret"
issuer = "https://idp.acme"

[[authz.rules]]
provider = "anthropic"
model    = "claude-opus-4-8"
cel      = 'identity.id == "alice"'
"#;
    // Matching `iss` → authority resolves on alice → forward.
    let good = mint_hs256("idp-secret", r#"{"sub":"alice","iss":"https://idp.acme","act":{"sub":"claude"}}"#);
    let forwards = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { tensorzero-delegation: "__TOKEN__" }
  body: '{"model":"claude-opus-4-8","messages":[]}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
"#
    .replace("__TOKEN__", &good);
    decide(config, &forwards).await;

    // Foreign `iss` → resolve-or-absent → 401. Same secret, wrong issuer.
    let evil = mint_hs256("idp-secret", r#"{"sub":"alice","iss":"https://evil.example","act":{"sub":"claude"}}"#);
    let rejects = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { tensorzero-delegation: "__TOKEN__" }
  body: '{"model":"claude-opus-4-8","messages":[]}'
expect:
  reject: 401
"#
    .replace("__TOKEN__", &evil);
    decide(config, &rejects).await;
}

/// A `shared-secret` backend with an EMPTY `secret` is refused at BUILD — an empty HMAC
/// key would verify attacker-minted tokens (anyone can sign with `""`). Fail-fast, not a
/// runtime foot-gun.
#[tokio::test]
async fn empty_shared_secret_refuses_to_build() {
    let config = r#"
[providers.anthropic]

[plugins.delegation]
[plugins.delegation.backend]
kind   = "shared-secret"
secret = ""
"#;
    refuses_to_build(config, "non-empty"); // pinned to the guard's message, not just any "secret"
}

/// **Over the socket** — the `decide` tests prove the chain resolves; this proves the JWT
/// *carrier survives the real transport*: the `tensorzero-delegation` header travels through
/// the same axum server `main` boots, the `delegation` plugin parses it, and the governed call
/// forwards. Run in-process AND over a socket — the header-handling path differs only across the
/// wire, so both must carry it.
#[tokio::test]
async fn a_delegated_call_is_carried_over_the_socket() {
    let token = delegation_token(r#"{"sub":"alice","act":{"sub":"claude"}}"#);
    let config = r#"
[providers.anthropic]

[users.alice]
tenant = "acme"

[plugins.delegation]

[plugins.delegation.backend]
kind   = "shared-secret"
secret = "idp-secret"
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { tensorzero-delegation: "__TOKEN__" }
  body: '{"model":"claude-haiku-4-5","messages":[]}'
upstream:
  status: 200
  body: '{"role":"assistant","content":[{"type":"text","text":"hi"}]}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
"#
    .replace("__TOKEN__", &token);
    execute(Drive::InProcess, Upstream::Mock, config, &scenario).await;
    execute(Drive::OverHttp, Upstream::Mock, config, &scenario).await;
}

/// **Cassette — a delegated call, recorded then replayed.** A real Anthropic call made on
/// behalf of the `alice → claude` chain: the `delegation` plugin validates the token and
/// resolves the chain, the gateway injects its real key, and the answer is recorded once
/// then replayed forever. No `upstream:` — the cassette IS the upstream. On replay the
/// token is still validated and the chain still resolved (pre-effect, before the FULFILL
/// shortcut), so a cassette HIT carries the same audit chain as the live call.
#[tokio::test]
async fn cassette_delegated_real_call() {
    let token = delegation_token(r#"{"sub":"alice","act":{"sub":"claude"}}"#);
    let config = r#"
[providers.anthropic]

[users.alice]
tenant = "acme"

[plugins.delegation]

[plugins.delegation.backend]
kind   = "shared-secret"
secret = "idp-secret"

[[credentials]]
provider = "anthropic"
env      = "ANTHROPIC_API_KEY"

[plugins.recorder.backend]
kind = "filesystem"
dir  = "tests/fixtures/cassettes"
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { tensorzero-delegation: "__TOKEN__", anthropic-version: "2023-06-01", tensorzero-vcr: delegation-real-unary }
  body: '{"model":"claude-haiku-4-5-20251001","max_tokens":16,"messages":[{"role":"user","content":"What is the capital of Japan? Answer in one word."}]}'
expect:
  body: Tokyo
"#;
    cassette(config, &scenario.replace("__TOKEN__", &token)).await;
}

/// **Cassette — a delegated *streamed* call.** Same `alice → claude` chain, the streaming wire
/// shape: a real Anthropic SSE answer recorded chunk-for-chunk then replayed. The token is
/// validated and the chain resolved on the HIT exactly as unary — proving delegation is wire-shape
/// agnostic. (Fixture recorded locally on first MISS, then committed.)
#[tokio::test]
async fn cassette_delegated_real_streamed_call() {
    let token = delegation_token(r#"{"sub":"alice","act":{"sub":"claude"}}"#);
    let config = r#"
[providers.anthropic]

[users.alice]
tenant = "acme"

[plugins.delegation]

[plugins.delegation.backend]
kind   = "shared-secret"
secret = "idp-secret"

[[credentials]]
provider = "anthropic"
env      = "ANTHROPIC_API_KEY"

[plugins.recorder.backend]
kind = "filesystem"
dir  = "tests/fixtures/cassettes"
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { tensorzero-delegation: "__TOKEN__", anthropic-version: "2023-06-01", tensorzero-vcr: delegation-real-stream }
  body: '{"model":"claude-haiku-4-5-20251001","max_tokens":16,"stream":true,"messages":[{"role":"user","content":"What is the capital of Japan? Answer in one word."}]}'
expect:
  body: Tokyo
"#;
    cassette(config, &scenario.replace("__TOKEN__", &token)).await;
}
