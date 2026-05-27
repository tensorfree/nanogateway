//! Exact-match cases for the `openai_v1_embeddings` special route, driven
//! through the gateway by a real provider SDK (`openai`, `together`).
//!
//! Embeddings spans are a strict subset of the chat span shape: no
//! messages, no sampling parameters, no finish reasons, no
//! `output_tokens`. The framework in [`super`] is reused unchanged; only
//! the captured span tree differs. Each case lives here rather than in
//! `mod.rs` so the chat / messages / generate-content cases and the
//! embeddings cases stay independently scannable as the matrix grows.

use super::{ExactMatchCase, Harness, run_otel_exact_match};

#[tokio::test]
async fn test_otel_exact_match_openai_embeddings() {
    // The OpenAI SDK appends `/embeddings` to whatever `base_url` we hand
    // it, so we point it at `<gateway>/v1/proxy/openai/v1` — the builtin
    // `openai` provider routes `/v1/proxy/openai/v1/embeddings` to
    // `api.openai.com/v1/embeddings` with the resolved bearer token.
    //
    // Determinism: embeddings has no sampling (no temperature, no
    // top_p), so the response model + `usage.prompt_tokens` are pinned
    // purely by the request body. Unlike chat, there's no
    // `gen_ai.response.id` to redact — OpenAI's embeddings response
    // doesn't carry one — and no `gen_ai.usage.output_tokens` /
    // `cache_read.input_tokens` / `reasoning.output_tokens` either, so
    // the span is markedly slimmer than the chat shape.
    //
    // Inner-span name is just `embeddings` (no model suffix) because
    // `inner_span_name` only appends the model when the route extracted
    // one from the URL (e.g. Bedrock's `/model/<modelId>/...`); the
    // `openai_v1_embeddings` route has no `{model}` capture group, so
    // the body-extracted model is recorded as `gen_ai.request.model` but
    // does not flow into the span name.
    //
    // `gen_ai.request.encoding_formats` is present because the OpenAI
    // Python SDK ships `encoding_format: "base64"` in the request body
    // by default (it base64-decodes the response client-side). The
    // attribute wraps the single value in a one-element array per OTel
    // GenAI semconv.
    let expected = r#"{
  "resource_spans": [
    {
      "resource": {
        "attributes": {
          "service.name": "nanogateway-otel-e2e",
          "telemetry.sdk.language": "rust",
          "telemetry.sdk.name": "opentelemetry",
          "telemetry.sdk.version": "0.32.0"
        }
      },
      "scope_spans": [
        {
          "scope_name": "nanogateway",
          "scope_version": "",
          "spans": [
            {
              "name": "POST /v1/proxy/openai",
              "kind": "SPAN_KIND_SERVER",
              "status_code": "STATUS_CODE_OK",
              "attributes": {
                "busy_ns": "<REDACTED>",
                "code.file.path": "<REDACTED>",
                "code.line.number": "<REDACTED>",
                "code.module.name": "tensorzero_otel",
                "http.request.method": "POST",
                "http.response.status_code": 200,
                "http.route": "/v1/proxy/openai",
                "idle_ns": "<REDACTED>",
                "level": "INFO",
                "network.protocol.version": "1.1",
                "server.address": "127.0.0.1:<REDACTED>",
                "span.type": "web",
                "target": "tensorzero_otel",
                "thread.id": "<REDACTED>",
                "thread.name": "tokio-rt-worker",
                "url.path": "/v1/proxy/openai/v1/embeddings",
                "url.scheme": "",
                "user_agent.original": "<REDACTED>"
              },
              "children": [
                {
                  "name": "embeddings",
                  "kind": "SPAN_KIND_CLIENT",
                  "status_code": "STATUS_CODE_OK",
                  "attributes": {
                    "busy_ns": "<REDACTED>",
                    "code.file.path": "<REDACTED>",
                    "code.line.number": "<REDACTED>",
                    "code.module.name": "nanogateway::upstream",
                    "gen_ai.operation.name": "embeddings",
                    "gen_ai.provider.name": "openai",
                    "gen_ai.request.encoding_formats": "[\"base64\"]",
                    "gen_ai.request.model": "text-embedding-3-small",
                    "gen_ai.response.model": "text-embedding-3-small",
                    "gen_ai.usage.input_tokens": 8,
                    "http.request.method": "POST",
                    "http.response.status_code": "200",
                    "idle_ns": "<REDACTED>",
                    "level": "INFO",
                    "server.address": "api.openai.com",
                    "server.port": "443",
                    "target": "nanogateway",
                    "thread.id": "<REDACTED>",
                    "thread.name": "tokio-rt-worker"
                  },
                  "children": []
                }
              ]
            }
          ]
        }
      ]
    }
  ]
}"#;
    run_otel_exact_match(ExactMatchCase {
        harness: Harness::Python,
        client_module: "openai_embeddings_simple",
        required_env_vars: &["OPENAI_API_KEY"],
        optional_env_vars: &[],
        gateway_subpath: "/v1/proxy/openai/v1",
        client_extra_env: &[],
        extra_masked_attributes: &[],
        config_toml: None,
        expected,
    })
    .await;
}

