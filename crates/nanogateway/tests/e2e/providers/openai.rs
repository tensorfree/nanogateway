#![expect(
    clippy::disallowed_methods,
    reason = "e2e test reads `OPENAI_API_KEY` to drive the real OpenAI API"
)]

use super::assertions::assert_openai_error_envelope;
use crate::helpers::{GatewayProcess, start_gateway};
use crate::sdk_matrix::{AuthMode, Language, SdkCell, run_sdk_cell};

const CHAT_MODEL: &str = "gpt-5-nano";

fn start_openai_gateway() -> GatewayProcess {
    let api_key = std::env::var("OPENAI_API_KEY").expect("`OPENAI_API_KEY` must be set");
    start_gateway(None, vec![("OPENAI_API_KEY", api_key.as_str())])
}

/// Starts a gateway with a deliberately invalid `OPENAI_API_KEY` so the
/// upstream returns a 401. We still gate on the real key being present so
/// that environments without OpenAI access skip this test the same way
/// they skip the happy-path tests (via the `expect` panic in
/// `start_openai_gateway`).
fn start_openai_gateway_with_bad_key() -> GatewayProcess {
    let _real_key = std::env::var("OPENAI_API_KEY").expect("`OPENAI_API_KEY` must be set");
    start_gateway(None, vec![("OPENAI_API_KEY", "sk-not-a-real-key")])
}

#[tokio::test]
async fn test_openai_chat_completions_rejects_invalid_api_key() {
    // Gateway injects `Authorization: Bearer $OPENAI_API_KEY` from the
    // env. With a bogus key OpenAI must return 401 and the gateway must
    // pass that status + error envelope through unchanged.
    let gw = start_openai_gateway_with_bad_key();

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/proxy/openai/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": CHAT_MODEL,
            "messages": [
                {
                    "role": "user",
                    "content": "Hello"
                }
            ]
        }))
        .send()
        .await
        .expect("request failed");

    let status = resp.status();
    let body = resp.text().await.expect("read body");
    assert_eq!(
        status, 401,
        "expected 401 from OpenAI for an invalid api key, got {status}: {body}"
    );
    assert_openai_error_envelope(&body);
}

#[tokio::test]
async fn test_openai_chat_completions_rejects_unknown_model() {
    let gw = start_openai_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/proxy/openai/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "definitely-not-a-real-openai-model",
            "messages": [
                {
                    "role": "user",
                    "content": "Hello"
                }
            ]
        }))
        .send()
        .await
        .expect("request failed");

    let status = resp.status();
    let body = resp.text().await.expect("read body");
    assert!(
        status.is_client_error(),
        "expected a 4xx from OpenAI for an unknown model id, got {status}: {body}"
    );
    assert_openai_error_envelope(&body);
}

#[tokio::test]
async fn test_openai_responses_returns_tokyo() {
    let gw = start_openai_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/proxy/openai/v1/responses"))
        .json(&serde_json::json!({
            "model": CHAT_MODEL,
            "input": "What is the capital of Japan?"
        }))
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body = resp.text().await.expect("read body");
    assert!(
        body.to_ascii_lowercase().contains("tokyo"),
        "body did not mention Tokyo: {body}"
    );
}

// =============================================================================
// SDK matrix cells
// =============================================================================
//
// Drive the `openai_chat_simple` Python and TypeScript smokes through the
// shared matrix helper, exercising the gateway's proxy path with the
// native OpenAI SDK on the client side.
//
// Both OpenAI SDKs natively authenticate by sending `api_key` as
// `Authorization: Bearer`. In the `builtin` cell the gateway resolves the
// bearer from its own `OPENAI_API_KEY` and ignores the SDK's outbound key;
// the `gateway-auth` cell's workspace-bearer check reads that same header.
// The `dynamic` cell is wired in `proxy-dynamic.toml` (the `openai`
// provider's credential is overridden to `dynamic::openai_api_key`), so
// each smoke self-supplies the real key via the
// `nanogateway-dynamic-openai_api_key` header and passes a fake `api_key`
// to the SDK — see the smoke module docstrings for the rationale.

fn openai_sdk_cell(language: Language, auth_mode: AuthMode, stream: bool) -> SdkCell<'static> {
    SdkCell {
        language,
        client_module: "openai_chat_simple",
        gateway_subpath: "/v1/proxy/openai/v1",
        auth_mode,
        stream,
        required_env_vars: &["OPENAI_API_KEY"],
        optional_env_vars: &[],
        client_extra_env: &[(
            "NANOGATEWAY_PROMPT",
            "What is the capital of Japan? Reply in one word.",
        )],
        dynamic_credential_env: Some("OPENAI_API_KEY"),
        dynamic_filter_envs: &[],
        assert_substring: "Tokyo",
    }
}

