#![expect(
    clippy::disallowed_methods,
    reason = "e2e test reads `AWS_*` env vars to forward to the gateway subprocess for SigV4 signing"
)]

//! AWS Bedrock e2e tests.
//!
//! These tests drive the gateway with the real `aws-sdk-bedrockruntime` Rust
//! SDK, configured against the gateway's `/v1/proxy/aws_bedrock` prefix with **fake**
//! static credentials on the client side. The SDK signs the request with
//! SigV4 (using the fake credentials + a real region); the gateway extracts
//! the region from the inbound `Authorization` header and re-signs the
//! upstream request with its real env-var credentials. So the *client* side
//! of the request needs no AWS creds; the *gateway* side still does.
//!
//! These tests therefore require `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY`
//! (consumed by the gateway subprocess, *not* by the SDK in this file).

use aws_config::BehaviorVersion;
use aws_credential_types::Credentials;
use aws_sdk_bedrockruntime::Client;
use aws_sdk_bedrockruntime::config::Region;
use aws_sdk_bedrockruntime::primitives::Blob;
use aws_sdk_bedrockruntime::types::{
    ContentBlock, ConversationRole, ConverseStreamOutput, Message,
};

use crate::helpers::{GatewayProcess, http_client, start_gateway, write_config};

const BEDROCK_MODEL: &str = "global.anthropic.claude-haiku-4-5-20251001-v1:0";

/// Bedrock-served OpenAI gpt-oss model id. Bedrock added the gpt-oss
/// family in us-west-2 in mid-2025; the 20b variant is the smaller +
/// cheaper option for CI. Uses a region-scoped id rather than a
/// `global.*` cross-region inference profile because OpenAI models on
/// Bedrock don't (yet) ship with one.
const BEDROCK_OPENAI_MODEL: &str = "openai.gpt-oss-20b-1:0";
const BEDROCK_OPENAI_REGION: &str = "us-west-2";

/// Bedrock-served OSS (Meta Llama) model id. Llama 3.3 70b is broadly
/// available across Bedrock regions and uses a `us.*` cross-region
/// inference profile, so the SDK's `us-east-1` signing region routes
/// correctly without a regional pin. Picked over Mistral / DeepSeek to
/// keep the OSS coverage on the most-deployed open-weight family.
const BEDROCK_OSS_MODEL: &str = "us.meta.llama3-3-70b-instruct-v1:0";

/// Env vars forwarded to the gateway subprocess. The gateway uses these to
/// build its real SigV4 credentials for the upstream Bedrock call. The SDK
/// client inside these tests does NOT read them — it uses fake creds set
/// inline below.
const AWS_ENV_VARS: &[&str] = &[
    "AWS_ACCESS_KEY_ID",
    "AWS_CREDENTIAL_EXPIRATION",
    "AWS_PROFILE",
    "AWS_REGION",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    // HOME is needed so the AWS SDK in the gateway can find ~/.aws/credentials.
    "HOME",
];

fn start_bedrock_gateway() -> GatewayProcess {
    start_bedrock_gateway_with_extra_env(&[])
}

/// Same as [`start_bedrock_gateway`] but accepts additional env vars
/// (typically OTLP exporter knobs) appended to the AWS credential set.
fn start_bedrock_gateway_with_extra_env(extra: &[(&str, &str)]) -> GatewayProcess {
    let aws_env_vars: Vec<(String, String)> = AWS_ENV_VARS
        .iter()
        .filter_map(|key| std::env::var(key).ok().map(|val| (key.to_string(), val)))
        .collect();
    let mut env_refs: Vec<(&str, &str)> = aws_env_vars
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    env_refs.extend(extra.iter().copied());
    start_gateway(None, env_refs)
}

/// Build an `aws-sdk-bedrockruntime` client pointed at the gateway with FAKE
/// static credentials. The SDK will SigV4-sign requests using these fake
/// creds; the gateway parses the region out of the signature and re-signs
/// upstream with its real credentials.
fn fake_creds_client(gw: &GatewayProcess) -> Client {
    fake_creds_client_with_region(gw, "us-east-1")
}

