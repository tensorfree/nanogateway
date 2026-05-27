use super::helpers::{start_gateway, write_config};

/// AWS credential whose resolver only needs `AWS_ACCESS_KEY_ID` and
/// `AWS_SECRET_ACCESS_KEY` to be set at startup. The region is **not**
/// configured here — it is parsed per-request from the SigV4
/// `Authorization` header by the gateway.
const AWS_PROVIDER_BLOCK: &str = r#"
    [providers.aws_bedrock]
    credentials = [{ type = "aws", access_key_id = "env::AWS_ACCESS_KEY_ID", secret_access_key = "env::AWS_SECRET_ACCESS_KEY", service_name = "bedrock", service_subdomain = "bedrock-runtime" }]
"#;

const FAKE_AWS_ENV: &[(&str, &str)] = &[
    ("AWS_ACCESS_KEY_ID", "AKIAIOSFODNN7EXAMPLE"),
    (
        "AWS_SECRET_ACCESS_KEY",
        "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
    ),
];

/// Returns a syntactically valid SigV4 `Authorization` header advertising
/// the given region. The gateway only parses the credential scope for the
/// region; the actual signature is discarded because the gateway re-signs
/// upstream with its own credentials.
fn sigv4_header(region: &str) -> String {
    format!(
        "AWS4-HMAC-SHA256 \
         Credential=AKIAFAKEKEY/20250101/{region}/bedrock/aws4_request, \
         SignedHeaders=host, Signature=ignored"
    )
}

#[tokio::test]
async fn test_region_denylist_blocks_aws_request() {
    let tmp = write_config(&format!(
        r#"
        {AWS_PROVIDER_BLOCK}
        region_denylist = ["us-west-1"]
        "#,
    ));

    let gw = start_gateway(Some(tmp.path()), FAKE_AWS_ENV.to_vec());

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/proxy/aws_bedrock/model/foo/converse"))
        .header("Content-Type", "application/json")
        .header("Authorization", sigv4_header("us-west-1"))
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
        {AWS_PROVIDER_BLOCK}
        region_allowlist = ["us-east-1"]
        "#,
    ));

    let gw = start_gateway(Some(tmp.path()), FAKE_AWS_ENV.to_vec());

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/proxy/aws_bedrock/model/foo/converse"))
        .header("Content-Type", "application/json")
        .header("Authorization", sigv4_header("us-west-1"))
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
        {AWS_PROVIDER_BLOCK}
        region_denylist = ["regex::^us-west-.*"]
        "#,
    ));

    let gw = start_gateway(Some(tmp.path()), FAKE_AWS_ENV.to_vec());

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/proxy/aws_bedrock/model/foo/converse"))
        .header("Content-Type", "application/json")
        .header("Authorization", sigv4_header("us-west-2"))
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
        {AWS_PROVIDER_BLOCK}
        region_allowlist = ["us-east-1", "us-west-1"]
        region_denylist = ["us-west-1"]
        "#,
    ));

    let gw = start_gateway(Some(tmp.path()), FAKE_AWS_ENV.to_vec());

    let resp = crate::helpers::http_client()
        .post(gw.url("/v1/proxy/aws_bedrock/model/foo/converse"))
        .header("Content-Type", "application/json")
        .header("Authorization", sigv4_header("us-west-1"))
        .body("{}")
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 403);
}
