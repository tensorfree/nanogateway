use super::helpers::{start_gateway, start_mock_upstream, write_config};

// --- OpenAI Chat Completions (`openai_v1_chat_completions`) ---

#[tokio::test]
async fn test_chat_completions_model_allowed_by_default() {
    let mock_port = start_mock_upstream();
    let tmp = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        special_routes = [{{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }}]
        "#
    ));
    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "gpt-4o"}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
}

#[tokio::test]
async fn test_chat_completions_model_denied_by_denylist() {
    let mock_port = start_mock_upstream();
    let tmp = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        special_routes = [{{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }}]
        model_denylist = ["gpt-6"]
        "#
    ));
    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "gpt-6"}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 403);
    let body = resp.text().await.expect("read body");
    assert!(body.contains("model not allowed"), "body: {body}");
}

#[tokio::test]
async fn test_chat_completions_model_allowed_when_not_in_denylist() {
    let mock_port = start_mock_upstream();
    let tmp = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        special_routes = [{{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }}]
        model_denylist = ["gpt-6"]
        "#
    ));
    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "gpt-4o"}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
}

#[tokio::test]
async fn test_chat_completions_model_restricted_by_allowlist() {
    let mock_port = start_mock_upstream();
    let tmp = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        special_routes = [{{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }}]
        model_allowlist = ["gpt-4o", "gpt-4o-mini"]
        "#
    ));
    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "gpt-4o"}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "gpt-3.5-turbo"}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 403);
}

#[tokio::test]
async fn test_chat_completions_model_regex_denylist() {
    let mock_port = start_mock_upstream();
    let tmp = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        special_routes = [{{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }}]
        model_denylist = ["regex::.*-preview$"]
        "#
    ));
    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "gpt-5-preview"}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 403);

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "gpt-4o"}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
}

#[tokio::test]
async fn test_chat_completions_missing_model() {
    let mock_port = start_mock_upstream();
    let tmp = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        special_routes = [{{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }}]
        model_denylist = ["gpt-6"]
        "#
    ));
    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"messages": []}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 400);
}

#[tokio::test]
async fn test_chat_completions_invalid_json() {
    let mock_port = start_mock_upstream();
    let tmp = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        special_routes = [{{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }}]
        model_denylist = ["gpt-6"]
        "#
    ));
    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body("not json")
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 400);
}

#[tokio::test]
async fn test_chat_completions_skipped_for_non_special_route() {
    let mock_port = start_mock_upstream();
    let tmp = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        special_routes = [{{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }}]
        model_allowlist = ["gpt-4o"]
        "#
    ));
    let gw = start_gateway(Some(tmp.path()), vec![]);

    // `/health` is not a special route — model check should NOT apply
    let resp = crate::helpers::http_client()
        .get(gw.url("/mock/health"))
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
}

#[tokio::test]
async fn test_chat_completions_denylist_overrides_allowlist() {
    let mock_port = start_mock_upstream();
    let tmp = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        special_routes = [{{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }}]
        model_allowlist = ["gpt-4o", "gpt-6"]
        model_denylist = ["gpt-6"]
        "#
    ));
    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "gpt-6"}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 403);

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "gpt-4o"}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
}

#[tokio::test]
async fn test_chat_completions_regex_allowlist() {
    let mock_port = start_mock_upstream();
    let tmp = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        special_routes = [{{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }}]
        model_allowlist = ["regex::^gpt-4"]
        "#
    ));
    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "gpt-4o"}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "gpt-3.5-turbo"}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 403);
}

#[tokio::test]
async fn test_chat_completions_empty_allowlist_denies_all() {
    let mock_port = start_mock_upstream();
    let tmp = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        special_routes = [{{ type = "openai_v1_chat_completions", route = "/v1/chat/completions" }}]
        model_allowlist = []
        "#
    ));
    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "gpt-4o"}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 403);
}

// --- OpenAI Responses (`openai_v1_responses`) ---

