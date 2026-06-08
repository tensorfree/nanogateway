//! # Chapter 8 — Translation: one canonical call, many wire formats
//!
//! The "universal OpenAI API" (OpenRouter-style): a customer always speaks **OpenAI** Chat
//! Completions, and the gateway translates to the *target* provider's native format and the
//! answer back. The request shapes happen to coincide in this spike (so request-translation
//! is invisible on the wire), but the **response** shapes genuinely differ — Anthropic
//! answers `{content:[{text}]}`, OpenAI `{choices:[{message:{content}}]}` — so the proof is
//! the client receiving an **OpenAI-shaped** answer from an **Anthropic** upstream.
//!
//! The seam: `translate` is a TRUE plugin — the core holds no wire knowledge. Its request
//! middleware parses the inbound body and emits a generic `RewriteRequest { set_body }` (the
//! SAME outbound-rewrite action `credentials` uses for headers), so `serve` just forwards the
//! rewritten request. Its response half rides the generic **response-transform plane** (a
//! `ResponseTransformer` `serve` runs without naming it) to re-serialize the answer into the
//! customer's format. Both pivot through `UnifiedCall`/`UnifiedResponse` — *N parsers + M
//! serializers, no N×M explosion*. With no rule, the call is a byte-faithful passthrough
//! (Chapter 1). Unary first; streaming-translation is a documented TODO.
//!
//! This chapter establishes the converter and the rules that keep it honest:
//!   * **Universal API** — OpenAI in, Anthropic out + the answer back (`universal_…`).
//!   * **Verdict** — cross-provider isn't magically lossless: the target adapter ASSESSES the
//!     call and `translate` emits a `TranslationVerdict` — `proceed` / `proceed-with-degradation`
//!     (audited gaps) / `reject-and-fall-back` (**reject before the upstream dial**). The
//!     divergence is `response_format`, which Anthropic Messages can't express (`verdict_…`).
//!   * **Cassette** — the whole plane over a REAL replayed Anthropic answer (`cassette_…`).
//!
//! The same-provider **roundtrip-lossless** hard rule lives in `tests/wire_roundtrip.rs`.
//! Two more concerns RIDE this Unified intermediate in their own chapters: OpenInference
//! **OTEL export** (Chapter 9) and **fallback** re-dispatch (Chapter 10).

use spike::scenarios::{cassette, execute, Drive, Upstream};

/// **Universal OpenAI API.** The customer POSTs an OpenAI body to the Anthropic mount; the
/// gateway translates the request to Anthropic, the upstream answers in **Anthropic** shape
/// (`content:[{text}]`), and the client gets it back as **OpenAI** (`choices:[{message}]`)
/// — the observable proof that the response was translated, not relayed.
#[tokio::test]
async fn universal_openai_api_translates_the_answer_back_to_openai() {
    let config = r#"
[providers.anthropic]

[plugins.translate]

[[plugins.translate.rules]]
provider = "anthropic"
inbound  = "openai-chat-completions"
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  body: '{"model":"claude-opus-4-8","messages":[{"role":"user","content":"capital of Japan?"}]}'
upstream:
  status: 200
  body: '{"role":"assistant","content":[{"type":"text","text":"Tokyo"}],"usage":{"input_tokens":5,"output_tokens":1}}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  body: '"choices"'   # OpenAI shape — translated from the Anthropic answer (which has none)
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
    // Over a real socket too — the response-transform plane (Anthropic answer → OpenAI shape)
    // runs the same on the HTTP server path, so the client gets `choices` across the wire.
    execute(Drive::OverHttp, Upstream::Mock, config, scenario).await;
}

/// **No rule → byte-faithful passthrough.** Without a `translate` rule, the answer is
/// relayed verbatim (Chapter 1): an Anthropic body stays Anthropic (`content:`/`text:`,
/// never `choices`). Proves translation is opt-in, not always-on.
#[tokio::test]
async fn no_rule_is_a_byte_faithful_passthrough() {
    let config = r#"
[providers.anthropic]

[plugins.translate]
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  body: '{"model":"claude-opus-4-8","messages":[]}'
upstream:
  status: 200
  body: '{"role":"assistant","content":[{"type":"text","text":"Tokyo"}]}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  body: '"text":"Tokyo"'   # the original Anthropic shape, untouched (no `choices`)
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
}

