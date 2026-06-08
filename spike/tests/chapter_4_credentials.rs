//! # Chapter 4 — Credentials: the gateway holds the upstream key
//!
//! Chapter 2 decided *who* the caller is and *whether* they may use a target. Chapter
//! 4 is the next, separate concern: the caller authenticates **to the
//! gateway** (their gateway key), and the gateway swaps in **its own upstream
//! provider key** before forwarding — so the caller never sees, and never sends, the
//! real provider credential.
//!
//! No auth here — that already happened. This is purely *which upstream key, and how
//! to attach it*: a scope-able `[[credentials]]` rule resolves the secret (from an env
//! var), and the **provider's key schema** says where it goes (`x-api-key` for
//! Anthropic, `Authorization: Bearer` for OpenAI). The credentials plugin injects it
//! and strips the caller's inbound credential.
//!
//! The deep tests are Tier-1 (`src/credentials/`, off-gateway, with a fixed env). Here
//! we prove it end-to-end: a real `HttpForwarder` dials a real localhost upstream,
//! which records the headers it RECEIVED — so we assert the gateway's key arrived and
//! the caller's did not. Secrets come from a `Fixed` env (no process-env, non-flaky).

use spike::scenarios::{
    cassette, decide_with_env, dev_env, execute_with_env, fixed_env, Drive, Upstream,
};

/// The caller authenticates with their gateway key (`tensorzero-api-key: sk-alice`); the
/// gateway forwards to Anthropic with **its own** key (`ANTH_KEY` env → `sk-gateway`)
/// in `x-api-key`, and the caller's `sk-alice` is gone. Proven over a real socket.
#[tokio::test]
async fn gateway_injects_its_own_upstream_key_anthropic() {
    let config = r#"
[providers.anthropic]

[users.alice]
tenant      = "acme"
credentials = { api-key = ["sk-alice"] }

[plugins.apikey]                       # authenticate the caller to the gateway

[[credentials]]                        # the gateway's own Anthropic key
provider = "anthropic"
env      = "ANTH_KEY"
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { tensorzero-api-key: sk-alice }
  body: '{"model":"claude-opus-4-8","messages":[]}'
expect:
  forward:
    host: api.anthropic.com
    path: /v1/messages
    received_headers: { x-api-key: "…eway" }   # the GATEWAY's key reached Anthropic
"#;
    execute_with_env(Drive::InProcess, Upstream::LocalHttp, config, scenario, fixed_env(&[("ANTH_KEY", "sk-gateway")])).await;
    execute_with_env(Drive::OverHttp, Upstream::LocalHttp, config, scenario, fixed_env(&[("ANTH_KEY", "sk-gateway")])).await;
}

/// The provider's **key schema** drives the wire format: OpenAI gets the key as
/// `Authorization: Bearer <key>`, not `x-api-key`. Same plugin, provider-declared schema.
#[tokio::test]
async fn injection_uses_the_provider_key_schema_openai() {
    let config = r#"
[providers.openai]

[users.alice]
tenant      = "acme"
credentials = { api-key = ["sk-alice"] }

[plugins.apikey]

[[credentials]]
provider = "openai"
env      = "OAI_KEY"
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/openai/v1/chat/completions
  headers: { tensorzero-api-key: sk-alice }
  body: '{"model":"gpt-5.5","messages":[]}'
expect:
  forward:
    host: api.openai.com
    path: /v1/chat/completions
    received_headers: { authorization: "Bearer …-oai" }   # Bearer schema
"#;
    execute_with_env(Drive::InProcess, Upstream::LocalHttp, config, scenario, fixed_env(&[("OAI_KEY", "sk-gateway-oai")])).await;
}

/// The caller's inbound gateway credential is **stripped** — it must never leak to the
/// upstream. The caller sends `authorization: Bearer caller-secret`; Anthropic receives
/// the gateway's `x-api-key` and **no** `authorization` header.
#[tokio::test]
async fn callers_inbound_credential_is_stripped() {
    let config = r#"
[providers.anthropic]

[users.alice]
tenant      = "acme"
credentials = { api-key = ["sk-alice"] }

[plugins.apikey]

[[credentials]]
provider = "anthropic"
env      = "ANTH_KEY"
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { tensorzero-api-key: sk-alice, authorization: "Bearer caller-secret" }
  body: '{"model":"claude-opus-4-8","messages":[]}'
expect:
  forward:
    host: api.anthropic.com
    path: /v1/messages
    received_headers: { x-api-key: "…eway" }
    absent_headers: [authorization]               # the caller's Bearer never leaked
"#;
    execute_with_env(Drive::InProcess, Upstream::LocalHttp, config, scenario, fixed_env(&[("ANTH_KEY", "sk-gateway")])).await;
}