#[tokio::test]
async fn test_responses_model_denylist() {
    let mock_port = start_mock_upstream();
    let tmp = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        special_routes = [{{ type = "openai_v1_responses", route = "/v1/responses" }}]
        model_denylist = ["gpt-6"]
        "#
    ));
    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1/responses"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "gpt-6"}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 403);

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1/responses"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "gpt-4o"}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
}

// --- Anthropic Messages (`anthropic_v1_messages`) ---

#[tokio::test]
async fn test_messages_model_denylist() {
    let mock_port = start_mock_upstream();
    let tmp = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        special_routes = [{{ type = "anthropic_v1_messages", route = "/v1/messages" }}]
        model_denylist = ["claude-opus-4-6"]
        "#
    ));
    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1/messages"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "claude-opus-4-6"}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 403);

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1/messages"))
        .header("Content-Type", "application/json")
        .body(r#"{"model": "claude-sonnet-4-20250514"}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
}

// --- Google generateContent (`google_v1beta_models_generate_content`) ---

#[tokio::test]
async fn test_google_generate_content_model_denied() {
    let mock_port = start_mock_upstream();
    let tmp = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        special_routes = [{{ type = "google_v1beta_models_generate_content", route = "regex::/v1beta/models/([^/:]+):generateContent" }}]
        model_denylist = ["gemini-2.5-flash"]
        "#
    ));
    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1beta/models/gemini-2.5-flash:generateContent"))
        .header("Content-Type", "application/json")
        .body(r#"{"contents": []}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 403);

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1beta/models/gemini-2.5-pro:generateContent"))
        .header("Content-Type", "application/json")
        .body(r#"{"contents": []}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
}

#[tokio::test]
async fn test_google_generate_content_model_allowlist() {
    let mock_port = start_mock_upstream();
    let tmp = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        special_routes = [{{ type = "google_v1beta_models_generate_content", route = "regex::/v1beta/models/([^/:]+):generateContent" }}]
        model_allowlist = ["gemini-2.5-pro"]
        "#
    ));
    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1beta/models/gemini-2.5-pro:generateContent"))
        .header("Content-Type", "application/json")
        .body(r#"{"contents": []}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1beta/models/gemini-2.5-flash:generateContent"))
        .header("Content-Type", "application/json")
        .body(r#"{"contents": []}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 403);
}

// --- Google streamGenerateContent (`google_v1beta_models_stream_generate_content`) ---

#[tokio::test]
async fn test_google_stream_generate_content_model_denied() {
    let mock_port = start_mock_upstream();
    let tmp = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        special_routes = [{{ type = "google_v1beta_models_stream_generate_content", route = "regex::/v1beta/models/([^/:]+):streamGenerateContent" }}]
        model_denylist = ["gemini-2.5-flash"]
        "#
    ));
    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1beta/models/gemini-2.5-flash:streamGenerateContent"))
        .header("Content-Type", "application/json")
        .body(r#"{"contents": []}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 403);

    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1beta/models/gemini-2.5-pro:streamGenerateContent"))
        .header("Content-Type", "application/json")
        .body(r#"{"contents": []}"#)
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
}

#[tokio::test]
async fn test_google_no_body_buffering_needed() {
    // Google routes extract model from URL, not body. Non-JSON body should not cause errors.
    let mock_port = start_mock_upstream();
    let tmp = write_config(&format!(
        r#"
        [providers.mock]
        hostname = "127.0.0.1:{mock_port}"
        use_tls = false
        special_routes = [{{ type = "google_v1beta_models_generate_content", route = "regex::/v1beta/models/([^/:]+):generateContent" }}]
        model_denylist = ["gemini-2.5-flash"]
        "#
    ));
    let gw = start_gateway(Some(tmp.path()), vec![]);

    // Allowed model with non-JSON body — should pass through (no body parsing needed).
    let resp = crate::helpers::http_client()
        .post(gw.url("/mock/v1beta/models/gemini-2.5-pro:generateContent"))
        .body("not json at all")
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 200);
}