/// **Verdict: `proceed` (exact).** A plain OpenAI→Anthropic call (no `response_format`) is an
/// exact fit — Anthropic expresses everything in it. The `translate` plugin emits a
/// `TranslationVerdict::Proceed` on the open `Extensions` seam (asserted by the SAME generic
/// matcher `usage` uses), and the call forwards normally. Tools round-trip too, so they'd be
/// exact as well.
#[tokio::test]
async fn verdict_is_proceed_for_an_exact_fit() {
    let config = r#"
[providers.anthropic]

[plugins.translate]

[[plugins.translate.rules]]
provider = "anthropic"
inbound  = "openai-chat-completions"
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  body: '{"model":"claude-opus-4-8","messages":[{"role":"user","content":"hi"}]}'
upstream:
  status: 200
  body: '{"role":"assistant","content":[{"type":"text","text":"hello"}],"usage":{"input_tokens":2,"output_tokens":1}}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  extension:
    kind: "translate.verdict/v1"
    value: { verdict: "proceed" }
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
}

/// **Verdict: `proceed-with-degradation` (lossy, with reasons).** The customer asks OpenAI for
/// a `json-object` response_format; Anthropic Messages has no such field, but the intent can be
/// emulated by prompting — a SOFT gap. The call STILL forwards (degraded, not blocked), and the
/// verdict carries the gap (feature / source / target / severity) so the loss is *audited, not
/// silent*. The adapter owns the capability knowledge (`AnthropicMessages::assess`).
#[tokio::test]
async fn verdict_is_degradation_when_a_field_is_only_emulable() {
    let config = r#"
[providers.anthropic]

[plugins.translate]

[[plugins.translate.rules]]
provider = "anthropic"
inbound  = "openai-chat-completions"
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  body: '{"model":"claude-opus-4-8","messages":[{"role":"user","content":"hi"}],"response_format":{"type":"json-object"}}'
upstream:
  status: 200
  body: '{"role":"assistant","content":[{"type":"text","text":"{}"}],"usage":{"input_tokens":2,"output_tokens":1}}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  extension:
    kind: "translate.verdict/v1"
    value:
      verdict: "proceed-with-degradation"
      gaps:
        - feature: "response_format=json-object"
          source: "openai-chat-completions"
          target: "anthropic-messages"
          severity: "soft"
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
}

/// **Verdict: `reject-and-fall-back` (unsupported → reject BEFORE the upstream).** The customer
/// asks OpenAI for a strict `json-schema` answer; Anthropic Messages can't enforce a schema — a
/// HARD gap. So `translate` rejects the call with a `422` **before any upstream dial** (block is
/// pre-dispatch), rather than silently dropping the constraint and calling anyway. The verdict
/// records the reason; the observable proof is the `422` with NO `forward`.
#[tokio::test]
async fn verdict_is_reject_when_a_field_is_unsupported() {
    let config = r#"
[providers.anthropic]

[plugins.translate]

[[plugins.translate.rules]]
provider = "anthropic"
inbound  = "openai-chat-completions"
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  body: '{"model":"claude-opus-4-8","messages":[{"role":"user","content":"hi"}],"response_format":{"type":"json-schema","name":"r","schema":{"type":"object"}}}'
expect:
  reject: 422
  extension:
    kind: "translate.verdict/v1"
    value: { verdict: "reject-and-fall-back" }
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
}

/// **Cassette — translation over a REAL, replayed Anthropic answer.** The chapter's real-provider
/// stage (every chapter has one): the customer speaks **OpenAI**, `translate` rewrites the request
/// to Anthropic and dials the **real** Anthropic API (recorded once under
/// `tests/fixtures/cassettes/`, replayed forever — no `upstream:`, the cassette IS the upstream).
/// On the HIT, the **real** Anthropic answer is replayed and the `translate` response transformer
/// converts it back to **OpenAI** — so the client gets `choices` from a genuine Anthropic response.
/// Proves the whole translation plane (request rewrite + response transform) runs end-to-end on a
/// real recording, not just a hand-written mock body.
#[tokio::test]
async fn cassette_translation_over_a_real_anthropic_answer() {
    let config = r#"
[providers.anthropic]

[plugins.translate]

[[plugins.translate.rules]]
provider = "anthropic"
inbound  = "openai-chat-completions"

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
  headers: { tensorzero-vcr: translate-real-unary, anthropic-version: "2023-06-01" }
  body: '{"model":"claude-haiku-4-5-20251001","max_tokens":16,"messages":[{"role":"user","content":"What is the capital of Japan? Answer in one word."}]}'
expect:
  body: '"choices"'   # OpenAI shape — translated back from the REAL Anthropic answer
"#;
    cassette(config, scenario).await;
}
