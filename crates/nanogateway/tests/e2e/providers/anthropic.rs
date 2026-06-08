#![expect(
    clippy::disallowed_methods,
    reason = "e2e test reads `ANTHROPIC_API_KEY` to drive the real Anthropic API"
)]

use crate::helpers::{GatewayProcess, start_gateway};
use crate::sdk_matrix::{AuthMode, Language, SdkCell, run_sdk_cell};

const ANTHROPIC_MODEL: &str = "claude-haiku-4-5";
const ANTHROPIC_VERSION: &str = "2023-06-01";
const MESSAGES_PATH: &str = "/v1/proxy/anthropic/v1/messages";

fn start_anthropic_gateway() -> GatewayProcess {
    let api_key = std::env::var("ANTHROPIC_API_KEY").expect("`ANTHROPIC_API_KEY` must be set");
    start_gateway(None, vec![("ANTHROPIC_API_KEY", api_key.as_str())])
}

#[tokio::test]
async fn test_anthropic_messages_returns_tokyo() {
    let gw = start_anthropic_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url(MESSAGES_PATH))
        .header("anthropic-version", ANTHROPIC_VERSION)
        .json(&serde_json::json!({
            "model": ANTHROPIC_MODEL,
            "max_tokens": 64,
            "messages": [
                {
                    "role": "user",
                    "content": "What is the capital of Japan?"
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

#[tokio::test]
async fn test_anthropic_stream_messages_returns_tokyo() {
    let gw = start_anthropic_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url(MESSAGES_PATH))
        .header("anthropic-version", ANTHROPIC_VERSION)
        .header("Accept", "text/event-stream")
        .json(&serde_json::json!({
            "model": ANTHROPIC_MODEL,
            "stream": true,
            "max_tokens": 64,
            "messages": [
                {
                    "role": "user",
                    "content": "What is the capital of Japan?"
                }
            ]
        }))
        .send()
        .await
        .expect("request failed");

    let status = resp.status();
    let body = resp.text().await.expect("read body");
    assert_eq!(status, 200, "body: {body}");

    // Frame-count on the joined body. We deliberately don't assert chunk
    // arrival or first-byte timing here: CI runs this through the
    // `provider-proxy` caching MITM, whose replay path collapses chunk
    // boundaries and removes natural inter-event delays — so neither
    // signal reflects the gateway's real streaming behaviour. The
    // gateway-level "is the proxy streaming or buffering" check lives in
    // `tests/e2e/proxy.rs::test_response_is_streamed_not_buffered`, where
    // a controlled mock upstream emits chunks with deliberate 500 ms
    // delays. The role of this test is narrower: verify that the gateway
    // surfaces a valid Anthropic SSE response end-to-end.
    //
    // Anthropic's `/v1/messages` SSE stream emits one `event:` line per
    // logical event (`message_start`, `content_block_start`, repeated
    // `content_block_delta`, `content_block_stop`, `message_delta`,
    // `message_stop`).
    let event_frames = body.lines().filter(|l| l.starts_with("event:")).count();
    assert!(
        event_frames > 1,
        "expected >1 SSE `event:` frame in the streamed response, got {event_frames}: {body}"
    );
    assert!(
        body.contains("message_stop"),
        "expected `message_stop` terminator in the SSE stream, got: {body}"
    );
    assert!(
        body.to_ascii_lowercase().contains("tokyo"),
        "streamed body did not mention Tokyo: {body}"
    );
}

#[tokio::test]
async fn test_anthropic_messages_rejects_invalid_api_key() {
    // Start the gateway with a deliberately bogus `ANTHROPIC_API_KEY` so
    // Anthropic returns an `authentication_error`. Asserts the gateway
    // surfaces the upstream 4xx and JSON error envelope unmodified — the
    // credential-bearing-header path is otherwise only exercised
    // implicitly by happy-path tests.
    let gw = start_gateway(
        None,
        vec![(
            "ANTHROPIC_API_KEY",
            "definitely-not-a-real-anthropic-api-key",
        )],
    );

    let resp = crate::helpers::http_client()
        .post(gw.url(MESSAGES_PATH))
        .header("anthropic-version", ANTHROPIC_VERSION)
        .json(&serde_json::json!({
            "model": ANTHROPIC_MODEL,
            "max_tokens": 16,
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
        "expected a 4xx from Anthropic for an invalid API key, got {status}: {body}"
    );
    // Anthropic's error envelope is `{"type": "error", "error": {...}}`.
    // Parse rather than substring-match so a body like `"errored: ..."`
    // at the wrong nesting can't falsely pass.
    let parsed: serde_json::Value = serde_json::from_str(&body)
        .unwrap_or_else(|e| panic!("error response was not valid JSON ({e}): {body}"));
    assert!(
        parsed
            .get("error")
            .is_some_and(serde_json::Value::is_object),
        "expected an `error` object in the JSON envelope, got: {body}"
    );
}

#[tokio::test]
async fn test_anthropic_messages_rejects_unknown_model() {
    // Anthropic returns 4xx + a JSON `{"type": "error", "error": {...}}`
    // envelope when the model id doesn't match any of its known models.
    // Asserting the gateway surfaces both the status and the body shape
    // verifies the error pass-through works end-to-end — not just the
    // happy path.
    let gw = start_anthropic_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url(MESSAGES_PATH))
        .header("anthropic-version", ANTHROPIC_VERSION)
        .json(&serde_json::json!({
            "model": "claude-definitely-not-a-real-model",
            "max_tokens": 16,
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
        "expected a 4xx from Anthropic for an unknown model id, got {status}: {body}"
    );
    let parsed: serde_json::Value = serde_json::from_str(&body)
        .unwrap_or_else(|e| panic!("error response was not valid JSON ({e}): {body}"));
    assert!(
        parsed
            .get("error")
            .is_some_and(serde_json::Value::is_object),
        "expected an `error` object in the JSON envelope, got: {body}"
    );
}

#[tokio::test]
async fn test_anthropic_chat_completions_returns_tokyo() {
    let gw = start_anthropic_gateway();

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/proxy/anthropic/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": ANTHROPIC_MODEL,
            "max_tokens": 64,
            "messages": [
                {
                    "role": "user",
                    "content": "What is the capital of Japan?"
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

// =============================================================================
// SDK matrix cells
// =============================================================================
//
// Drive the `anthropic_messages_simple` Python and TypeScript smokes
// through the shared matrix helper, exercising the gateway's proxy path
// with the native Anthropic SDK on the client side.
//
// Both Anthropic SDKs natively authenticate via `x-api-key`; the
// gateway strips that header and re-signs upstream with its own
// `ANTHROPIC_API_KEY`. Each smoke also injects an `Authorization:
// Bearer <api_key>` header so the gateway-auth cell's workspace-bearer
// check passes — the builtin cell sends the same header and the
// gateway ignores it when auth is not required. For the `dynamic` cell
// the smoke additionally injects
// `nanogateway-dynamic-anthropic_api_key: <api_key>`, which
// `proxy-dynamic.toml` substitutes into the upstream `x-api-key`
// header.

fn anthropic_sdk_cell(language: Language, auth_mode: AuthMode, stream: bool) -> SdkCell<'static> {
    SdkCell {
        language,
        client_module: "anthropic_messages_simple",
        gateway_subpath: "/v1/proxy/anthropic",
        auth_mode,
        stream,
        required_env_vars: &["ANTHROPIC_API_KEY"],
        optional_env_vars: &[],
        // Override the smoke's `Hello`-only default prompt so the response
        // contains the `assert_substring` below.
        client_extra_env: &[(
            "NANOGATEWAY_PROMPT",
            "What is the capital of Japan? Reply in one word.",
        )],
        dynamic_credential_env: Some("ANTHROPIC_API_KEY"),
        dynamic_filter_envs: &[],
        assert_substring: "Tokyo",
    }
}

#[tokio::test]
async fn test_anthropic_sdk_matrix_python_builtin() {
    run_sdk_cell(anthropic_sdk_cell(
        Language::Python,
        AuthMode::Builtin,
        false,
    ))
    .await;
}

#[tokio::test]
async fn test_anthropic_sdk_matrix_python_builtin_stream() {
    run_sdk_cell(anthropic_sdk_cell(
        Language::Python,
        AuthMode::Builtin,
        true,
    ))
    .await;
}

#[tokio::test]
async fn test_anthropic_sdk_matrix_python_gateway_auth() {
    run_sdk_cell(anthropic_sdk_cell(
        Language::Python,
        AuthMode::GatewayAuth,
        false,
    ))
    .await;
}

#[tokio::test]
async fn test_anthropic_sdk_matrix_python_dynamic() {
    run_sdk_cell(anthropic_sdk_cell(
        Language::Python,
        AuthMode::Dynamic,
        false,
    ))
    .await;
}

#[tokio::test]
async fn test_anthropic_sdk_matrix_typescript_builtin() {
    run_sdk_cell(anthropic_sdk_cell(
        Language::TypeScript,
        AuthMode::Builtin,
        false,
    ))
    .await;
}

#[tokio::test]
async fn test_anthropic_sdk_matrix_typescript_builtin_stream() {
    run_sdk_cell(anthropic_sdk_cell(
        Language::TypeScript,
        AuthMode::Builtin,
        true,
    ))
    .await;
}

#[tokio::test]
async fn test_anthropic_sdk_matrix_typescript_gateway_auth() {
    run_sdk_cell(anthropic_sdk_cell(
        Language::TypeScript,
        AuthMode::GatewayAuth,
        false,
    ))
    .await;
}

#[tokio::test]
async fn test_anthropic_sdk_matrix_typescript_dynamic() {
    run_sdk_cell(anthropic_sdk_cell(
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
// Drive the `anthropic_chat_langchain` Python and TypeScript smokes
// through the shared matrix helper. LangChain's `ChatAnthropic` wraps
// the Anthropic SDK, which authenticates upstream via `x-api-key`; the
// gateway strips that header and re-signs with its own
// `ANTHROPIC_API_KEY`. Each smoke also injects an
// `Authorization: Bearer <api_key>` default header so the gateway-auth
// cell's workspace-bearer check passes — the builtin cell sends the
// same header and the gateway ignores it when auth is not required.
// For the `dynamic` cell each smoke additionally injects
// `nanogateway-dynamic-anthropic_api_key`, which `proxy-dynamic.toml`
// substitutes into the upstream `x-api-key` header.

fn anthropic_langchain_cell(
    language: Language,
    auth_mode: AuthMode,
    stream: bool,
) -> SdkCell<'static> {
    SdkCell {
        language,
        client_module: "anthropic_chat_langchain",
        gateway_subpath: "/v1/proxy/anthropic",
        auth_mode,
        stream,
        required_env_vars: &["ANTHROPIC_API_KEY"],
        optional_env_vars: &[],
        // Override the smoke's `Hello`-only default prompt so the response
        // contains the `assert_substring` below.
        client_extra_env: &[(
            "NANOGATEWAY_PROMPT",
            "What is the capital of Japan? Reply in one word.",
        )],
        dynamic_credential_env: Some("ANTHROPIC_API_KEY"),
        dynamic_filter_envs: &[],
        assert_substring: "Tokyo",
    }
}

#[tokio::test]
async fn test_anthropic_langchain_matrix_python_builtin() {
    run_sdk_cell(anthropic_langchain_cell(
        Language::Python,
        AuthMode::Builtin,
        false,
    ))
    .await;
}

#[tokio::test]
async fn test_anthropic_langchain_matrix_python_builtin_stream() {
    run_sdk_cell(anthropic_langchain_cell(
        Language::Python,
        AuthMode::Builtin,
        true,
    ))
    .await;
}

#[tokio::test]
async fn test_anthropic_langchain_matrix_python_gateway_auth() {
    run_sdk_cell(anthropic_langchain_cell(
        Language::Python,
        AuthMode::GatewayAuth,
        false,
    ))
    .await;
}

#[tokio::test]
async fn test_anthropic_langchain_matrix_python_dynamic() {
    run_sdk_cell(anthropic_langchain_cell(
        Language::Python,
        AuthMode::Dynamic,
        false,
    ))
    .await;
}

#[tokio::test]
async fn test_anthropic_langchain_matrix_typescript_builtin() {
    run_sdk_cell(anthropic_langchain_cell(
        Language::TypeScript,
        AuthMode::Builtin,
        false,
    ))
    .await;
}

#[tokio::test]
async fn test_anthropic_langchain_matrix_typescript_builtin_stream() {
    run_sdk_cell(anthropic_langchain_cell(
        Language::TypeScript,
        AuthMode::Builtin,
        true,
    ))
    .await;
}

#[tokio::test]
async fn test_anthropic_langchain_matrix_typescript_gateway_auth() {
    run_sdk_cell(anthropic_langchain_cell(
        Language::TypeScript,
        AuthMode::GatewayAuth,
        false,
    ))
    .await;
}

#[tokio::test]
async fn test_anthropic_langchain_matrix_typescript_dynamic() {
    run_sdk_cell(anthropic_langchain_cell(
        Language::TypeScript,
        AuthMode::Dynamic,
        false,
    ))
    .await;
}

// =============================================================================
// Claude Agent SDK matrix cells
// =============================================================================
//
// Drive the `claude_agent_messages_simple` Python and TypeScript
// smokes through the shared matrix helper. The Claude Agent SDK is a
// control plane that spawns the Claude Code CLI as a subprocess and
// communicates with it via JSON over stdin/stdout —
// `ANTHROPIC_BASE_URL` and the disable-* CLI env vars are forwarded to
// the subprocess via the SDK's `env` option so the CLI routes its API
// calls through the gateway.
//
// Only the `builtin` cells are wired. Two other lanes are intentionally
// not registered:
//
// - `gateway-auth`: omitted because Claude Code authenticates upstream
//   via `x-api-key` (its native scheme), but the gateway's
//   `auth.required = true` mode validates `Authorization: Bearer`
//   headers specifically.
// - `dynamic`: omitted because the Claude Code CLI is opaque to the
//   test harness — there is no supported way to inject the
//   `nanogateway-dynamic-anthropic_api_key` header into the requests
//   the CLI makes.

fn claude_agent_sdk_cell(
    language: Language,
    auth_mode: AuthMode,
    stream: bool,
) -> SdkCell<'static> {
    SdkCell {
        language,
        client_module: "claude_agent_messages_simple",
        gateway_subpath: "/v1/proxy/anthropic",
        auth_mode,
        stream,
        required_env_vars: &["ANTHROPIC_API_KEY"],
        optional_env_vars: &[],
        // Override the smoke's `Hello`-only default prompt so the response
        // contains the `assert_substring` below.
        client_extra_env: &[(
            "NANOGATEWAY_PROMPT",
            "What is the capital of Japan? Reply in one word.",
        )],
        // Claude Agent SDK spawns the Claude Code CLI; the CLI sends
        // `x-api-key` natively and there's no SDK knob to inject a
        // `nanogateway-dynamic-*` header. Dynamic isn't exercised by
        // this cell — the registered tests are `builtin` /
        // `builtin+stream` only.
        dynamic_credential_env: None,
        dynamic_filter_envs: &[],
        assert_substring: "Tokyo",
    }
}

#[tokio::test]
async fn test_claude_agent_sdk_matrix_python_builtin() {
    run_sdk_cell(claude_agent_sdk_cell(
        Language::Python,
        AuthMode::Builtin,
        false,
    ))
    .await;
}

#[tokio::test]
async fn test_claude_agent_sdk_matrix_python_builtin_stream() {
    run_sdk_cell(claude_agent_sdk_cell(
        Language::Python,
        AuthMode::Builtin,
        true,
    ))
    .await;
}

#[tokio::test]
async fn test_claude_agent_sdk_matrix_typescript_builtin() {
    run_sdk_cell(claude_agent_sdk_cell(
        Language::TypeScript,
        AuthMode::Builtin,
        false,
    ))
    .await;
}

#[tokio::test]
async fn test_claude_agent_sdk_matrix_typescript_builtin_stream() {
    run_sdk_cell(claude_agent_sdk_cell(
        Language::TypeScript,
        AuthMode::Builtin,
        true,
    ))
    .await;
}

// =============================================================================
// Vercel AI SDK matrix cells
// =============================================================================
//
// Drive the `anthropic_chat_vercel_ai` TypeScript smoke through the
// shared matrix helper. The Vercel AI SDK's `createAnthropic` factory
// builds a provider pointed at our gateway base URL; the underlying
// Anthropic SDK sends `x-api-key` natively, which the gateway strips
// and re-signs upstream with its own `ANTHROPIC_API_KEY`. The smoke
// also passes `Authorization: Bearer <api_key>` via the factory's
// `headers` option so the gateway-auth cell's workspace-bearer check
// passes — the builtin cell sends the same header and the gateway
// ignores it when auth is not required. In the dynamic cell the smoke
// additionally injects `nanogateway-dynamic-anthropic_api_key`, which
// `proxy-dynamic.toml` substitutes into the upstream `x-api-key`
// header.

fn anthropic_vercel_ai_cell(
    language: Language,
    auth_mode: AuthMode,
    stream: bool,
) -> SdkCell<'static> {
    SdkCell {
        language,
        client_module: "anthropic_chat_vercel_ai",
        gateway_subpath: "/v1/proxy/anthropic/v1",
        auth_mode,
        stream,
        required_env_vars: &["ANTHROPIC_API_KEY"],
        optional_env_vars: &[],
        client_extra_env: &[(
            "NANOGATEWAY_PROMPT",
            "What is the capital of Japan? Reply in one word.",
        )],
        dynamic_credential_env: Some("ANTHROPIC_API_KEY"),
        dynamic_filter_envs: &[],
        assert_substring: "Tokyo",
    }
}

#[tokio::test]
async fn test_anthropic_vercel_ai_matrix_typescript_builtin() {
    run_sdk_cell(anthropic_vercel_ai_cell(
        Language::TypeScript,
        AuthMode::Builtin,
        false,
    ))
    .await;
}

#[tokio::test]
async fn test_anthropic_vercel_ai_matrix_typescript_builtin_stream() {
    run_sdk_cell(anthropic_vercel_ai_cell(
        Language::TypeScript,
        AuthMode::Builtin,
        true,
    ))
    .await;
}

#[tokio::test]
async fn test_anthropic_vercel_ai_matrix_typescript_gateway_auth() {
    run_sdk_cell(anthropic_vercel_ai_cell(
        Language::TypeScript,
        AuthMode::GatewayAuth,
        false,
    ))
    .await;
}

#[tokio::test]
async fn test_anthropic_vercel_ai_matrix_typescript_dynamic() {
    run_sdk_cell(anthropic_vercel_ai_cell(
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
// Drive the `anthropic_chat_mastra` TypeScript smoke through the
// shared matrix helper. Mastra is a TypeScript-only agent framework
// that wraps the Vercel AI SDK underneath, so the on-the-wire shape
// is identical to the `anthropic_chat_vercel_ai` cells — the
// Anthropic SDK sends `x-api-key`, the gateway strips and re-signs,
// and the smoke passes `Authorization: Bearer <api_key>` via the
// factory's `headers` option for the gateway-auth cell. In the
// dynamic cell the client additionally injects
// `nanogateway-dynamic-anthropic_api_key`, which `proxy-dynamic.toml`
// substitutes into the upstream `x-api-key` header.

fn anthropic_mastra_cell(
    language: Language,
    auth_mode: AuthMode,
    stream: bool,
) -> SdkCell<'static> {
    SdkCell {
        language,
        client_module: "anthropic_chat_mastra",
        gateway_subpath: "/v1/proxy/anthropic/v1",
        auth_mode,
        stream,
        required_env_vars: &["ANTHROPIC_API_KEY"],
        optional_env_vars: &[],
        client_extra_env: &[(
            "NANOGATEWAY_PROMPT",
            "What is the capital of Japan? Reply in one word.",
        )],
        dynamic_credential_env: Some("ANTHROPIC_API_KEY"),
        dynamic_filter_envs: &[],
        assert_substring: "Tokyo",
    }
}

#[tokio::test]
async fn test_anthropic_mastra_matrix_typescript_builtin() {
    run_sdk_cell(anthropic_mastra_cell(
        Language::TypeScript,
        AuthMode::Builtin,
        false,
    ))
    .await;
}

#[tokio::test]
async fn test_anthropic_mastra_matrix_typescript_builtin_stream() {
    run_sdk_cell(anthropic_mastra_cell(
        Language::TypeScript,
        AuthMode::Builtin,
        true,
    ))
    .await;
}

#[tokio::test]
async fn test_anthropic_mastra_matrix_typescript_gateway_auth() {
    run_sdk_cell(anthropic_mastra_cell(
        Language::TypeScript,
        AuthMode::GatewayAuth,
        false,
    ))
    .await;
}

#[tokio::test]
async fn test_anthropic_mastra_matrix_typescript_dynamic() {
    run_sdk_cell(anthropic_mastra_cell(
        Language::TypeScript,
        AuthMode::Dynamic,
        false,
    ))
    .await;
}
