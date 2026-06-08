//! # Chapter 2 — Identity: authentication resolves, authorization decides
//!
//! Chapter 1 forwarded blind. Chapter 2 asks *who is calling* — and gets the one
//! thing the first pass got wrong out of the way first: **authentication is not
//! authorization.**
//!
//! * **Authentication** turns a credential into an `Identity` — a pure read. It
//!   resolves-or-leaves-absent; it NEVER rejects. Its output is an **Enrich**
//!   action that stamps the resolved user onto the call's context.
//! * **Authorization** decides what that (maybe-absent) Identity means at a target.
//!
//! We assert the **Actions** the chain produced — `Resolve`, the auth `Enrich`
//! (with *who* was resolved), the terminal `Forward`/`Reject` — not the chain's
//! middleware-name shape (which is incidental). The enrich step *is* the proof
//! authentication ran and *who* it produced.
//!
//! Same grid as Chapter 1 (`spike::scenarios`): `decide` is the no-execution
//! corner; config (TOML) + scenario (YAML) are inline in every test.

use spike::scenarios::{
    cassette, decide, execute, mint_hs256, refuses_to_build, serve_http_reloadable, Drive, Upstream,
};

/// A request bearing a known API key resolves to an Identity and forwards. The
/// auth step is an **Enrich** carrying the user (id + tenant + roles) — that's the
/// fact we assert, not "apikey ran."
#[tokio::test]
async fn apikey_enriches_with_the_user_then_forwards() {
    let config = r#"
[providers.anthropic]

[users.alice]
tenant       = "acme"
account_type = "user"
roles        = ["engineer"]
workspaces   = ["engineering/platform", "prod"]   # named, NESTED workspace nodes
credentials  = { api-key = ["sk-test-alice"] }

[plugins.apikey]
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { tensorzero-api-key: sk-test-alice }
  body: '{"model":"claude-haiku-4-5","messages":[{"role":"user","content":"hi"}]}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  actions:
    - resolve: { provider: anthropic, model: claude-haiku-4-5 }
    # the Enrich carries the full Execution Context — note `engineering` is implied
    # by membership in the nested child `engineering/platform`.
    - enrich:  { id: alice, tenant: acme, roles: [engineer], memberships: [engineering, engineering/platform, prod] }
    - forward: { host: api.anthropic.com, path: /v1/messages }
"#;
    decide(config, scenario).await;
}

/// **Nested workspaces.** A policy on a *parent* node (`engineering`) admits a member
/// of a nested *child* (`engineering/platform`) — subtree semantics. carol, in a
/// different subtree (`research`), is denied.
#[tokio::test]
async fn policy_by_nested_workspace_subtree() {
    let config = r#"
[providers.anthropic]

[users.alice]
tenant      = "acme"
workspaces  = ["engineering/platform/infra"]      # deeply nested
credentials = { api-key = ["sk-alice"] }

[users.carol]
tenant      = "acme"
workspaces  = ["research"]
credentials = { api-key = ["sk-carol"] }

[plugins.apikey]

[[authz.rules]]
provider = "anthropic"
model    = "claude-opus-4-8"
cel      = '"engineering" in identity.memberships'   # the PARENT node
"#;
    // alice is in engineering/platform/infra → also "in" engineering → allowed
    decide(config, r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages, headers: { tensorzero-api-key: sk-alice },
           body: '{"model":"claude-opus-4-8"}' }
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  actions:
    - resolve: { provider: anthropic, model: claude-opus-4-8 }
    - enrich:  { id: alice, memberships: [engineering, engineering/platform, engineering/platform/infra] }
    - forward: { host: api.anthropic.com, path: /v1/messages }
"#).await;
    // carol is in `research` → not under engineering → 403
    decide(config, r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages, headers: { tensorzero-api-key: sk-carol },
           body: '{"model":"claude-opus-4-8"}' }
expect: { reject: 403 }
"#).await;
}

// ── Step 2 — authorization: a per-call ACL keyed on identity × target ─────────
// `apikey` ENRICHES with who's calling; `authorize` DECIDES whether that identity
// may use THIS target (provider + model). A target with no rule is public; a
// restricted target admits only identities its CEL rule allows. NOT a blanket
// "require auth" — most models stay public, specific ones are gated. (Config is
// inlined per test — repetition is fine; a test reads as one self-contained unit.)

/// The identity the rule names (`alice`) is allowed at the restricted model:
/// `authorize` passes silently and the call forwards. The Enrich shows alice was
/// resolved; the terminal Forward shows she got through.
#[tokio::test]
async fn authorize_allows_the_identity_in_the_rule() {
    let config = r#"
[providers.anthropic]

[users.alice]
tenant   = "acme"
credentials  = { api-key = ["sk-alice"] }

[plugins.apikey]

[[authz.rules]]
provider = "anthropic"
model    = "claude-opus-4-8"
cel      = 'identity.id == "alice"'
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { tensorzero-api-key: sk-alice }
  body: '{"model":"claude-opus-4-8","messages":[]}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  actions:
    - resolve: { provider: anthropic, model: claude-opus-4-8 }
    - enrich:  { id: alice, tenant: acme }
    - forward: { host: api.anthropic.com, path: /v1/messages }
"#;
    decide(config, scenario).await;
}

/// A *different* authenticated identity (`bob`) is denied the restricted model:
/// the actions show `bob` was enriched (authentication succeeded) and then a
/// terminal **403** (authorization rejected). Two visibly separate jobs.
#[tokio::test]
async fn authorize_denies_an_identity_not_in_the_rule() {
    let config = r#"
[providers.anthropic]

[users.alice]
tenant   = "acme"
credentials  = { api-key = ["sk-alice"] }

[users.bob]
tenant   = "acme"
credentials  = { api-key = ["sk-bob"] }

[plugins.apikey]

[[authz.rules]]
provider = "anthropic"
model    = "claude-opus-4-8"
cel      = 'identity.id == "alice"'
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { tensorzero-api-key: sk-bob }
  body: '{"model":"claude-opus-4-8","messages":[]}'
expect:
  reject: 403
  actions:
    - resolve: { provider: anthropic, model: claude-opus-4-8 }
    - enrich:  { id: bob, tenant: acme }
    - reject:  403
"#;
    decide(config, scenario).await;
}