/// A scope-able key: `acme` brings its own (BYOK), everyone else gets the gateway key.
/// The CEL rule selects which secret, keyed on the resolved identity's tenant.
#[tokio::test]
async fn credential_is_scoped_by_tenant() {
    let config = r#"
[providers.anthropic]

[users.al]
tenant      = "acme"
credentials = { api-key = ["sk-al"] }

[users.bo]
tenant      = "globex"
credentials = { api-key = ["sk-bo"] }

[plugins.apikey]

[[credentials]]                        # acme's own key (BYOK) — first match wins
provider = "anthropic"
cel      = 'identity.tenant == "acme"'
env      = "ACME_KEY"

[[credentials]]                        # the gateway default for everyone else
provider = "anthropic"
env      = "GW_KEY"
"#;
    let env = fixed_env(&[("ACME_KEY", "sk-acme-byok"), ("GW_KEY", "sk-gw-default")]);

    // acme tenant → its own key (BYOK).
    let acme = r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages, headers: { tensorzero-api-key: sk-al },
           body: '{"model":"claude-opus-4-8"}' }
expect:
  forward: { host: api.anthropic.com, path: /v1/messages, received_headers: { x-api-key: "…byok" } }
"#;
    execute_with_env(Drive::InProcess, Upstream::LocalHttp, config, acme, env.clone()).await;

    // other tenant → the gateway default.
    let other = r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages, headers: { tensorzero-api-key: sk-bo },
           body: '{"model":"claude-opus-4-8"}' }
expect:
  forward: { host: api.anthropic.com, path: /v1/messages, received_headers: { x-api-key: "…ault" } }
"#;
    execute_with_env(Drive::InProcess, Upstream::LocalHttp, config, other, env).await;
}

/// **Per-environment keys (dev / prod), by the same CEL the data plane uses.** A `prod`
/// workspace member gets the PROD key; a `dev` member the DEV key — one `[[credentials]]`
/// rule each, keyed on workspace membership. The right key is proven with **no plaintext**:
/// the wire view asserts it by **hint** (`…prod` / `…-dev`). This is the BYOK / per-env
/// story — and exactly the seam the future gateway key-management would mint into (a key
/// minted per environment, scoped here, attributed at both gateway and provider).
#[tokio::test]
async fn credential_scoped_per_environment_dev_and_prod() {
    let config = r#"
[providers.anthropic]

[users.alice]
tenant      = "acme"
workspaces  = ["prod"]
credentials = { api-key = ["sk-alice"] }

[users.bob]
tenant      = "acme"
workspaces  = ["dev"]
credentials = { api-key = ["sk-bob"] }

[plugins.apikey]

[[credentials]]                        # prod members → the prod key
provider = "anthropic"
cel      = '"prod" in identity.memberships'
env      = "PROD_ANTHROPIC_KEY"

[[credentials]]                        # dev members → the dev key
provider = "anthropic"
cel      = '"dev" in identity.memberships'
env      = "DEV_ANTHROPIC_KEY"
"#;
    let env = fixed_env(&[("PROD_ANTHROPIC_KEY", "sk-live-prod"), ("DEV_ANTHROPIC_KEY", "sk-test-dev")]);

    // alice (prod workspace) → the PROD key reached Anthropic (hint `…prod`).
    let prod = r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages, headers: { tensorzero-api-key: sk-alice },
           body: '{"model":"claude-opus-4-8"}' }
expect:
  forward: { host: api.anthropic.com, path: /v1/messages, received_headers: { x-api-key: "…prod" } }
