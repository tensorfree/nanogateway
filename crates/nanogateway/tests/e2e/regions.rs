use super::helpers::{start_gateway, write_config};

/// AWS credential whose resolver only needs `AWS_ACCESS_KEY_ID` and
/// `AWS_SECRET_ACCESS_KEY` to be set at startup. The region is a literal
/// (`us-west-1` by default below) so resolution never touches the AWS SDK.
fn aws_provider_block(region: &str) -> String {
    format!(
        r#"
        [providers.aws_bedrock]
        credential = {{ type = "aws", access_key_id = "env::AWS_ACCESS_KEY_ID", secret_access_key = "env::AWS_SECRET_ACCESS_KEY", region = "{region}", service_name = "bedrock", service_subdomain = "bedrock-runtime" }}
        "#
    )
}

const FAKE_AWS_ENV: &[(&str, &str)] = &[
    ("AWS_ACCESS_KEY_ID", "AKIAIOSFODNN7EXAMPLE"),
    (
        "AWS_SECRET_ACCESS_KEY",
        "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
    ),
];

#[tokio::test]
async fn test_region_denylist_blocks_aws_request() {
    let tmp = write_config(&format!(
        r#"
        {aws}
        region_denylist = ["us-west-1"]
        "#,
        aws = aws_provider_block("us-west-1"),
    ));

    let gw = start_gateway(Some(tmp.path()), FAKE_AWS_ENV.to_vec());

    let resp = crate::helpers::http_client()
        .post(gw.url("/aws_bedrock/model/foo/converse"))
        .header("Content-Type", "application/json")
        .body("{}")
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 403);
    let body = resp.text().await.expect("read body");
    assert!(
        body.contains("region not allowed: us-west-1"),
        "body: {body}"
    );
}

#[tokio::test]
async fn test_region_allowlist_blocks_unlisted_aws_region() {
    let tmp = write_config(&format!(
        r#"
        {aws}
        region_allowlist = ["us-east-1"]
        "#,
        aws = aws_provider_block("us-west-1"),
    ));

    let gw = start_gateway(Some(tmp.path()), FAKE_AWS_ENV.to_vec());

    let resp = crate::helpers::http_client()
        .post(gw.url("/aws_bedrock/model/foo/converse"))
        .header("Content-Type", "application/json")
        .body("{}")
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 403);
    let body = resp.text().await.expect("read body");
    assert!(
        body.contains("region not allowed: us-west-1"),
        "body: {body}"
    );
}

#[tokio::test]
async fn test_region_regex_denylist_matches() {
    let tmp = write_config(&format!(
        r#"
        {aws}
        region_denylist = ["regex::^us-west-.*"]
        "#,
        aws = aws_provider_block("us-west-2"),
    ));

    let gw = start_gateway(Some(tmp.path()), FAKE_AWS_ENV.to_vec());

    let resp = crate::helpers::http_client()
        .post(gw.url("/aws_bedrock/model/foo/converse"))
        .header("Content-Type", "application/json")
        .body("{}")
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 403);
}

#[tokio::test]
async fn test_region_denylist_overrides_allowlist() {
    let tmp = write_config(&format!(
        r#"
        {aws}
        region_allowlist = ["us-east-1", "us-west-1"]
        region_denylist = ["us-west-1"]
        "#,
        aws = aws_provider_block("us-west-1"),
    ));

    let gw = start_gateway(Some(tmp.path()), FAKE_AWS_ENV.to_vec());

    let resp = crate::helpers::http_client()
        .post(gw.url("/aws_bedrock/model/foo/converse"))
        .header("Content-Type", "application/json")
        .body("{}")
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 403);
}