/// No credential at a restricted target → **401**, not 403: there is no Enrich at
/// all (nothing to authenticate), so the actions are just `Resolve` then a
/// terminal 401. 401 (who are you?) vs 403 (you, but no) is the honest distinction.
#[tokio::test]
async fn authorize_rejects_401_when_anonymous_at_a_restricted_target() {
    let config = r#"
[providers.anthropic]

[users.alice]
tenant   = "acme"
credentials  = { api-key = ["sk-alice"] }

[plugins.apikey]

[[authz.rules]]
provider = "anthropic"
model    = "claude-opus-4-8"
cel      = 'identity.id == "alice"'
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  body: '{"model":"claude-opus-4-8","messages":[]}'
expect:
  reject: 401
  actions:
    - resolve: { provider: anthropic, model: claude-opus-4-8 }
    - reject:  401
"#;
    decide(config, scenario).await;
}

/// A model with NO rule is **public** — it forwards even with no credential: the
/// actions are `Resolve` then `Forward`, with no Enrich (anonymous) and no reject.
/// Authorization is opt-in per target, not a blanket gate.
#[tokio::test]
async fn authorize_leaves_unruled_models_public() {
    let config = r#"
[providers.anthropic]

[users.alice]
tenant   = "acme"
credentials  = { api-key = ["sk-alice"] }

[plugins.apikey]

[[authz.rules]]
provider = "anthropic"
model    = "claude-opus-4-8"
cel      = 'identity.id == "alice"'
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  body: '{"model":"claude-haiku-4-5","messages":[]}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  actions:
    - resolve: { provider: anthropic, model: claude-haiku-4-5 }
    - forward: { host: api.anthropic.com, path: /v1/messages }
"#;
    decide(config, scenario).await;
}

/// A key assigns a **full auth context**, not just a name — the Enrich carries the
/// `attributes` (metadata) bag, and authorization keys on it: only `tier = premium`
/// may use the restricted model. alice (premium) forwards; bob (free) is enriched
/// fine but denied **403**. "We get a lot more from auth than the identity," tested.
#[tokio::test]
async fn authorize_keys_on_assigned_user_metadata() {
    let config = r#"
[providers.anthropic]

[users.alice]
tenant     = "acme"
roles      = ["engineer"]
workspaces = ["platform", "prod"]
attributes = { tier = "premium", team = "infra" }
credentials  = { api-key = ["sk-alice"] }

[users.bob]
tenant     = "acme"
attributes = { tier = "free" }
credentials  = { api-key = ["sk-bob"] }

[plugins.apikey]

[[authz.rules]]
provider = "anthropic"
model    = "claude-opus-4-8"
cel      = 'identity.attributes["tier"] == "premium"'
"#;
    // premium alice → allowed; the Enrich carries her metadata
        let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { tensorzero-api-key: sk-alice }
  body: '{"model":"claude-opus-4-8","messages":[]}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  actions:
    - resolve: { provider: anthropic, model: claude-opus-4-8 }
    - enrich:  { id: alice, tenant: acme, attributes: { tier: premium } }
    - forward: { host: api.anthropic.com, path: /v1/messages }
"#;
    decide(
        config,
            scenario,
    )
    .await;
    // free bob → 403: enriched (authenticated) but his metadata fails the rule
        let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { tensorzero-api-key: sk-bob }
  body: '{"model":"claude-opus-4-8","messages":[]}'
expect:
  reject: 403
  actions:
    - resolve: { provider: anthropic, model: claude-opus-4-8 }
    - enrich:  { id: bob, attributes: { tier: free } }
    - reject:  403
"#;
    decide(
        config,
            scenario,
    )
    .await;
}

// ── Step 3 — a second authenticator: the IdP ─────────────────────────────────
// A SECOND credential type, the enterprise path: validate a Bearer JWT and map its
// claims to an Identity. It emits the SAME `Enrich` action and provides the SAME
// `auth-context-resolved` capability as `apikey` — so `authorize` is unchanged.
// Backend = HS256 shared-secret (hermetic: the test mints a token with the same
// secret). Claims → Identity is a CEL mapping the operator writes.