"#;
    execute_with_env(Drive::InProcess, Upstream::LocalHttp, config, prod, env.clone()).await;

    // bob (dev workspace) → the DEV key (hint `…-dev`). Same rules, different environment.
    let dev = r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages, headers: { tensorzero-api-key: sk-bob },
           body: '{"model":"claude-opus-4-8"}' }
expect:
  forward: { host: api.anthropic.com, path: /v1/messages, received_headers: { x-api-key: "…-dev" } }
"#;
    execute_with_env(Drive::InProcess, Upstream::LocalHttp, config, dev, env).await;
}

// ── The DECISION, not just the wire: assert the credential ACTION, redacted ──────
// The `received_headers` tests above prove what hit the socket. These assert the
// decision-level *action* the credentials plugin produced — which credential, why it
// matched — with the secret VALUE redacted (it never appears in the trace/audit).

/// `decide`-level: the chain produces a credential `RewriteRequest` that sets
/// `x-api-key` from the `ACME_KEY` credential (matched because the caller is in tenant
/// `acme`), strips the caller's inbound credential, and the secret VALUE is redacted.
/// The audit-safe `source` carries WHICH env var, WHY (the matched scope), AND a
/// **fingerprint** of the resolved value (`…cret`) — so you can confirm the *right* key
/// was injected with the plaintext never appearing. We pin the fingerprint here (the
/// "is it the right key?" answer); the scope rides the same string.
#[tokio::test]
async fn decide_shows_the_redacted_credential_action() {
    let config = r#"
[providers.anthropic]

[users.alice]
tenant      = "acme"
credentials = { api-key = ["sk-alice"] }

[plugins.apikey]

[[credentials]]                        # scoped: acme's key (the WHY is visible)
provider = "anthropic"
cel      = 'identity.tenant == "acme"'
env      = "ACME_KEY"
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { tensorzero-api-key: sk-alice, authorization: "Bearer caller-secret" }
  body: '{"model":"claude-opus-4-8","messages":[]}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  actions:
    - resolve: { provider: anthropic, model: claude-opus-4-8 }
    - enrich:  { id: alice, tenant: acme }
    # the injected value shows the audit-safe HINT `…cret` (last-4 of the resolved
    # ACME_KEY) — confirming WHICH key was injected, distinguishable per user, with the
    # plaintext never appearing — and `source` names WHY it matched (the scope).
    - injects: { header: x-api-key, value: "…cret", source: 'tenant == "acme"' }
    - forward: { host: api.anthropic.com, path: /v1/messages }
"#;
    decide_with_env(config, scenario, fixed_env(&[("ACME_KEY", "sk-super-secret")])).await;
}

