use super::helpers::{start_gateway, start_mock_upstream, write_mock_provider_config};

#[tokio::test]
async fn test_unknown_provider_returns_404() {
    let gw = start_gateway(None, vec![]);

    let resp = reqwest::Client::new()
        .get(gw.url("/unknown_provider/v1/chat/completions"))
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 404);
    let body = resp.text().await.expect("read body");
    assert!(body.contains("unknown provider"), "body: {body}");
}

#[tokio::test]
async fn test_empty_path_returns_400() {
    let gw = start_gateway(None, vec![]);

    let resp = reqwest::Client::new()
        .get(gw.url("/"))
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 400);
}

#[tokio::test]
async fn test_valid_provider_forwards_request() {
    let api_key = std::env::var("OPENAI_API_KEY").expect("`OPENAI_API_KEY` must be set");
    let gw = start_gateway(None, vec![("OPENAI_API_KEY", &api_key)]);

    let resp = reqwest::Client::new()
        .get(gw.url("/openai/v1/models"))
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
}

#[tokio::test]
async fn test_custom_provider_from_config() {
    let mock_port = start_mock_upstream();
    let tmp = write_mock_provider_config(mock_port);

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = reqwest::Client::new()
        .get(gw.url("/mock/health"))
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(body["status"], "ok");
}

#[tokio::test]
async fn test_query_string_preserved() {
    let mock_port = start_mock_upstream();
    let tmp = write_mock_provider_config(mock_port);

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = reqwest::Client::new()
        .get(gw.url("/mock/echo?foo=bar&baz=123"))
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(body["args"]["foo"], "bar");
    assert_eq!(body["args"]["baz"], "123");
}

#[tokio::test]
async fn test_query_string_on_bare_provider_path() {
    let mock_port = start_mock_upstream();
    let tmp = write_mock_provider_config(mock_port);

    let gw = start_gateway(Some(tmp.path()), vec![]);

    let resp = reqwest::Client::new()
        .get(gw.url("/mock?foo=bar"))
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("parse json");
    assert_eq!(body["args"]["foo"], "bar");
}