/// A valid JWT for a user the directory hasn't seen is **JIT-provisioned**: the CEL
/// maps `{sub, org_id, roles}` → an identity, and with no `[users]` entry the
/// service provisions it from the claims. Same `Enrich` shape as `apikey` — only
/// the credential differs.
#[tokio::test]
async fn idp_jit_provisions_an_unknown_user() {
    let token = mint_hs256("test-secret", r#"{"sub":"alice","org_id":"acme","roles":["engineer"]}"#);
    let config = r#"
[providers.anthropic]

[plugins.idp]
claims = '{"id": claims.sub, "tenant": claims.org_id, "roles": claims.roles}'

[plugins.idp.backend]
kind   = "shared-secret"
secret = "test-secret"
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { authorization: "Bearer __TOKEN__" }
  body: '{"model":"claude-haiku-4-5","messages":[]}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  actions:
    - resolve: { provider: anthropic, model: claude-haiku-4-5 }
    - enrich:  { id: alice, tenant: acme, roles: [engineer] }
    - forward: { host: api.anthropic.com, path: /v1/messages }
"#
    .replace("__TOKEN__", &token);
    decide(config, &scenario).await;
}

/// A JWT for a user **already in the directory** resolves to the *directory's*
/// identity — the gateway is authoritative for WHAT. alice's token carries only WHO
/// (`sub`/`org_id`); the Enrich shows her directory roles + attributes (`tier`,
/// `staff-engineer`), which the token never sent. That's the membership/attribute
/// **override**: the IdP says who, the gateway says what.
#[tokio::test]
async fn idp_existing_directory_user_overrides_token_claims() {
    let token = mint_hs256("test-secret", r#"{"sub":"alice","org_id":"acme"}"#);
    let config = r#"
[providers.anthropic]

[users.alice]
tenant     = "acme"
roles      = ["staff-engineer"]
workspaces = ["platform"]
attributes = { tier = "premium" }

[plugins.idp]
claims = '{"id": claims.sub, "tenant": claims.org_id}'

[plugins.idp.backend]
kind   = "shared-secret"
secret = "test-secret"
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { authorization: "Bearer __TOKEN__" }
  body: '{"model":"claude-haiku-4-5","messages":[]}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  actions:
    - resolve: { provider: anthropic }
    - enrich:  { id: alice, tenant: acme, roles: [staff-engineer], attributes: { tier: premium } }
    - forward: { host: api.anthropic.com, path: /v1/messages }
"#
    .replace("__TOKEN__", &token);
    decide(config, &scenario).await;
}

/// **Authorization is written once.** The same `authorize` rule (`identity.id ==
/// "alice"`) judges an identity that arrived via the *IdP* exactly as it judged one
/// from `apikey`: alice's token forwards, bob's token 403s. `authorize` never knew
/// which authenticator ran — it reads the resolved Identity, nothing else.
#[tokio::test]
async fn idp_identity_flows_into_authorize_unchanged() {
    let alice = mint_hs256("test-secret", r#"{"sub":"alice","org_id":"acme"}"#);
    let bob = mint_hs256("test-secret", r#"{"sub":"bob","org_id":"acme"}"#);
    let config = r#"
[providers.anthropic]

[plugins.idp]
claims = '{"id": claims.sub, "tenant": claims.org_id}'

[plugins.idp.backend]
kind   = "shared-secret"
secret = "test-secret"

[[authz.rules]]
provider = "anthropic"
model    = "claude-opus-4-8"
cel      = 'identity.id == "alice"'
"#;
    // alice via IdP → authorized → forward
        let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { authorization: "Bearer __TOKEN__" }
  body: '{"model":"claude-opus-4-8","messages":[]}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  actions:
    - resolve: { provider: anthropic, model: claude-opus-4-8 }
    - enrich:  { id: alice, tenant: acme }
    - forward: { host: api.anthropic.com, path: /v1/messages }
"#
        .replace("__TOKEN__", &alice);
    decide(
        config,
            &scenario,
    )
    .await;
    // bob via IdP → denied by the same rule → 403
        let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { authorization: "Bearer __TOKEN__" }
  body: '{"model":"claude-opus-4-8","messages":[]}'
expect:
  reject: 403
  actions:
    - resolve: { provider: anthropic, model: claude-opus-4-8 }
    - enrich:  { id: bob, tenant: acme }
    - reject:  403
"#
        .replace("__TOKEN__", &bob);
    decide(
        config,
            &scenario,
    )
    .await;
}

/// An **invalid** token (wrong shape / wrong secret) is resolve-or-absent, never an
/// error: `idp` emits nothing, and `authorize` 401s the restricted target — exactly
/// the anonymous case. Authentication never 500s on a bad credential.
#[tokio::test]
async fn idp_invalid_token_is_absent_not_an_error() {
    let config = r#"
[providers.anthropic]

[plugins.idp]
claims = '{"id": claims.sub, "tenant": claims.org_id}'

[plugins.idp.backend]
kind   = "shared-secret"
secret = "test-secret"

[[authz.rules]]
provider = "anthropic"
model    = "claude-opus-4-8"
cel      = 'identity.id == "alice"'
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { authorization: "Bearer not-a-real-jwt" }
  body: '{"model":"claude-opus-4-8","messages":[]}'
expect:
  reject: 401
  actions:
    - resolve: { provider: anthropic, model: claude-opus-4-8 }
    - reject:  401
"#;
    decide(config, scenario).await;
}

/// **BOTH authenticators at once.** `apikey` and `idp` are active in the *same*
/// gateway; there is no `any`/`all` combinator — each adapter resolves its OWN
/// credential kind, and they share one directory. A `tensorzero-api-key` call resolves alice
/// via `apikey`; a `Bearer <jwt>` call resolves bob via `idp` — same engine, same
/// downstream `authorize`, which never knew which adapter ran. (Authn separated from
/// policy: "use both" is just "both adapters present," not a boolean fold.)
#[tokio::test]
async fn both_authenticators_resolve_by_credential_kind() {
    let bob = mint_hs256("test-secret", r#"{"sub":"bob","org_id":"acme","roles":["contractor"]}"#);
    let config = r#"
[providers.anthropic]

# alice authenticates with a gateway API key (lives in the directory)
[users.alice]
tenant      = "acme"
roles       = ["engineer"]
credentials = { api-key = ["sk-alice"] }

# both adapters are ON — each handles the credential kind it understands
[plugins.apikey]

[plugins.idp]
claims = '{"id": claims.sub, "tenant": claims.org_id, "roles": claims.roles}'

[plugins.idp.backend]
kind   = "shared-secret"
secret = "test-secret"
"#;
    // an API-key caller → resolved by `apikey`
        let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { tensorzero-api-key: sk-alice }
  body: '{"model":"claude-haiku-4-5","messages":[]}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  actions:
    - resolve: { provider: anthropic, model: claude-haiku-4-5 }
    - enrich:  { id: alice, tenant: acme, roles: [engineer] }
    - forward: { host: api.anthropic.com, path: /v1/messages }
"#;
    decide(
        config,
            scenario,
    )
    .await;
    // a JWT caller, SAME gateway → resolved by `idp` (JIT from claims)
        let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { authorization: "Bearer __TOKEN__" }
  body: '{"model":"claude-haiku-4-5","messages":[]}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  actions:
    - resolve: { provider: anthropic, model: claude-haiku-4-5 }
    - enrich:  { id: bob, tenant: acme, roles: [contractor] }
    - forward: { host: api.anthropic.com, path: /v1/messages }
"#
        .replace("__TOKEN__", &bob);
    decide(
        config,
            &scenario,
    )
    .await;
}

/// The keystone fail-fast: `authorize` REQUIRES the `auth-context-resolved`
/// Capability that an authenticator PROVIDES. Configure `authorize` with NO
/// authenticator and the gateway **refuses to build** — a misconfigured gateway
/// must not start. The first real Capability edge in action.
#[test]
fn authorize_without_an_authenticator_refuses_to_build() {
    refuses_to_build(
        r#"
[providers.anthropic]

[[authz.rules]]
provider = "anthropic"
model    = "claude-opus-4-8"
cel      = 'identity.id == "alice"'
"#,
        "auth-context-resolved",
    );
}

// ── Step 4 — management routes (control plane) ────────────────────────────────
// The api-key plugin contributes its OWN routes under `/api/v1/plugins/apikey`
// (`POST /keys` to mint, `DELETE /keys/{key}` to revoke) — answered locally, beside
// the proxy fallback, never forwarded. Guarded by the SAME `AuthzEngine` as proxy
// traffic — just a `Management { resource, action }` target instead of `Llm`. These
// are REGULAR scenarios over real HTTP (`execute` / `OverHttp`): a 200/204 served
// from within the gateway is `served:`, a denial is `reject:` exactly like the data
// plane. The mint/revoke behavior itself is Tier-1 tested in-process.

/// An admin mints a key: `POST /api/v1/plugins/apikey/keys` → 200 with a fresh key.
/// The gate is a control-plane authz rule (`resource = "api-key"`, requires `admin`).
#[tokio::test]
async fn admin_mints_a_key() {
    let config = r#"
[providers.anthropic]

[users.admin]
tenant      = "acme"
roles       = ["admin"]
credentials = { api-key = ["sk-admin"] }

[plugins.apikey]

[[authz.rules]]            # same engine as the data plane, control-plane target
resource = "api-key"
cel      = '"admin" in identity.roles'
"#;
    let scenario = r#"
request:
  method: POST
  path: /api/v1/plugins/apikey/keys
  headers: { tensorzero-api-key: sk-admin, content-type: application/json }
  body: '{"user":"alice"}'
expect:
  served: 200            # served from within the gateway, never dialed upstream
  body: '"key":"sk-'     # a fresh key in the response
"#;
    execute(Drive::OverHttp, Upstream::Mock, config, scenario).await;
}

/// **The same CEL vocabulary spans both planes.** A management route is authorized by
/// the identical `identity.*` grammar the data plane uses — so "only **alice** may mint
/// a key" is one rule keyed on `identity.id`, no different in kind from "only alice may
/// call opus" (Step 2). Alice — named in the rule — mints (200); bob, authenticated by
/// the same plugin but not named, is denied (403) by that same rule. The engine doesn't
/// care that the target is `Management` rather than `Llm`; the policy grammar is one.
#[tokio::test]
async fn only_a_named_user_may_mint_a_key() {
    let config = r#"
[providers.anthropic]

[users.alice]
tenant      = "acme"
credentials = { api-key = ["sk-alice"] }

[users.bob]
tenant      = "acme"
credentials = { api-key = ["sk-bob"] }

[plugins.apikey]

[[authz.rules]]            # identity-specific — the SAME vocabulary as a data-plane rule
resource = "api-key"
cel      = 'identity.id == "alice"'
"#;
    // alice — named in the rule — mints.
    let alice_mints = r#"
request:
  method: POST
  path: /api/v1/plugins/apikey/keys
  headers: { tensorzero-api-key: sk-alice, content-type: application/json }
  body: '{"user":"bob"}'
expect: { served: 200, body: '"key":"sk-' }
"#;
    execute(Drive::OverHttp, Upstream::Mock, config, alice_mints).await;

    // bob — authenticated by the same plugin, but not the named user — denied (403) by
    // the same rule. Positive + negative on one control-plane rule.
    let bob_denied = r#"
request:
  method: POST
  path: /api/v1/plugins/apikey/keys
  headers: { tensorzero-api-key: sk-bob, content-type: application/json }
  body: '{"user":"bob"}'
expect: { reject: 403 }
"#;
    execute(Drive::OverHttp, Upstream::Mock, config, bob_denied).await;
}

/// A non-admin (authenticated, but no `admin` role) is **403** — authentication
/// succeeded, authorization (the same engine) denied. Two separate jobs.
#[tokio::test]
async fn non_admin_is_forbidden_from_minting() {
    let config = r#"
[providers.anthropic]

[users.alice]
tenant      = "acme"
credentials = { api-key = ["sk-alice"] }

[plugins.apikey]

[[authz.rules]]
resource = "api-key"
cel      = '"admin" in identity.roles'
"#;
    let scenario = r#"
request:
  method: POST
  path: /api/v1/plugins/apikey/keys
  headers: { tensorzero-api-key: sk-alice, content-type: application/json }
  body: '{"user":"alice"}'
expect: { reject: 403 }
"#;
    execute(Drive::OverHttp, Upstream::Mock, config, scenario).await;
}

/// No credential → **401** (who are you?), distinct from the 403 above.
#[tokio::test]
async fn anonymous_cannot_mint() {
    let config = r#"
[providers.anthropic]

[users.admin]
tenant      = "acme"
roles       = ["admin"]
credentials = { api-key = ["sk-admin"] }

[plugins.apikey]

[[authz.rules]]
resource = "api-key"
cel      = '"admin" in identity.roles'
"#;
    let scenario = r#"
request:
  method: POST
  path: /api/v1/plugins/apikey/keys
  headers: { content-type: application/json }
  body: '{"user":"alice"}'
expect: { reject: 401 }
"#;
    execute(Drive::OverHttp, Upstream::Mock, config, scenario).await;
}

/// The management plane authorizes default-DENY: with **no** rule granting it, even an
/// authenticated admin is **403** (mutating the gateway is private by default — the
/// opposite of the data plane's public-by-default). Proves the safe default.
#[tokio::test]
async fn management_is_default_deny_without_a_rule() {
    let config = r#"
[providers.anthropic]

[users.admin]
tenant      = "acme"
roles       = ["admin"]
credentials = { api-key = ["sk-admin"] }

[plugins.apikey]
"#; // no [[authz.rules]] for api-key
    let scenario = r#"
request:
  method: POST
  path: /api/v1/plugins/apikey/keys
  headers: { tensorzero-api-key: sk-admin, content-type: application/json }
  body: '{"user":"alice"}'
expect: { reject: 403 }
"#;
    execute(Drive::OverHttp, Upstream::Mock, config, scenario).await;
}

/// **Action-scoped** management authz, proving the engine generalizes: engineers may
/// **create** keys but only admins may **delete** them — two rules keyed on
/// `(resource, action)`. An engineer mints (200) but a revoke is denied (403).
#[tokio::test]
async fn management_authz_is_action_scoped() {
    let config = r#"
[providers.anthropic]

[users.eng]
tenant      = "acme"
roles       = ["engineer"]
credentials = { api-key = ["sk-eng"] }

[plugins.apikey]

[[authz.rules]]
resource = "api-key"
action   = "create"
cel      = '"engineer" in identity.roles'

[[authz.rules]]
resource = "api-key"
action   = "delete"
cel      = '"admin" in identity.roles'
"#;
    // engineer can CREATE
    let eng_creates = r#"
request:
  method: POST
  path: /api/v1/plugins/apikey/keys
  headers: { tensorzero-api-key: sk-eng, content-type: application/json }
  body: '{"user":"eng"}'
expect: { served: 200, body: '"key":"sk-' }
"#;
    execute(Drive::OverHttp, Upstream::Mock, config, eng_creates).await;

    // but NOT delete (needs admin)
    let eng_cannot_delete = r#"
request: { method: DELETE, path: /api/v1/plugins/apikey/keys/sk-x, headers: { tensorzero-api-key: sk-eng } }
expect: { reject: 403 }
"#;
    execute(Drive::OverHttp, Upstream::Mock, config, eng_cannot_delete).await;
}

/// An admin revokes a key → 204 (idempotent), gated by the same api-key rule.
#[tokio::test]
async fn admin_revokes_a_key() {
    let config = r#"
[providers.anthropic]

[users.admin]
tenant      = "acme"
roles       = ["admin"]
credentials = { api-key = ["sk-admin"] }

[plugins.apikey]

[[authz.rules]]
resource = "api-key"
cel      = '"admin" in identity.roles'
"#;
    let scenario = r#"
request: { method: DELETE, path: /api/v1/plugins/apikey/keys/sk-whatever, headers: { tensorzero-api-key: sk-admin } }
expect: { served: 204 }
"#;
    execute(Drive::OverHttp, Upstream::Mock, config, scenario).await;
}

// ── Step 5 — richer policies: membership, provider-wide, wildcard, fail-closed ──
// `authorize` rules are CEL over the FULL ExecutionContext, so policies key on
// memberships/roles/attributes — and the target match grew: `model` is optional
// (provider-wide) and supports a trailing-`*` glob. A model-scoped provider with an
// undeterminable model fails CLOSED (no silent bypass).

/// "Only users in workspace `prod` can use opus-4.8." A membership policy — alice
/// (in `prod`) forwards; carol (not in `prod`) is **403**.
#[tokio::test]
async fn policy_by_workspace_membership() {
    let config = r#"
[providers.anthropic]

[users.alice]
tenant      = "acme"
workspaces  = ["prod"]
credentials = { api-key = ["sk-alice"] }

[users.carol]
tenant      = "acme"
workspaces  = ["dev"]
credentials = { api-key = ["sk-carol"] }

[plugins.apikey]

[[authz.rules]]
provider = "anthropic"
model    = "claude-opus-4-8"
cel      = '"prod" in identity.memberships'
"#;
        let scenario = r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages, headers: { tensorzero-api-key: sk-alice },
           body: '{"model":"claude-opus-4-8","messages":[]}' }
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  actions:
    - resolve: { provider: anthropic, model: claude-opus-4-8 }
    - enrich:  { id: alice }
    - forward: { host: api.anthropic.com, path: /v1/messages }
"#;
    decide(
        config,
            scenario,
    )
    .await;
        let scenario = r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages, headers: { tensorzero-api-key: sk-carol },
           body: '{"model":"claude-opus-4-8","messages":[]}' }
expect:
  reject: 403
  actions:
    - resolve: { provider: anthropic, model: claude-opus-4-8 }
    - enrich:  { id: carol }
    - reject:  403
"#;
    decide(
        config,
            scenario,
    )
    .await;
}

/// A **provider-wide** rule (no `model`) gates EVERY model of the provider. Here only
/// admins may use anthropic at all — a non-admin is 403 even on a model with no
/// specific rule.
#[tokio::test]
async fn policy_provider_wide() {
    let config = r#"
[providers.anthropic]

[users.admin]
tenant      = "acme"
roles       = ["admin"]
credentials = { api-key = ["sk-admin"] }

[users.alice]
tenant      = "acme"
credentials = { api-key = ["sk-alice"] }

[plugins.apikey]

[[authz.rules]]
provider = "anthropic"
cel      = '"admin" in identity.roles'
"#;
    // admin → any model forwards
        let scenario = r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages, headers: { tensorzero-api-key: sk-admin },
           body: '{"model":"claude-haiku-4-5","messages":[]}' }
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
"#;
    decide(
        config,
            scenario,
    )
    .await;
    // non-admin → 403 on the SAME otherwise-unruled model (provider-wide gate)
        let scenario = r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages, headers: { tensorzero-api-key: sk-alice },
           body: '{"model":"claude-haiku-4-5","messages":[]}' }
expect:
  reject: 403
"#;
    decide(
        config,
            scenario,
    )
    .await;
}

/// A **wildcard** model rule (`claude-opus-*`) gates the whole family — opus-4-8 is
/// restricted to alice; a non-opus model stays public.
#[tokio::test]
async fn policy_model_wildcard() {
    let config = r#"
[providers.anthropic]

[users.alice]
tenant      = "acme"
credentials = { api-key = ["sk-alice"] }

[plugins.apikey]

[[authz.rules]]
provider = "anthropic"
model    = "claude-opus-*"
cel      = 'identity.id == "alice"'
"#;
    // opus-4-8 matches the glob → gated → anonymous 401
        let scenario = r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages,
           body: '{"model":"claude-opus-4-8","messages":[]}' }
expect: { reject: 401 }
"#;
    decide(
        config,
            scenario,
    )
    .await;
    // haiku does NOT match the glob → public → forwards with no credential
        let scenario = r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages,
           body: '{"model":"claude-haiku-4-5","messages":[]}' }