#[tokio::test]
async fn test_otel_exact_match_together_embeddings() {
    // Together's Embeddings API is OpenAI-compatible and rooted at
    // `/v1/embeddings` on `api.together.xyz`. The native `together` SDK
    // appends `/embeddings` to its `base_url`, so we point it at
    // `<gateway>/v1/proxy/together/v1` — the builtin `together` provider
    // routes `/v1/proxy/together/v1/embeddings` to
    // `api.together.xyz/v1/embeddings` with the resolved bearer token.
    //
    // `gen_ai.provider.name` falls through to the TOML key (`together`)
    // since Together is not in the built-in mapping in `genai_attrs.rs`,
    // matching the existing Together chat case.
    let expected = r#"{
  "resource_spans": [
    {
      "resource": {
        "attributes": {
          "service.name": "nanogateway-otel-e2e",
          "telemetry.sdk.language": "rust",
          "telemetry.sdk.name": "opentelemetry",
          "telemetry.sdk.version": "0.32.0"
        }
      },
      "scope_spans": [
        {
          "scope_name": "nanogateway",
          "scope_version": "",
          "spans": [
            {
              "name": "POST /v1/proxy/together",
              "kind": "SPAN_KIND_SERVER",
              "status_code": "STATUS_CODE_OK",
              "attributes": {
                "busy_ns": "<REDACTED>",
                "code.file.path": "<REDACTED>",
                "code.line.number": "<REDACTED>",
                "code.module.name": "tensorzero_otel",
                "http.request.method": "POST",
                "http.response.status_code": 200,
                "http.route": "/v1/proxy/together",
                "idle_ns": "<REDACTED>",
                "level": "INFO",
                "network.protocol.version": "1.1",
                "server.address": "127.0.0.1:<REDACTED>",
                "span.type": "web",
                "target": "tensorzero_otel",
                "thread.id": "<REDACTED>",
                "thread.name": "tokio-rt-worker",
                "url.path": "/v1/proxy/together/v1/embeddings",
                "url.scheme": "",
                "user_agent.original": "<REDACTED>"
              },
              "children": [
                {
                  "name": "embeddings",
                  "kind": "SPAN_KIND_CLIENT",
                  "status_code": "STATUS_CODE_OK",
                  "attributes": {
                    "busy_ns": "<REDACTED>",
                    "code.file.path": "<REDACTED>",
                    "code.line.number": "<REDACTED>",
                    "code.module.name": "nanogateway::upstream",
                    "gen_ai.operation.name": "embeddings",
                    "gen_ai.provider.name": "together",
                    "gen_ai.request.model": "intfloat/multilingual-e5-large-instruct",
                    "gen_ai.response.model": "intfloat/multilingual-e5-large-instruct",
                    "gen_ai.usage.input_tokens": 14,
                    "http.request.method": "POST",
                    "http.response.status_code": "200",
                    "idle_ns": "<REDACTED>",
                    "level": "INFO",
                    "server.address": "api.together.xyz",
                    "server.port": "443",
                    "target": "nanogateway",
                    "thread.id": "<REDACTED>",
                    "thread.name": "tokio-rt-worker"
                  },
                  "children": []
                }
              ]
            }
          ]
        }
      ]
    }
  ]
}"#;
    run_otel_exact_match(ExactMatchCase {
        harness: Harness::Python,
        client_module: "together_embeddings_simple",
        required_env_vars: &["TOGETHER_API_KEY"],
        optional_env_vars: &[],
        gateway_subpath: "/v1/proxy/together/v1",
        client_extra_env: &[],
        extra_masked_attributes: &[],
        config_toml: None,
        expected,
    })
    .await;
}
