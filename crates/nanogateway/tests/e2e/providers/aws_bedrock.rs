use crate::helpers::{GatewayProcess, start_gateway};

const BEDROCK_MODEL: &str = "global.anthropic.claude-haiku-4-5-20251001-v1:0";

const AWS_ENV_VARS: &[&str] = &[
    "AWS_ACCESS_KEY_ID",
    "AWS_CREDENTIAL_EXPIRATION",
    "AWS_PROFILE",
    "AWS_REGION",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    // HOME is needed so the AWS SDK can find ~/.aws/credentials and ~/.aws/config.
    "HOME",
];

fn start_bedrock_gateway() -> GatewayProcess {
    let env_vars: Vec<(String, String)> = AWS_ENV_VARS
        .iter()
        .filter_map(|key| std::env::var(key).ok().map(|val| (key.to_string(), val)))
        .collect();
    let env_refs: Vec<(&str, &str)> = env_vars
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    start_gateway(None, env_refs)
}

// --- Converse (non-streaming) ---

#[tokio::test]
async fn test_aws_bedrock_converse_returns_tokyo() {
    let gw = start_bedrock_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url(&format!("/aws_bedrock/model/{BEDROCK_MODEL}/converse")))
        .header("Content-Type", "application/json")
        .json(&serde_json::json!({
            "messages": [
                {
                    "role": "user",
                    "content": [{"text": "What is the capital of Japan? Reply in one word."}]
                }
            ]
        }))
        .send()
        .await
        .expect("request failed");

    let status = resp.status();
    let body = resp.text().await.expect("read body");
    assert_eq!(status, 200, "body: {body}");
    assert!(
        body.to_ascii_lowercase().contains("tokyo"),
        "body did not mention Tokyo: {body}"
    );
}

// --- Converse Stream ---

#[tokio::test]
async fn test_aws_bedrock_converse_stream_returns_tokyo() {
    let gw = start_bedrock_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url(&format!(
            "/aws_bedrock/model/{BEDROCK_MODEL}/converse-stream"
        )))
        .header("Content-Type", "application/json")
        .json(&serde_json::json!({
            "messages": [
                {
                    "role": "user",
                    "content": [{"text": "What is the capital of Japan? Reply in one word."}]
                }
            ]
        }))
        .send()
        .await
        .expect("request failed");

    let status = resp.status();
    let body = resp.text().await.expect("read body");
    assert_eq!(status, 200, "body: {body}");
    assert!(
        body.to_ascii_lowercase().contains("tokyo"),
        "body did not mention Tokyo: {body}"
    );
}

// --- Invoke Model (non-streaming, Anthropic Messages format) ---

#[tokio::test]
async fn test_aws_bedrock_invoke_model_returns_tokyo() {
    let gw = start_bedrock_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url(&format!("/aws_bedrock/model/{BEDROCK_MODEL}/invoke")))
        .header("Content-Type", "application/json")
        .json(&serde_json::json!({
            "anthropic_version": "bedrock-2023-05-31",
            "max_tokens": 64,
            "messages": [
                {
                    "role": "user",
                    "content": "What is the capital of Japan? Reply in one word."
                }
            ]
        }))
        .send()
        .await
        .expect("request failed");

    let status = resp.status();
    let body = resp.text().await.expect("read body");
    assert_eq!(status, 200, "body: {body}");
    assert!(
        body.to_ascii_lowercase().contains("tokyo"),
        "body did not mention Tokyo: {body}"
    );
}

// --- Invoke Model with Response Stream ---
// The response is an AWS event stream with base64-encoded JSON chunks.
// "Tokyo" appears inside base64-encoded content_block_delta events.

#[tokio::test]
async fn test_aws_bedrock_invoke_model_with_response_stream_returns_ok() {
    let gw = start_bedrock_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url(&format!(
            "/aws_bedrock/model/{BEDROCK_MODEL}/invoke-with-response-stream"
        )))
        .header("Content-Type", "application/json")
        .json(&serde_json::json!({
            "anthropic_version": "bedrock-2023-05-31",
            "max_tokens": 64,
            "messages": [
                {
                    "role": "user",
                    "content": "What is the capital of Japan? Reply in one word."
                }
            ]
        }))
        .send()
        .await
        .expect("request failed");

    let status = resp.status();
    let body = resp.bytes().await.expect("read body");
    assert_eq!(status, 200, "body: {body:?}");
    // The response is a binary event stream; just verify it's non-empty and 200.
    assert!(!body.is_empty(), "expected non-empty streaming response");
}