expect: { forward: { host: api.anthropic.com, path: /v1/messages } }
"#;
    decide(
        config,
            scenario,
    )
    .await;
}

/// **Fail closed:** a provider with a model-scoped rule, hit by a request whose model
/// can't be determined (no model in the body), is **403** — not silently public. This
/// closes the model-omission bypass.
#[tokio::test]
async fn policy_fails_closed_when_model_unknown() {
    let config = r#"
[providers.anthropic]

[users.alice]
tenant      = "acme"
credentials = { api-key = ["sk-alice"] }

[plugins.apikey]

[[authz.rules]]
provider = "anthropic"
model    = "claude-opus-4-8"
cel      = 'identity.id == "alice"'
"#;
    // No `model` field in the body → model undeterminable → fail closed (403), even
    // for alice (we can't verify which model she's targeting).
        let scenario = r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages, headers: { tensorzero-api-key: sk-alice },
           body: '{"messages":[]}' }
expect: { reject: 403 }
"#;
    decide(
        config,
            scenario,
    )
    .await;
}

// ── Step 6 — policies over the WHOLE call (identity × target × request) ────────
// The authorize CEL sees `identity`, `target` (provider + requested model), and
// `request` (method + path) — so one rule expresses cross-cutting policy, the shape
// auth.md's user stories actually take (`(identity, target) -> bool`).