#[tokio::test]
async fn test_openai_sdk_matrix_python_builtin() {
    run_sdk_cell(openai_sdk_cell(Language::Python, AuthMode::Builtin, false)).await;
}

#[tokio::test]
async fn test_openai_sdk_matrix_python_builtin_stream() {
    run_sdk_cell(openai_sdk_cell(Language::Python, AuthMode::Builtin, true)).await;
}

#[tokio::test]
async fn test_openai_sdk_matrix_python_gateway_auth() {
    run_sdk_cell(openai_sdk_cell(
        Language::Python,
        AuthMode::GatewayAuth,
        false,
    ))
    .await;
}

#[tokio::test]
async fn test_openai_sdk_matrix_python_dynamic() {
    run_sdk_cell(openai_sdk_cell(Language::Python, AuthMode::Dynamic, false)).await;
}

#[tokio::test]
async fn test_openai_sdk_matrix_typescript_builtin() {
    run_sdk_cell(openai_sdk_cell(
        Language::TypeScript,
        AuthMode::Builtin,
        false,
    ))
    .await;
}

#[tokio::test]
async fn test_openai_sdk_matrix_typescript_builtin_stream() {
    run_sdk_cell(openai_sdk_cell(
        Language::TypeScript,
        AuthMode::Builtin,
        true,
    ))
    .await;
}

#[tokio::test]
async fn test_openai_sdk_matrix_typescript_gateway_auth() {
    run_sdk_cell(openai_sdk_cell(
        Language::TypeScript,
        AuthMode::GatewayAuth,
        false,
    ))
    .await;
}

#[tokio::test]
async fn test_openai_sdk_matrix_typescript_dynamic() {
    run_sdk_cell(openai_sdk_cell(
        Language::TypeScript,
        AuthMode::Dynamic,
        false,
    ))
    .await;
}

// =============================================================================
// LangChain SDK matrix cells
// =============================================================================
//
// Drive the `openai_chat_langchain` Python and TypeScript smokes
// through the shared matrix helper. LangChain's `ChatOpenAI` wraps the
// OpenAI SDK, which sends `Authorization: Bearer <api_key>` natively —
// the gateway-auth cell needs no header injection. For the `dynamic`
// cell each smoke additionally injects
// `nanogateway-dynamic-openai_api_key`, which `proxy-dynamic.toml`
// substitutes into the upstream `Authorization` header.

fn openai_langchain_cell(
    language: Language,
    auth_mode: AuthMode,
    stream: bool,
) -> SdkCell<'static> {
    SdkCell {
        language,
        client_module: "openai_chat_langchain",
        gateway_subpath: "/v1/proxy/openai/v1",
        auth_mode,
        stream,
        required_env_vars: &["OPENAI_API_KEY"],
        optional_env_vars: &[],
        // Override the smoke's `Hello`-only default prompt so the response
        // contains the `assert_substring` below.
        client_extra_env: &[(
            "NANOGATEWAY_PROMPT",
            "What is the capital of Japan? Reply in one word.",
        )],
        dynamic_credential_env: Some("OPENAI_API_KEY"),
        dynamic_filter_envs: &[],
        assert_substring: "Tokyo",
    }
}

#[tokio::test]
async fn test_openai_langchain_matrix_python_builtin() {
    run_sdk_cell(openai_langchain_cell(
        Language::Python,
        AuthMode::Builtin,
        false,
    ))
    .await;
}

#[tokio::test]
async fn test_openai_langchain_matrix_python_builtin_stream() {
    run_sdk_cell(openai_langchain_cell(
        Language::Python,
        AuthMode::Builtin,
        true,
    ))
    .await;
}

#[tokio::test]
async fn test_openai_langchain_matrix_python_gateway_auth() {
    run_sdk_cell(openai_langchain_cell(
        Language::Python,
        AuthMode::GatewayAuth,
        false,
    ))
    .await;
}

#[tokio::test]
async fn test_openai_langchain_matrix_python_dynamic() {
    run_sdk_cell(openai_langchain_cell(
        Language::Python,
        AuthMode::Dynamic,
        false,
    ))
    .await;
}

#[tokio::test]
async fn test_openai_langchain_matrix_typescript_builtin() {
    run_sdk_cell(openai_langchain_cell(
        Language::TypeScript,
        AuthMode::Builtin,
        false,
    ))
    .await;
}

#[tokio::test]
async fn test_openai_langchain_matrix_typescript_builtin_stream() {
    run_sdk_cell(openai_langchain_cell(
        Language::TypeScript,
        AuthMode::Builtin,
        true,
    ))
    .await;
}

#[tokio::test]
async fn test_openai_langchain_matrix_typescript_gateway_auth() {
    run_sdk_cell(openai_langchain_cell(
        Language::TypeScript,
        AuthMode::GatewayAuth,
        false,
    ))
    .await;
}

