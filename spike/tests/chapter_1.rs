//! # Chapter 1 — Passthrough
//!
//! A test is what a CUSTOMER writes: a **config** (the TOML you'd ship) + a **scenario**
//! (a request + expectation), both inline. It RUNS the real gateway — `decide` (the
//! decision, no network) or `execute(Drive × Upstream)` (executed; mock or real HTTP).
//!
//! Two disciplines this file demonstrates, both load-bearing for a gateway:
//!   * **Positive AND negative, by status code.** Every guarantee gets a happy-path test
//!     AND its behavioral negative asserting the *specific* outcome — `reject: 404` for an
//!     unknown provider, a forward for a valid call. "It rejects the wrong thing" matters
//!     as much as "it forwards the right thing." (That the *assertions themselves* have
//!     teeth — the matchers catch a wrong value — is proven once in the harness's own
//!     tests, `src/scenarios`, not re-litigated per chapter.)
//!   * **Real LLM, then frozen.** You can run a call against the actual provider; then
//!     record it once and replay it deterministically forever (the recorder plugin).
//!
//! A passthrough gateway's job is to route + relay, NOT to produce answers — so no test
//! asserts an answer is "correct"; upstream bodies are markers we check are relayed intact.

use spike::scenarios::{
    assert_serve_does_not_forward, cassette, decide, dev_env, execute, serve_http, Drive, Upstream,
};

// ── The happy path: front your provider, pass the call through ───────────────────

/// THE canonical passthrough: the caller brings their own provider key; the gateway
/// resolves the upstream from the path and relays the request — key and all — verbatim.
/// Asserted over the REAL transport (LocalHttp): the localhost upstream records that it
/// RECEIVED the caller's `x-api-key`, proving the relay forwarded it untouched. (No
/// credentials plugin yet — that's Chapter 4; here the caller's own key passes through.)
#[tokio::test]
async fn passthrough_forwards_the_call_and_the_callers_key() {
    let config = "[providers.anthropic]\n";
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { x-api-key: sk-the-callers-own-key }
  body: '{"model":"claude-haiku-4-5","messages":[{"role":"user","content":"hi"}]}'
upstream: { body: "UPSTREAM-MARKER" }
expect:
  forward:
    host: api.anthropic.com
    path: /v1/messages
    received_headers: { x-api-key: sk-the-callers-own-key }   # the caller's key reached the upstream
  body: "UPSTREAM-MARKER"                                       # …and the answer came back intact
"#;
    execute(Drive::InProcess, Upstream::LocalHttp, config, scenario).await;
    execute(Drive::OverHttp, Upstream::LocalHttp, config, scenario).await;
}

// ── Table stakes #1: an unknown provider is the gateway's only 404 ───────────────

/// The one error the gateway ITSELF makes: an unknown PROVIDER → 404, dialing nothing.
/// (An unknown *path* under a KNOWN provider still forwards — that's the provider's 404,
/// not ours; see `unmodeled_subpath_still_forwards`.)
#[tokio::test]
async fn unknown_provider_is_the_only_gateway_404() {
    let config = "[providers.anthropic]\n";
    let scenario = r#"
request: { method: POST, path: /v1/proxy/nope/v1/messages }
expect: { reject: 404 }
"#;
    decide(config, scenario).await;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
}

// ── Catch-all proxy mode: the 404 is OPT-OUT, not mandatory ───────────────────────────

/// Opt-in `catch_all` with **no providers at all** = a pure reverse proxy: ANY path is forwarded
/// verbatim to the configured host (full path, byte-for-byte) instead of 404'd. It is a raw
/// forward — NO plugin chain runs on the catch-all path. No provider config is needed.
/// (LocalHttp/cassette don't apply — the synthetic catch-all host isn't a re-hostable provider.)
#[tokio::test]
async fn catch_all_forwards_any_path_without_providers() {
    // NO [providers.*] — a standalone reverse proxy. The ungoverned passthrough needs explicit ack.
    let config = "catch_all = \"catchall.local\"\nallow_ungoverned_catch_all = true\n";
    let scenario = r#"
request: { method: POST, path: /anything/at/all }
expect:
  forward: { host: catchall.local, path: /anything/at/all }   # any path, verbatim — no provider config
"#;
    decide(config, scenario).await;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
    execute(Drive::OverHttp, Upstream::Mock, config, scenario).await;
}