/// "Contractors may only use Haiku-class models." A single provider-wide rule whose
/// CEL branches on the REQUESTED model: non-contractors pass; a contractor passes
/// only for `claude-haiku-*`. Exercises `target.model` in CEL.
#[tokio::test]
async fn policy_contractors_limited_to_haiku() {
    let config = r#"
[providers.anthropic]

[users.alice]
tenant      = "acme"
credentials = { api-key = ["sk-alice"] }

[users.connie]
tenant      = "acme"
attributes  = { contractor = "true" }
credentials = { api-key = ["sk-connie"] }

[plugins.apikey]

[[authz.rules]]
provider = "anthropic"
cel      = 'identity.attributes["contractor"] != "true" || target.model.startsWith("claude-haiku")'
"#;
    // contractor + haiku → allowed
        let scenario = r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages, headers: { tensorzero-api-key: sk-connie },
           body: '{"model":"claude-haiku-4-5","messages":[]}' }
expect: { forward: { host: api.anthropic.com, path: /v1/messages } }
"#;
    decide(
        config,
            scenario,
    )
    .await;
    // contractor + opus → denied
        let scenario = r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages, headers: { tensorzero-api-key: sk-connie },
           body: '{"model":"claude-opus-4-8","messages":[]}' }
expect: { reject: 403 }
"#;
    decide(
        config,
            scenario,
    )
    .await;
    // non-contractor + opus → allowed (the rule only restricts contractors)
        let scenario = r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages, headers: { tensorzero-api-key: sk-alice },
           body: '{"model":"claude-opus-4-8","messages":[]}' }
