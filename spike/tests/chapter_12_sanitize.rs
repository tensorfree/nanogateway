//! # Chapter 12 — Sanitize: rewrite the answer before the client sees it
//!
//! `usage`/`recorder` are POST-EFFECT — they observe the delivered answer. Sanitize must CHANGE
//! what's delivered, so it rides the response-TRANSFORM plane (the same seam translation uses):
//! `serve` buffers the answer, runs the transform, then delivers the rewritten bytes. The first
//! cut is a deterministic PII redactor (emails → `[REDACTED_EMAIL]`); an LLM sanitizer would later
//! run as a managed dispatch through the gateway.
//!
//! THREE views of one answer (R2): the CLIENT gets the fully-transformed answer (every transformer,
//! e.g. translate then redact); the post-effect plane observes the SAFE view — only the redacting,
//! format-PRESERVING transformers folded over the raw provider bytes, so PII never reaches
//! usage/otel/audit while the provider wire-format stays parseable; and the untouched RAW is used
//! only when nothing transformed. (Redaction reaches export even when a format-changing transform is
//! also in the chain — see `redaction_survives_a_format_changing_transform_in_the_same_chain`.)

use spike::scenarios::{execute, Drive, Upstream};

/// **Emails are redacted before delivery, and the redaction is traced.** The upstream answer
/// contains an email; the client receives `[REDACTED_EMAIL]` in its place, and a
/// `sanitize.trace/v1` records the policy + how many redactions were made (asserted the same
/// generic way as any plugin value).
#[tokio::test]
async fn pii_is_redacted_from_the_answer_before_delivery() {
    let config = r#"
[providers.openai]

[plugins.sanitize]
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/openai/v1/chat/completions
  body: '{"model":"gpt-5","messages":[{"role":"user","content":"who is alice?"}]}'
upstream:
  status: 200
  body: '{"choices":[{"message":{"content":"Alice is reachable at alice@example.com"}}]}'
expect:
  forward: { host: api.openai.com, path: /v1/chat/completions }
  body: '[REDACTED_EMAIL]'                 # the client got the redacted answer, not the email
  extension:
    kind: "sanitize.trace/v1"
    value:
      policy: "pii-redaction"
      redactions: 1
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
}

/// **Every email in the answer is redacted, and the count is honest.** Two addresses → two
/// `[REDACTED_EMAIL]` and `redactions: 2`. Proves the redactor isn't a first-match stub. Run
/// in-process AND over a real socket — the response-transform plane rewrites bytes the same on the
/// HTTP server path.
#[tokio::test]
async fn every_email_is_redacted_and_counted() {
    let config = r#"
[providers.openai]

[plugins.sanitize]
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/openai/v1/chat/completions
  body: '{"model":"gpt-5","messages":[{"role":"user","content":"contacts?"}]}'
upstream:
  status: 200
  body: '{"choices":[{"message":{"content":"reach alice@example.com or bob@acme.io"}}]}'
expect:
  forward: { host: api.openai.com, path: /v1/chat/completions }
  body: '[REDACTED_EMAIL]'
  extension:
    kind: "sanitize.trace/v1"
    value:
      policy: "pii-redaction"
      redactions: 2
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
    execute(Drive::OverHttp, Upstream::Mock, config, scenario).await;
}

/// **PII is redacted from a STREAMED answer too.** sanitize rides the response-transform plane,
/// which BUFFERS the answer before rewriting — so a streamed SSE body with an email is redacted
/// exactly like a unary one (the client never sees the address). Proves the transform is wire-shape
/// agnostic.
#[tokio::test]
async fn pii_is_redacted_from_a_streamed_answer() {
    let config = r#"
[providers.openai]

[plugins.sanitize]
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/openai/v1/chat/completions
  body: '{"model":"gpt-5","stream":true,"messages":[{"role":"user","content":"who is alice?"}]}'
upstream:
  status: 200
  headers: { content-type: text/event-stream }
  body: |
    data: {"choices":[{"delta":{"content":"Alice is at alice@example.com"}}]}

    data: [DONE]
expect:
  forward: { host: api.openai.com, path: /v1/chat/completions }
  body: '[REDACTED_EMAIL]'
  extension:
    kind: "sanitize.trace/v1"
    value:
      policy: "pii-redaction"
      redactions: 1
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
}

/// **Redaction survives a format-CHANGING transform in the same chain (R2 — the safe view).**
/// `translate` (format-changing: post-effect must keep the provider format for the usage/unified
/// parsers) AND `sanitize` (redacting: format-preserving) both run. The CLIENT gets the answer
/// translated to OpenAI shape AND with the email redacted. Critically, the post-effect plane now
/// observes the SAFE view (sanitize folded over the raw provider answer) — not the raw bytes it used
/// to fall back to whenever a format-changing transform was present, which leaked PII to
/// usage/otel/audit. Here the client assertion guards the delivered view through the three-view path.
#[tokio::test]
async fn redaction_survives_a_format_changing_transform_in_the_same_chain() {
    let config = r#"
[providers.anthropic]

[plugins.translate]

[[plugins.translate.rules]]
provider = "anthropic"
inbound  = "openai-chat-completions"

[plugins.sanitize]
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/anthropic/v1/messages
  body: '{"model":"claude-opus-4-8","messages":[{"role":"user","content":"who is alice?"}]}'
upstream:
  status: 200
  body: '{"role":"assistant","content":[{"type":"text","text":"Alice is at alice@example.com"}],"usage":{"input_tokens":5,"output_tokens":6}}'
expect:
  forward: { host: api.anthropic.com, path: /v1/messages }
  body: '[REDACTED_EMAIL]'   # client got the answer translated to OpenAI shape AND redacted
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
    execute(Drive::OverHttp, Upstream::Mock, config, scenario).await;
}

/// **A clean answer passes through, recording zero redactions.** No PII → the body is delivered
/// unchanged and the trace shows `redactions: 0` — the sanitizer ran (auditable) but changed
/// nothing. Proves sanitize is honest about doing nothing, not silently absent.
#[tokio::test]
async fn a_clean_answer_passes_through_with_zero_redactions() {
    let config = r#"
[providers.openai]

[plugins.sanitize]
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/openai/v1/chat/completions
  body: '{"model":"gpt-5","messages":[{"role":"user","content":"capital of Japan?"}]}'
upstream:
  status: 200
  body: '{"choices":[{"message":{"content":"Tokyo"}}]}'
expect:
  forward: { host: api.openai.com, path: /v1/chat/completions }
  body: 'Tokyo'
  extension:
    kind: "sanitize.trace/v1"
    value:
      policy: "pii-redaction"
      redactions: 0
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
}