/// `catch_all` is ONLY the unmatched-route fallback — a KNOWN provider is unaffected: it keeps its
/// real host AND its full governed chain. Catch-all proxy never overrides a provider the gateway fronts.
#[tokio::test]
async fn catch_all_does_not_affect_known_providers() {
    let config = r#"
catch_all = "catchall.local"
allow_ungoverned_catch_all = true

[providers.anthropic]
"#;
    let scenario = r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages, body: '{"model":"claude-haiku-4-5","messages":[]}' }
expect: { forward: { host: api.anthropic.com, path: /v1/messages } }
"#;
    decide(config, scenario).await;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
}

/// **An ungoverned `catch_all` without the explicit acknowledgement FAILS the build (R13).** A raw
/// open proxy must never start by accident — `catch_all` set but `allow_ungoverned_catch_all`
/// unset is a hard build error, not a silent passthrough.
#[tokio::test]
async fn catch_all_without_acknowledgement_refuses_to_build() {
    let config = "catch_all = \"catchall.local\"\n"; // no allow_ungoverned_catch_all
    let cfg: spike::config::manager::ConfigSnapshot = toml::from_str(config).expect("parses");
    let built = spike::gateway::Gateway::from_config(&cfg);
    assert!(
        built.is_err(),
        "an ungoverned catch_all without `allow_ungoverned_catch_all = true` must fail the build"
    );
}

// ── Table stakes #2: extract the model from the body (a read, not a translation) ──