expect: { forward: { host: api.anthropic.com, path: /v1/messages } }
"#;
    decide(
        config,
            scenario,
    )
    .await;
}

/// A policy keyed on the addressed ENDPOINT: only admins may hit a sensitive path,
/// while normal inference stays open. Exercises `request.path` in CEL.
#[tokio::test]
async fn policy_by_request_path() {
    let config = r#"
[providers.anthropic]

[users.admin]
tenant      = "acme"
roles       = ["admin"]
credentials = { api-key = ["sk-admin"] }

[users.alice]
tenant      = "acme"
credentials = { api-key = ["sk-alice"] }

[plugins.apikey]

[[authz.rules]]
provider = "anthropic"
cel      = '!request.path.contains("/batches") || "admin" in identity.roles'
"#;
    // normal inference path → anyone (alice) forwards
        let scenario = r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages, headers: { tensorzero-api-key: sk-alice },
           body: '{"model":"claude-haiku-4-5","messages":[]}' }
expect: { forward: { host: api.anthropic.com, path: /v1/messages } }
"#;
    decide(
        config,
            scenario,
    )
    .await;
    // the /batches endpoint → non-admin alice denied
        let scenario = r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages/batches, headers: { tensorzero-api-key: sk-alice },
           body: '{"model":"claude-haiku-4-5","messages":[]}' }
expect: { reject: 403 }
"#;
    decide(
        config,
            scenario,
    )
    .await;
}

// ── Review hardening — config validation, rule interaction, credential parsing ──

/// A bad `[auth.cache] kind` is rejected at build — a misconfigured gateway must
/// not start (the cache backend is selected from config like every other backend).
#[test]
fn unknown_cache_kind_refuses_to_build() {
    refuses_to_build(
        r#"
[providers.anthropic]

[auth.cache]
kind = "carrier-pigeon"
"#,
        "unknown kind",
    );
}