/// Same as [`fake_creds_client`] but lets the caller pin the SigV4
/// region. Models that aren't broadly available (e.g. the OpenAI
/// gpt-oss family, which launched in `us-west-2`) need the SDK to sign
/// for a specific region so the gateway's re-signed upstream request
/// reaches a region where the model exists.
fn fake_creds_client_with_region(gw: &GatewayProcess, region: &str) -> Client {
    let creds = Credentials::new("FakeKey", "FakeSecret", None, None, "test-fake");
    let config = aws_sdk_bedrockruntime::Config::builder()
        .behavior_version(BehaviorVersion::latest())
        .endpoint_url(gw.url("/v1/proxy/aws_bedrock"))
        .region(Region::new(region.to_owned()))
        .credentials_provider(creds)
        .build();
    Client::from_conf(config)
}

fn tokyo_user_message() -> Message {
    Message::builder()
        .role(ConversationRole::User)
        .content(ContentBlock::Text(
            "What is the capital of Japan? Reply in one word.".to_owned(),
        ))
        .build()
        .expect("build message")
}

// --- Converse (non-streaming) ---

#[tokio::test]
async fn test_aws_bedrock_sdk_converse_returns_tokyo() {
    let gw = start_bedrock_gateway();
    let client = fake_creds_client(&gw);

    let resp = client
        .converse()
        .model_id(BEDROCK_MODEL)
        .messages(tokyo_user_message())
        .send()
        .await
        .expect("converse should succeed");

    let text = resp
        .output()
        .and_then(|o| o.as_message().ok())
        .map(|m| {
            m.content()
                .iter()
                .filter_map(|b| b.as_text().ok())
                .cloned()
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    assert!(
        text.to_ascii_lowercase().contains("tokyo"),
        "response did not mention Tokyo: {text:?}"
    );
}

// --- Converse against an OpenAI-family model on Bedrock ---

/// Drives `Converse` against an OpenAI gpt-oss model on Bedrock. The
/// existing tests above all use Anthropic Claude; this guards the
/// other side of Bedrock's catalog — same wire format (`Converse`),
/// different model family, different region. Blocks #292 (R1
/// fallback) which routes OpenAI → Azure OpenAI → Bedrock OpenAI.
#[tokio::test]
async fn test_aws_bedrock_sdk_converse_openai_model_returns_tokyo() {
    let gw = start_bedrock_gateway();
    let client = fake_creds_client_with_region(&gw, BEDROCK_OPENAI_REGION);

    let resp = client
        .converse()
        .model_id(BEDROCK_OPENAI_MODEL)
        .messages(tokyo_user_message())
        .send()
        .await
        .expect("converse should succeed");

    let text = resp
        .output()
        .and_then(|o| o.as_message().ok())
        .map(|m| {
            m.content()
                .iter()
                .filter_map(|b| b.as_text().ok())
                .cloned()
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    assert!(
        text.to_ascii_lowercase().contains("tokyo"),
        "response did not mention Tokyo: {text:?}"
    );
}

// --- Converse against an OSS (Llama) model on Bedrock ---

/// Drives `Converse` against a Meta Llama model on Bedrock. The OpenAI
/// (P13) and Anthropic Claude (above) variants live in the same file;
/// this third one closes the OSS bucket so we have one test entry per
/// Bedrock model-family class. Llama is the most widely-deployed
/// open-weight family on Bedrock and uses the `Converse` API
/// unchanged.
#[tokio::test]
async fn test_aws_bedrock_sdk_converse_oss_model_returns_tokyo() {
    let gw = start_bedrock_gateway();
    let client = fake_creds_client(&gw);

    let resp = client
        .converse()
        .model_id(BEDROCK_OSS_MODEL)
        .messages(tokyo_user_message())
        .send()
        .await
        .expect("converse should succeed");

    let text = resp
        .output()
        .and_then(|o| o.as_message().ok())
        .map(|m| {
            m.content()
                .iter()
                .filter_map(|b| b.as_text().ok())
                .cloned()
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    assert!(
        text.to_ascii_lowercase().contains("tokyo"),
        "response did not mention Tokyo: {text:?}"
    );
}

// --- Converse Stream ---

#[tokio::test]
async fn test_aws_bedrock_sdk_converse_stream_returns_tokyo() {
    let gw = start_bedrock_gateway();
    let client = fake_creds_client(&gw);

    let mut stream = client
        .converse_stream()
        .model_id(BEDROCK_MODEL)
        .messages(tokyo_user_message())
        .send()
        .await
        .expect("converse_stream should succeed");

    let mut buf = String::new();
    while let Some(event) = stream
        .stream
        .recv()
        .await
        .expect("stream event should decode")
    {
        if let ConverseStreamOutput::ContentBlockDelta(delta) = event
            && let Some(d) = delta.delta()
            && let Ok(t) = d.as_text()
        {
            buf.push_str(t);
        }
    }
    assert!(
        buf.to_ascii_lowercase().contains("tokyo"),
        "streamed text did not mention Tokyo: {buf:?}"
    );
}

/// Real-AWS coverage for the ConverseStream OTel pipeline.
///
/// The sibling [`test_aws_bedrock_sdk_converse_stream_aggregates_into_gen_ai_attributes`]
/// in `crate::otel` uses hand-rolled binary frames (correct wire
/// format, controlled by us). This test exercises the same parser
/// against **frames produced by AWS itself** — catches any drift in
/// AWS's actual responses (new event types, renamed fields, encoding
/// quirks the canned frames don't reproduce).
///
/// Gated on `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` like the
/// other provider tests; runs through `provider-proxy`'s cache in CI.
#[tokio::test]
async fn test_aws_bedrock_sdk_converse_stream_emits_gen_ai_attributes() {
    use crate::otel::{collector_env, first_client_span, int_attr, string_attr};
    use nanogateway_otel::test_collector::OtlpTestCollector;
    use std::time::Duration;

    let collector = OtlpTestCollector::start().await;
    let traces_url = collector.traces_url();
    let env = collector_env(&collector, &traces_url);
    let gw = start_bedrock_gateway_with_extra_env(&env);
    let client = fake_creds_client(&gw);

    let mut stream = client
        .converse_stream()
        .model_id(BEDROCK_MODEL)
        .messages(tokyo_user_message())
        .send()
        .await
        .expect("converse_stream should succeed");

    // Drain the stream so the gateway tees every chunk through the
    // streaming parser before we shut it down. Content is discarded —
    // we assert on the captured spans, not the client-visible text.
    while stream
        .stream
        .recv()
        .await
        .expect("stream event should decode")
        .is_some()
    {}

    // Graceful shutdown flushes the OTLP batch exporter.
    tokio::task::spawn_blocking(move || gw.shutdown_gracefully(Duration::from_secs(20)))
        .await
        .expect("shutdown task panicked");

    assert!(collector.wait_for_spans(1, Duration::from_secs(5)).await);
    let captured = collector.captured_spans();
    let client_span = first_client_span(&captured)
        .unwrap_or_else(|| panic!("no CLIENT-kind span in capture: {captured:#?}"));

    // Provider / operation tagging — these come from the default
    // `[providers.aws_bedrock]` config, no override.
    assert_eq!(
        string_attr(&client_span.attributes, "gen_ai.provider.name"),
        Some("aws.bedrock"),
        "expected spec-blessed provider name from built-in mapping",
    );
    assert_eq!(
        string_attr(&client_span.attributes, "gen_ai.operation.name"),
        Some("chat"),
    );

    // Output message — the streaming aggregator must have stitched
    // AWS's real `contentBlockDelta` text fragments into one
    // assistant message. The exact text varies (real model) but it
    // must mention Tokyo.
    let output_msgs = string_attr(&client_span.attributes, "gen_ai.output.messages")
        .unwrap_or_else(|| panic!("no gen_ai.output.messages: {client_span:#?}"));
    assert!(
        output_msgs.to_ascii_lowercase().contains("tokyo"),
        "streamed output messages span attribute did not mention Tokyo: {output_msgs}",
    );

    // Usage — comes from the `metadata` event AWS emits at end of
    // stream. Token counts vary by completion but must be positive
    // and the input prompt is the same every run, so assert > 0.
    let input_tokens = int_attr(&client_span.attributes, "gen_ai.usage.input_tokens")
        .unwrap_or_else(|| panic!("no gen_ai.usage.input_tokens on span: {client_span:#?}"));
    let output_tokens = int_attr(&client_span.attributes, "gen_ai.usage.output_tokens")
        .unwrap_or_else(|| panic!("no gen_ai.usage.output_tokens on span: {client_span:#?}"));
    assert!(
        input_tokens > 0,
        "expected positive input_tokens, got {input_tokens}"
    );
    assert!(
        output_tokens > 0,
        "expected positive output_tokens, got {output_tokens}"
    );

    // Finish reason — should be a normal stop (model finished cleanly,
    // not max_tokens / content_filter / etc. for a one-word answer).
    let finish = string_attr(&client_span.attributes, "gen_ai.response.finish_reasons")
        .unwrap_or_else(|| panic!("no gen_ai.response.finish_reasons: {client_span:#?}"));
    assert!(
        finish.contains("stop"),
        "expected stop finish reason, got: {finish}",
    );
}

// --- Invoke Model (non-streaming, Anthropic Messages format) ---

#[tokio::test]
async fn test_aws_bedrock_sdk_invoke_model_returns_tokyo() {
    let gw = start_bedrock_gateway();
    let client = fake_creds_client(&gw);

    let body = serde_json::json!({
        "anthropic_version": "bedrock-2023-05-31",
        "max_tokens": 64,
        "messages": [
            {
                "role": "user",
                "content": "What is the capital of Japan? Reply in one word."
            }
        ]
    });

    let resp = client
        .invoke_model()
        .model_id(BEDROCK_MODEL)
        .content_type("application/json")
        .body(Blob::new(
            serde_json::to_vec(&body).expect("serialize body"),
        ))
        .send()
        .await
        .expect("invoke_model should succeed");

    let bytes = resp.body().as_ref();
    let text = String::from_utf8_lossy(bytes);
    assert!(
        text.to_ascii_lowercase().contains("tokyo"),
        "response body did not mention Tokyo: {text}"
    );
}

// --- Invoke Model with Response Stream ---

#[tokio::test]
async fn test_aws_bedrock_sdk_invoke_model_with_response_stream_returns_ok() {
    let gw = start_bedrock_gateway();
    let client = fake_creds_client(&gw);

    let body = serde_json::json!({
        "anthropic_version": "bedrock-2023-05-31",
        "max_tokens": 64,
        "messages": [
            {
                "role": "user",
                "content": "What is the capital of Japan? Reply in one word."
            }
        ]
    });

    let mut resp = client
        .invoke_model_with_response_stream()
        .model_id(BEDROCK_MODEL)
        .content_type("application/json")
        .body(Blob::new(
            serde_json::to_vec(&body).expect("serialize body"),
        ))
        .send()
        .await
        .expect("invoke_model_with_response_stream should succeed");

    let mut received = 0usize;
    while let Some(event) = resp.body.recv().await.expect("stream event should decode") {
        if let Ok(chunk) = event.as_chunk()
            && let Some(blob) = chunk.bytes()
        {
            received += blob.as_ref().len();
        }
    }
    assert!(received > 0, "expected non-empty streaming response");
}

// --- Gateway-side region parsing: non-SigV4 Authorization is rejected ---

#[tokio::test]
async fn test_aws_bedrock_rejects_non_sigv4_authorization() {
    // Bypass the SDK; send a raw POST with a Bearer Authorization. The gateway
    // can't parse a region out of that, so it must return 400.
    let gw = start_bedrock_gateway();

    let resp = http_client()
        .post(gw.url(&format!(
            "/v1/proxy/aws_bedrock/model/{BEDROCK_MODEL}/converse"
        )))
        .header("Content-Type", "application/json")
        .header("Authorization", "Bearer not-a-sigv4-header")
        .body(r#"{"messages":[]}"#)
        .send()
        .await
        .expect("request failed");

    let status = resp.status();
    let body = resp.text().await.expect("read body");
    assert_eq!(status, 400, "body: {body}");
    assert!(
        body.contains("AWS4-HMAC-SHA256") || body.contains("SigV4"),
        "expected error mentioning SigV4, got: {body}"
    );
}

// --- region_capture_group: URL region reconciled against SigV4 header ---

#[tokio::test]
async fn test_aws_bedrock_region_capture_group_mismatch_returns_400() {
    // Add an aws_bedrock special route whose regex declares a named
    // `region` capture group, and mark that group as the region source.
    // Special_routes arrays replace the defaults wholesale, so we restate
    // them here alongside the new prefixed-region variant.
    let config_toml = r#"
        [providers.aws_bedrock]
        special_routes = [
            { type = "aws_bedrock_converse", name = "in_region_converse",
              route = "regex::/in-region/(?<region>[^/]+)/model/(?<model>[^/]+)/converse$",
              region_capture_group = "region" },
            { type = "aws_bedrock_converse", route = "regex::/model/(?<model>[^/]+)/converse$" },
            { type = "aws_bedrock_converse_stream",
              route = "regex::/model/(?<model>[^/]+)/converse-stream$" },
            { type = "aws_bedrock_invoke_model", route = "regex::/model/(?<model>[^/]+)/invoke$" },
            { type = "aws_bedrock_invoke_model_with_response_stream",
              route = "regex::/model/(?<model>[^/]+)/invoke-with-response-stream$" },
        ]
        "#;
    let cfg = write_config(config_toml);

    // No AWS env vars: the gateway resolves AWS credentials in SDK mode at
    // startup but never invokes them — the request rejects before signing.
    let gw = start_gateway(Some(cfg.path()), vec![]);

    // The SigV4 header parses for region only; the actual signature is
    // discarded since the gateway re-signs with its own credentials. URL
    // captures `us-west-2`; header advertises `us-east-1` → 400 mismatch.
    let resp = http_client()
        .post(gw.url(&format!(
            "/v1/proxy/aws_bedrock/in-region/us-west-2/model/{BEDROCK_MODEL}/converse"
        )))
        .header("Content-Type", "application/json")
        .header(
            "Authorization",
            "AWS4-HMAC-SHA256 \
             Credential=AKIAFAKEKEY/20250101/us-east-1/bedrock/aws4_request, \
             SignedHeaders=host, Signature=ignored",
        )
        .body(r#"{"messages":[]}"#)
        .send()
        .await
        .expect("request failed");

    let status = resp.status();
    let body = resp.text().await.expect("read body");
    assert_eq!(status, 400, "body: {body}");
    let parsed: serde_json::Value =
        serde_json::from_str(&body).expect("self-generated errors render as JSON");
    assert_eq!(
        parsed["error"]["message"].as_str(),
        Some(
            "AWS region mismatch: URL says 'us-west-2', SigV4 `Authorization` header says 'us-east-1'",
        ),
    );
}

#[tokio::test]
async fn test_aws_bedrock_rejects_missing_authorization() {
    let gw = start_bedrock_gateway();

    let resp = http_client()
        .post(gw.url(&format!(
            "/v1/proxy/aws_bedrock/model/{BEDROCK_MODEL}/converse"
        )))
        .header("Content-Type", "application/json")
        .body(r#"{"messages":[]}"#)
        .send()
        .await
        .expect("request failed");

    let status = resp.status();
    let body = resp.text().await.expect("read body");
    assert_eq!(status, 400, "body: {body}");
    assert!(
        body.contains("AWS4-HMAC-SHA256") || body.contains("SigV4"),
        "expected error mentioning SigV4, got: {body}"
    );
}

// --- `default_region` on the provider: used when no URL/header region ---

#[tokio::test]
async fn test_aws_bedrock_default_region_used_without_sigv4() {
    // Configure the provider with a `default_region` and no
    // `region_capture_group` on its routes. With no inbound SigV4
    // Authorization header, the gateway must resolve the region from the
    // provider default, re-sign upstream with its real creds, and return
    // AWS Bedrock's successful Converse response.
    let config_toml = r#"
        [providers.aws_bedrock]
        default_region = "us-east-1"
        "#;
    let cfg = write_config(config_toml);
    let env_vars: Vec<(String, String)> = AWS_ENV_VARS
        .iter()
        .filter_map(|key| std::env::var(key).ok().map(|val| (key.to_string(), val)))
        .collect();
    let env_refs: Vec<(&str, &str)> = env_vars
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let gw = start_gateway(Some(cfg.path()), env_refs);

    let resp = http_client()
        .post(gw.url(&format!(
            "/v1/proxy/aws_bedrock/model/{BEDROCK_MODEL}/converse"
        )))
        .header("Content-Type", "application/json")
        .body(
            r#"{"messages":[{"role":"user","content":[{"text":"What is the capital of Japan? Reply in one word."}]}]}"#,
        )
        .send()
        .await
        .expect("request failed");

    let status = resp.status();
    let body = resp.text().await.expect("read body");
    assert_eq!(status, 200, "body: {body}");
    assert!(
        body.to_ascii_lowercase().contains("tokyo"),
        "response did not mention Tokyo: {body}"
    );
}