/// The gateway reads the requested `model` out of the body — a cheap field read the LLM
/// wire formats share, surfaced on the decision so downstream chapters (auth, routing,
/// pricing) can act on it. The relay still forwards the body byte-for-byte.
#[tokio::test]
async fn extracts_the_model_from_the_body() {
    let config = "[providers.anthropic]\n";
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

// ── Fidelity: method, query, and subtree all relayed verbatim ────────────────────

/// The relay forwards method + path + the QUERY STRING verbatim — dropping `?…` is
/// silent data loss (e.g. Azure's `api-version`). Pinned over the real transport.
#[tokio::test]
async fn relays_method_and_query_verbatim() {
    let config = "[providers.anthropic]\n";
    let scenario = r#"
request:
  method: GET
  path: /v1/proxy/anthropic/v1/models
  query: "api-version=2024-01-01&limit=5"
upstream: { body: "ok" }
expect:
  forward:
    host: api.anthropic.com
    path: /v1/models
    method: GET
    query: "api-version=2024-01-01&limit=5"
  body: ok
"#;
    execute(Drive::InProcess, Upstream::LocalHttp, config, scenario).await;
    execute(Drive::OverHttp, Upstream::LocalHttp, config, scenario).await;
}

/// Subtree ownership: a provider owns its whole `/v1/proxy/<name>/**` subtree, so an
/// unmodeled sub-path still forwards — the gateway never validates a path.
#[tokio::test]
async fn unmodeled_subpath_still_forwards() {
    let config = "[providers.anthropic]\n";
    let scenario = r#"
request: { method: POST, path: /v1/proxy/anthropic/v1/messages/batches/abc }
expect:
  forward: { host: api.anthropic.com, path: /v1/messages/batches/abc }
"#;
    decide(config, scenario).await;
    execute(Drive::OverHttp, Upstream::Mock, config, scenario).await;
}

// ── Testing LLM-dependent flows: real call, then frozen replay ───────────────────
// Most teams reinvent this (we did, with our own proxy). The gateway makes it a
// first-class capability: run against the real provider, then RECORD once and REPLAY
// deterministically — same binary you ship, no separate harness.

/// **Real LLM** (`#[ignore]`): the caller's own key, a real call to Anthropic, the live
/// answer relayed back. The truth — slow + key-gated, so it's a smoke test, not CI bulk.
/// Run with `cargo test --test chapter_1 -- --ignored`; skips cleanly with no key.
#[tokio::test]
#[ignore = "hits the real Anthropic API; run with --ignored (needs ANTHROPIC_API_KEY in ~/Development/.env)"]
async fn passthrough_against_real_anthropic() {
    let env = dev_env();
    let Some(key) = env.get("ANTHROPIC_API_KEY") else {
        eprintln!("skipping live test: no ANTHROPIC_API_KEY in ~/Development/.env");
        return;
    };
    let config = "[providers.anthropic]\n";
    let scenario = format!(
        r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: {{ x-api-key: "{key}", anthropic-version: "2023-06-01" }}
  body: '{{"model":"claude-haiku-4-5-20251001","max_tokens":16,"messages":[{{"role":"user","content":"What is the capital of Japan? Answer in one word."}}]}}'
expect:
  body: Tokyo
"#
    );
    execute(Drive::InProcess, Upstream::Live, config, &scenario).await;
}

/// **Record-once / replay-forever — ONE call.** `cassette` replays the recording if it's
/// there, records the real call if it isn't — the scenario names **no `upstream:`** (the
/// cassette *is* the upstream). Here the committed fixture (a real Anthropic answer under
/// `tests/fixtures/cassettes/`, keyed `hash(method + path + query + body)`) is present, so
/// this is a HIT: replayed with **no key, no network, no dial** — the hermetic CI path,
/// giving the real model's "Tokyo" back. Delete the fixture and the same call records it
/// afresh from the real provider (a dev action, needs `ANTHROPIC_API_KEY`).
#[tokio::test]
async fn cassette_replays_or_records_the_real_call() {
    let config = r#"
[providers.anthropic]

[plugins.recorder.backend]
kind = "filesystem"
dir = "tests/fixtures/cassettes"
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { tensorzero-vcr: capital-of-japan }
  body: '{"model":"claude-haiku-4-5-20251001","max_tokens":16,"messages":[{"role":"user","content":"What is the capital of Japan? Answer in one word."}]}'
expect:
  body: Tokyo
  headers: { content-type: application/json }
"#;
    // Replay the committed cassette on ALL fronts — a HIT never dials, so every cell is
    // hermetic: in-process and over a real socket (through the Mock forwarder it skips),
    // and `cassette` itself (the real `HttpForwarder`, which a HIT also skips — and which
    // would record the real provider were the fixture absent).
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
    execute(Drive::OverHttp, Upstream::Mock, config, scenario).await;
    cassette(config, scenario).await;
}

/// **The cassette as a CUSTOMER feature — a whole run, driven like a client.** Not just
/// *our* test tool: a customer boots the gateway with a cassette backend and replays a
/// recorded suite in CI — deterministically, with no key and no network. This boots the
/// REAL server and, like a client, loops a sequence of distinct calls ("What is 1+i?")
/// over real HTTP; each replays its own committed cassette (`math-run-{i}`) and returns the
/// real model's answer (`1+i`). Record once (the first run dials Anthropic with the
/// gateway's injected key); replay forever after. This is the "RUNS" story — a recorded
/// multi-call sequence — made concrete.
#[tokio::test]
async fn cassettes_replay_a_run_the_way_a_customer_drives_it() {
    let config = r#"
[providers.anthropic]

[[credentials]]
provider = "anthropic"
env      = "ANTHROPIC_API_KEY"

[plugins.recorder.backend]
kind = "filesystem"
dir  = "tests/fixtures/cassettes"
"#;
    let base = serve_http(config).await;
    let client = reqwest::Client::new();
    for i in 1..=3 {
        let body = format!(
            r#"{{"model":"claude-haiku-4-5-20251001","max_tokens":16,"messages":[{{"role":"user","content":"What is 1+{i}? Reply with only the number."}}]}}"#
        );
        let resp = client
            .post(format!("{base}/v1/proxy/anthropic/v1/messages"))
            .header("tensorzero-vcr", format!("math-run-{i}"))
            .header("anthropic-version", "2023-06-01")
            .body(body)
            .send()
            .await
            .expect("request to the gateway");
        let text = resp.text().await.expect("response body");
        let expected = (1 + i).to_string();
        assert!(
            text.contains(&expected),
            "run {i}: expected the replayed answer to contain {expected:?}, got: {text}"
        );
    }
}

/// **A cassette HIT skips the effect — no phantom `Forward`.** The committed cassette is
/// replayed via the recorder's `FetchRecording` terminal; the pipeline must SKIP Effect so
/// `relay` never emits a `Forward` that doesn't execute (which would make the decision/audit
/// trace lie). Asserts the executed trace has no `Forward` and the upstream wasn't dialed.
#[tokio::test]
async fn a_cassette_hit_does_not_fall_through_to_forward() {
    let config = r#"
[providers.anthropic]

[plugins.recorder.backend]
kind = "filesystem"
dir = "tests/fixtures/cassettes"
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  headers: { tensorzero-vcr: capital-of-japan }
  body: '{"model":"claude-haiku-4-5-20251001","max_tokens":16,"messages":[{"role":"user","content":"What is the capital of Japan? Answer in one word."}]}'
"#;
    assert_serve_does_not_forward(config, scenario).await;
}

// Hot reload (live re-host + plugin-granular rebuild) is inherently multi-state
// (build → reload → observe), so it's a Rust unit test, not a single-request scenario:
// see `gateway::tests` — `reload_rebuilds_only_what_changed`, `reload_moves_the_upstream`.