#[tokio::test]
async fn test_openai_langchain_matrix_typescript_dynamic() {
    run_sdk_cell(openai_langchain_cell(
        Language::TypeScript,
        AuthMode::Dynamic,
        false,
    ))
    .await;
}

// =============================================================================
// Vercel AI SDK matrix cells
// =============================================================================
//
// Drive the `openai_chat_vercel_ai` TypeScript smoke through the shared
// matrix helper. The Vercel AI SDK's `createOpenAI` factory builds a
// provider pointed at our gateway base URL; its underlying HTTP client
// sends `Authorization: Bearer <api_key>` natively, so the gateway-auth
// cell needs no header injection. In the dynamic cell each smoke
// additionally injects `nanogateway-dynamic-openai_api_key`, which
// `proxy-dynamic.toml` substitutes into the upstream `Authorization`
// header.

fn openai_vercel_ai_cell(
    language: Language,
    auth_mode: AuthMode,
    stream: bool,
) -> SdkCell<'static> {
    SdkCell {
        language,
        client_module: "openai_chat_vercel_ai",
        gateway_subpath: "/v1/proxy/openai/v1",
        auth_mode,
        stream,
        required_env_vars: &["OPENAI_API_KEY"],
        optional_env_vars: &[],
        client_extra_env: &[(
            "NANOGATEWAY_PROMPT",
            "What is the capital of Japan? Reply in one word.",
        )],
        dynamic_credential_env: Some("OPENAI_API_KEY"),
        dynamic_filter_envs: &[],
        assert_substring: "Tokyo",
    }
}

#[tokio::test]
async fn test_openai_vercel_ai_matrix_typescript_builtin() {
    run_sdk_cell(openai_vercel_ai_cell(
        Language::TypeScript,
        AuthMode::Builtin,
        false,
    ))
    .await;
}

#[tokio::test]
async fn test_openai_vercel_ai_matrix_typescript_builtin_stream() {
    run_sdk_cell(openai_vercel_ai_cell(
        Language::TypeScript,
        AuthMode::Builtin,
        true,
    ))
    .await;
}

#[tokio::test]
async fn test_openai_vercel_ai_matrix_typescript_gateway_auth() {
    run_sdk_cell(openai_vercel_ai_cell(
        Language::TypeScript,
        AuthMode::GatewayAuth,
        false,
    ))
    .await;
}

#[tokio::test]
async fn test_openai_vercel_ai_matrix_typescript_dynamic() {
    run_sdk_cell(openai_vercel_ai_cell(
        Language::TypeScript,
        AuthMode::Dynamic,
        false,
    ))
    .await;
}

// =============================================================================
// Mastra SDK matrix cells
// =============================================================================
//
// Drive the `openai_chat_mastra` TypeScript smoke through the shared
// matrix helper. Mastra is a TypeScript-only agent framework that
// wraps the Vercel AI SDK underneath, so the on-the-wire shape is
// identical to the `openai_chat_vercel_ai` cells — same
// `Authorization: Bearer` from `@ai-sdk/openai`, same
// `nanogateway-dynamic-openai_api_key` injection in the dynamic cell.
// What this exercises beyond the Vercel cells is Mastra's `Agent`
// wrapper around `provider(model)` and its `agent.generate()` /
// `agent.stream()` surface.

fn openai_mastra_cell(language: Language, auth_mode: AuthMode, stream: bool) -> SdkCell<'static> {
    SdkCell {
        language,
        client_module: "openai_chat_mastra",
        gateway_subpath: "/v1/proxy/openai/v1",
        auth_mode,
        stream,
        required_env_vars: &["OPENAI_API_KEY"],
        optional_env_vars: &[],
        client_extra_env: &[(
            "NANOGATEWAY_PROMPT",
            "What is the capital of Japan? Reply in one word.",
        )],
        dynamic_credential_env: Some("OPENAI_API_KEY"),
        dynamic_filter_envs: &[],
        assert_substring: "Tokyo",
    }
}

#[tokio::test]
async fn test_openai_mastra_matrix_typescript_builtin() {
    run_sdk_cell(openai_mastra_cell(
        Language::TypeScript,
        AuthMode::Builtin,
        false,
    ))
    .await;
}

#[tokio::test]
async fn test_openai_mastra_matrix_typescript_builtin_stream() {
    run_sdk_cell(openai_mastra_cell(
        Language::TypeScript,
        AuthMode::Builtin,
        true,
    ))
    .await;
}

#[tokio::test]
async fn test_openai_mastra_matrix_typescript_gateway_auth() {
    run_sdk_cell(openai_mastra_cell(
        Language::TypeScript,
        AuthMode::GatewayAuth,
        false,
    ))
    .await;
}

#[tokio::test]
async fn test_openai_mastra_matrix_typescript_dynamic() {
    run_sdk_cell(openai_mastra_cell(
        Language::TypeScript,
        AuthMode::Dynamic,
        false,
    ))
    .await;
}