/// Provider-wide and model-specific rules COMPOSE (AND): anthropic requires `admin`
/// for everything (provider-wide) AND opus additionally requires `staff` (model). So
/// a staff admin gets opus; an admin without `staff` is allowed haiku but 403 on opus.
#[tokio::test]
async fn provider_wide_and_model_specific_compose() {
    let config = r#"
[providers.anthropic]

[users.boss]
tenant      = "acme"
roles       = ["admin", "staff"]
credentials = { api-key = ["sk-boss"] }

[users.ops]
tenant      = "acme"
roles       = ["admin"]
credentials = { api-key = ["sk-ops"] }

[plugins.apikey]

[[authz.rules]]
provider = "anthropic"
cel      = '"admin" in identity.roles'

[[authz.rules]]
provider = "anthropic"
model    = "claude-opus-4-8"
cel      = '"staff" in identity.roles'
"#;
    // staff admin → opus allowed (both rules pass)
    decide(config, r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages, headers: { tensorzero-api-key: sk-boss },
           body: '{"model":"claude-opus-4-8","messages":[]}' }
expect: { forward: { host: api.anthropic.com, path: /v1/messages } }
"#).await;
    // plain admin → haiku allowed (only the provider-wide rule applies)
    decide(config, r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages, headers: { tensorzero-api-key: sk-ops },
           body: '{"model":"claude-haiku-4-5","messages":[]}' }
expect: { forward: { host: api.anthropic.com, path: /v1/messages } }
"#).await;
    // plain admin → opus DENIED (model rule needs `staff`)
    decide(config, r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages, headers: { tensorzero-api-key: sk-ops },
           body: '{"model":"claude-opus-4-8","messages":[]}' }
expect: { reject: 403 }
"#).await;
}

/// The api-key may ride in `Authorization: Bearer`, and the scheme is
/// case-insensitive (RFC 7235) — `bearer sk-…` authenticates exactly like `tensorzero-api-key`.
/// (Regression lock for the credential-parsing fix.)
#[tokio::test]
async fn api_key_via_lowercase_bearer_authenticates() {
    let config = r#"
[providers.anthropic]

[users.alice]
tenant      = "acme"
roles       = ["engineer"]
credentials = { api-key = ["sk-alice"] }

[plugins.apikey]
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { authorization: "bearer sk-alice" }
  body: '{"model":"claude-haiku-4-5","messages":[]}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  actions:
    - resolve: { provider: anthropic }
    - enrich:  { id: alice, roles: [engineer] }
    - forward: { host: api.anthropic.com, path: /v1/messages }
"#;
    decide(config, scenario).await;
}

// ── The grid — auth runs at every level, like Chapter 1 ───────────────────────
// The auth tests above use `decide` (the decision, no execution) because authn/authz
// IS a decision. But the same chain runs identically when EXECUTED — in-process and
// over a real socket. These prove the credential flows through the real inbound
// server → authenticate → authorize → forward/reject, end to end (the Chapter-1 grid).

/// alice authenticates and is authorized → the upstream is dialed. Proven both
/// in-process and over a real HTTP socket (the credential header rides the wire).
#[tokio::test]
async fn authorized_call_forwards_across_the_grid() {
    let config = r#"
[providers.anthropic]

[users.alice]
tenant      = "acme"
credentials = { api-key = ["sk-alice"] }

[plugins.apikey]

[[authz.rules]]
provider = "anthropic"
model    = "claude-opus-4-8"
cel      = 'identity.id == "alice"'
"#;
    let scenario = r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages,
           headers: { tensorzero-api-key: sk-alice }, body: '{"model":"claude-opus-4-8"}' }
expect: { forward: { host: api.anthropic.com, path: /v1/messages } }
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
    execute(Drive::OverHttp, Upstream::Mock, config, scenario).await;
}

/// bob is authenticated but denied → 403 and the upstream is **never dialed**.
/// Proven in-process and over the socket (the rejection happens before dispatch).
#[tokio::test]
async fn denied_call_rejects_across_the_grid() {
    let config = r#"
[providers.anthropic]

[users.bob]
tenant      = "acme"
credentials = { api-key = ["sk-bob"] }

[plugins.apikey]

[[authz.rules]]
provider = "anthropic"
model    = "claude-opus-4-8"
cel      = 'identity.id == "alice"'
"#;
    let scenario = r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages,
           headers: { tensorzero-api-key: sk-bob }, body: '{"model":"claude-opus-4-8"}' }
expect: { reject: 403 }
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
    execute(Drive::OverHttp, Upstream::Mock, config, scenario).await;
}

/// An anonymous caller at a restricted target → **401** (not 403), and the upstream is
/// never dialed. Proven over the real socket too — the inbound server returns the 401
/// on the wire, the third end-to-end outcome alongside forward and 403.
#[tokio::test]
async fn anonymous_call_rejects_401_across_the_grid() {
    let config = r#"
[providers.anthropic]

[users.alice]
tenant      = "acme"
credentials = { api-key = ["sk-alice"] }

[plugins.apikey]

[[authz.rules]]
provider = "anthropic"
model    = "claude-opus-4-8"
cel      = 'identity.id == "alice"'
"#;
    let scenario = r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages,
           body: '{"model":"claude-opus-4-8"}' }
expect: { reject: 401 }
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
    execute(Drive::OverHttp, Upstream::Mock, config, scenario).await;
}

/// **Cassette — auth runs around a real, replayed call.** Alice authenticates to the
/// gateway, the authz rule allows her, the gateway injects its real key, and a real
/// Anthropic answer is recorded once then replayed forever. No `upstream:` — the cassette
/// IS the upstream.
#[tokio::test]
async fn cassette_authenticated_real_call() {
    let config = r#"
[providers.anthropic]

[users.alice]
tenant       = "acme"
credentials  = { api-key = ["sk-alice"] }

[plugins.apikey]

[[authz.rules]]
provider = "anthropic"
model    = "claude-haiku-4-5-20251001"
cel      = 'identity.id == "alice"'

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
  headers: { tensorzero-api-key: sk-alice, anthropic-version: "2023-06-01", tensorzero-vcr: auth-real-unary }
  body: '{"model":"claude-haiku-4-5-20251001","max_tokens":16,"messages":[{"role":"user","content":"What is the capital of Japan? Answer in one word."}]}'
expect:
  body: Tokyo
"#;
    cassette(config, scenario).await;
}