/// Belt-and-suspenders security: serialize the WHOLE decision trace and prove the
/// secret value is **absent**, while the audit-safe reference (env var) and the value's
/// **hint** (`…cret`, last-4) ARE present. A secret in `Decision::steps` would land in
/// audit — the hint distinguishes *which* key without being the key.
#[tokio::test]
async fn the_secret_never_appears_in_the_decision_trace() {
    use spike::config::manager::ConfigSnapshot;
    use spike::credentials::EnvSource;
    use spike::domain::names::RoutePath;
    use spike::domain::request::{Body, Headers, Method, Request};
    use spike::gateway::Gateway;

    let cfg: ConfigSnapshot = toml::from_str(
        r#"
[providers.anthropic]

[users.alice]
tenant      = "acme"
credentials = { api-key = ["sk-alice"] }

[plugins.apikey]

[[credentials]]
provider = "anthropic"
cel      = 'identity.tenant == "acme"'
env      = "ANTH_KEY"
"#,
    )
    .unwrap();
    let env = EnvSource::Fixed([("ANTH_KEY".to_string(), "sk-super-secret".to_string())].into());
    let gw = Gateway::from_config_with_env(&cfg, env).unwrap();

    let mut headers = Headers::default();
    headers.set("tensorzero-api-key", "sk-alice");
    let req = Request {
        method: Method::Post,
        path: RoutePath::new("/v1/proxy/anthropic/v1/messages"),
        query: None,
        headers,
        body: Body::text(r#"{"model":"claude-opus-4-8","messages":[]}"#),
    };

    let decision = gw.evaluate(req).await;
    let trace = serde_json::to_string(&decision.steps).expect("serialize steps");

    assert!(!trace.contains("sk-super-secret"), "SECRET LEAKED into the decision trace: {trace}");
    assert!(trace.contains("…cret"), "the injected value should appear as its hint (last-4)");
    assert!(trace.contains("ANTH_KEY"), "the credential reference (env var) should be audit-visible");
}

// ── Live check — inject the REAL key from ~/Development/.env, hit real Anthropic ──
// The hermetic tests above prove the mechanics with fake keys + a localhost mock.
// This one proves the WHOLE thing against the real provider: the gateway pulls the
// real `ANTHROPIC_API_KEY` from your `~/Development/.env`, injects it, and Anthropic
// accepts it. `#[ignore]` so CI stays hermetic — run it locally with:
//   cargo test --test chapter_4_credentials -- --ignored
// It skips cleanly if the key isn't present.

/// Real end-to-end: caller sends NO provider key; the gateway injects its own
/// (the real `ANTHROPIC_API_KEY` from `~/Development/.env`) and the live call
/// succeeds. The Chapter-4 analog of Chapter 1's real-LLM probe.
#[tokio::test]
#[ignore = "hits the real Anthropic API; run with --ignored (needs ANTHROPIC_API_KEY in ~/Development/.env)"]
async fn live_credential_injection_against_anthropic() {
    let env = dev_env();
    if env.get("ANTHROPIC_API_KEY").is_none() {
        eprintln!("skipping live test: no ANTHROPIC_API_KEY in ~/Development/.env");
        return;
    }
    let config = r#"
[providers.anthropic]

# No auth needed for this check — it isolates credential injection. The caller sends
# no provider key; the gateway injects its own real key from the environment.
[[credentials]]
provider = "anthropic"
env      = "ANTHROPIC_API_KEY"
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { anthropic-version: "2023-06-01" }
  body: '{"model":"claude-haiku-4-5-20251001","max_tokens":16,"messages":[{"role":"user","content":"What is the capital of Japan? Answer in one word."}]}'
expect:
  body: Tokyo     # a real 200 with "Tokyo" proves the injected key was accepted
"#;
    // The grid's `Live` upstream: real HttpForwarder → real Anthropic, with the real
    // key from `~/Development/.env`. Asserts the response (the live success IS the proof).
    execute_with_env(Drive::InProcess, Upstream::Live, config, scenario, env).await;
}

/// **Cassette — credential injection, recorded then replayed.** The `#[ignore]` live test
/// above proves injection against real Anthropic every run; this records that real call
/// once and replays it hermetically forever (committed fixture). No `upstream:` — the
/// cassette IS the upstream; the gateway injects its real key (`[[credentials]] env =
/// "ANTHROPIC_API_KEY"`) to record, then replays with no key, no network. The whole
/// pre-effect chain (resolve → inject) still runs on the HIT.
#[tokio::test]
async fn cassette_credential_injection_real() {
    let config = r#"
[providers.anthropic]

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
  headers: { tensorzero-vcr: creds-real-unary, anthropic-version: "2023-06-01" }
  body: '{"model":"claude-haiku-4-5-20251001","max_tokens":16,"messages":[{"role":"user","content":"What is the capital of Japan? Answer in one word."}]}'
expect:
  body: Tokyo     # a real 200 with "Tokyo" — replayed from the cassette, no key, no network
"#;
    cassette(config, scenario).await;
}

/// **Cassette — credential injection on a *streamed* answer.** Same injection, the streaming
/// wire shape: the gateway injects its real key, records a real Anthropic SSE answer
/// chunk-for-chunk, then replays it. Proves the pre-effect inject chain runs identically for a
/// streamed call (injection is body-shape agnostic — the key rides headers). Fixture recorded
/// locally on first MISS, then committed.
#[tokio::test]
async fn cassette_credential_injection_real_streamed() {
    let config = r#"
[providers.anthropic]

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
  headers: { tensorzero-vcr: creds-real-stream, anthropic-version: "2023-06-01" }
  body: '{"model":"claude-haiku-4-5-20251001","max_tokens":16,"stream":true,"messages":[{"role":"user","content":"What is the capital of Japan? Answer in one word."}]}'
expect:
  body: Tokyo
"#;
    cassette(config, scenario).await;
}