/// **A cassette HIT does NOT bypass auth.** Same config + the *same* committed cassette,
/// but the caller sends **no credential**: authorization (stage `PRE_EFFECT_POLICY`)
/// rejects with **401** *before* the recorder's replay shortcut (`FULFILL`) is ever
/// reached — so the recording is never served to an anonymous caller. The whole point of
/// "auth shrinks across the lifecycle": a cache/replay can't leak a recorded answer past
/// the gate. Asserted at the decision level (no network).
#[tokio::test]
async fn cassette_hit_does_not_bypass_auth() {
    let config = r#"
[providers.anthropic]

[users.alice]
tenant       = "acme"
credentials  = { api-key = ["sk-alice"] }

[plugins.apikey]

[[authz.rules]]
provider = "anthropic"
model    = "claude-haiku-4-5-20251001"
cel      = 'identity.id == "alice"'

[[credentials]]
provider = "anthropic"
env      = "ANTHROPIC_API_KEY"

[plugins.recorder.backend]
kind = "filesystem"
dir  = "tests/fixtures/cassettes"
"#;
    // Anonymous (no tensorzero-api-key), but the SAME vcr id + body as the recorded
    // cassette → a would-be HIT. Auth rejects first; the recording never escapes.
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { anthropic-version: "2023-06-01", tensorzero-vcr: auth-real-unary }
  body: '{"model":"claude-haiku-4-5-20251001","max_tokens":16,"messages":[{"role":"user","content":"What is the capital of Japan? Answer in one word."}]}'
expect:
  reject: 401
"#;
    decide(config, scenario).await;
}

/// **Security, fail-fast.** An `idp` `shared-secret` backend with an EMPTY `secret` is
/// refused at BUILD — an empty HMAC key verifies *attacker-minted* tokens (anyone can sign
/// with `""`), so the IdP would resolve forged identities. Same guard `delegation`
/// enforces; a misconfigured gateway must never start, never fail at request time.
#[tokio::test]
async fn idp_empty_shared_secret_refuses_to_build() {
    let config = r#"
[providers.anthropic]

[plugins.idp]
claims = '{"id": claims.sub}'

[plugins.idp.backend]
kind   = "shared-secret"
secret = ""
"#;
    refuses_to_build(config, "non-empty"); // pinned to the guard's message
}

/// **Management routes reflect a hot reload.** The server dispatches management traffic
/// through the CURRENT gateway generation per request, so reloading the config changes the
/// management surface live — not just the data plane. Here `apikey` (with its `/keys` mint
/// route) is present, then a reload to a config WITHOUT it makes the route vanish (404).
/// Before the dynamic-dispatch fix, the route was mounted once at boot and stayed stale.
#[tokio::test]
async fn management_routes_reflect_a_hot_reload() {
    let with_apikey = r#"
[providers.anthropic]

[users.admin]
tenant       = "acme"
roles        = ["admin"]
credentials  = { api-key = ["sk-admin"] }

[plugins.apikey]

[[authz.rules]]
resource = "api-key"
cel      = '"admin" in identity.roles'
"#;
    let server = serve_http_reloadable(with_apikey).await;
    let client = reqwest::Client::new();
    let url = format!("{}/api/v1/plugins/apikey/keys", server.base);

    // Generation 1: `apikey` present → admin mints a key → 200.
    let r1 = client
        .post(&url)
        .header("tensorzero-api-key", "sk-admin")
        .header("content-type", "application/json")
        .body(r#"{"user":"alice"}"#)
        .send()
        .await
        .expect("mint request");
    assert_eq!(r1.status().as_u16(), 200, "gen1: admin should be able to mint");

    // Reload to a config WITHOUT `apikey` — its management route must disappear.
    server.reload("[providers.anthropic]\n");
    let r2 = client
        .post(&url)
        .header("tensorzero-api-key", "sk-admin")
        .header("content-type", "application/json")
        .body(r#"{"user":"alice"}"#)
        .send()
        .await
        .expect("mint request after reload");
    assert_eq!(
        r2.status().as_u16(),
        404,
        "after removing the plugin, its management route must be gone — the reload took effect"
    );
}

/// **Management AUTHZ reflects a hot reload — even when ONLY `[authz.rules]` changes.** A
/// reload that changes just the authz rules (not `[users]`/`[plugins.apikey]`) must still
/// re-gate the management routes: `apikey`'s fingerprint includes the authz config, so the
/// plugin rebuilds and its routes pick up the fresh engine. Admin can mint, then a reload
/// that denies all minting makes the SAME request 403.
#[tokio::test]
async fn management_authz_reflects_a_hot_reload() {
    let allow = r#"
[providers.anthropic]

[users.admin]
tenant       = "acme"
roles        = ["admin"]
credentials  = { api-key = ["sk-admin"] }

[plugins.apikey]

[[authz.rules]]
resource = "api-key"
cel      = '"admin" in identity.roles'
"#;
    // Same users + apikey; ONLY the authz rule changes (now denies everyone).
    let deny = r#"
[providers.anthropic]

[users.admin]
tenant       = "acme"
roles        = ["admin"]
credentials  = { api-key = ["sk-admin"] }

[plugins.apikey]

[[authz.rules]]
resource = "api-key"
cel      = 'false'
"#;
    let server = serve_http_reloadable(allow).await;
    let client = reqwest::Client::new();
    let url = format!("{}/api/v1/plugins/apikey/keys", server.base);
    let mint = || {
        client
            .post(&url)
            .header("tensorzero-api-key", "sk-admin")
            .header("content-type", "application/json")
            .body(r#"{"user":"alice"}"#)
            .send()
    };

    assert_eq!(mint().await.expect("mint").status().as_u16(), 200, "gen1: admin may mint");
    server.reload(deny);
    assert_eq!(
        mint().await.expect("mint after reload").status().as_u16(),
        403,
        "an authz-only reload must re-gate the management route (apikey rebuilt with the new engine)"
    );
}
