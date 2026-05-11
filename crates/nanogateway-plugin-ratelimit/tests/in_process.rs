//! End-to-end test running the rate-limit plugin through the real
//! [`plugin_chain_middleware`] via [`nanogateway_plugin::test_support`].
//! Mirrors the unit-test scenarios in `src/plugin.rs` but exercises the
//! full axum stack (request body capture, identity extraction from
//! extensions, response building), proving the harness lets plugin
//! authors test against the same middleware code path the gateway uses.

#![expect(clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use http::{Method, StatusCode};
use nanogateway_plugin::test_support::{TestGateway, request_as};
use nanogateway_plugin::{CelEvaluator, Identity};
use nanogateway_plugin_ratelimit::{
    ExceededAction, FailMode, RateLimitConfig, RateLimitPlugin, RuleConfig,
};

fn build_plugin(limit: &str) -> Arc<RateLimitPlugin> {
    let cel = CelEvaluator::new();
    let plugin = RateLimitPlugin::from_config(
        "ratelimit.in_process",
        RateLimitConfig {
            fail_mode: FailMode::FailOpen,
            rules: vec![RuleConfig {
                name: "per_user".to_owned(),
                scope_key: "identity.user_id".to_owned(),
                applies_when: None,
                window: Duration::from_secs(60),
                limit: limit.to_owned(),
                cost_function: None,
                on_exceeded: ExceededAction::Block,
            }],
        },
        &cel,
    )
    .expect("rule compiles");
    Arc::new(plugin)
}

fn alice() -> Identity {
    Identity {
        user_id: Some("alice".to_owned()),
        ..Default::default()
    }
}

#[tokio::test]
async fn limit_two_allows_two_then_rejects() {
    let gateway = TestGateway::builder().plugin(build_plugin("2")).build();

    // Two requests under the limit → echoed by the upstream handler.
    for i in 1..=2 {
        let resp = gateway
            .send(request_as(alice(), Method::POST, "/v1/messages"))
            .await;
        assert_eq!(resp.status, StatusCode::OK, "request {i} should pass");
        assert!(
            resp.body_str().contains("/v1/messages"),
            "request {i} body should be echoed by upstream"
        );
    }

    // Third request crosses the limit → plugin short-circuits with 429
    // before the upstream handler runs.
    let resp = gateway
        .send(request_as(alice(), Method::POST, "/v1/messages"))
        .await;
    assert_eq!(resp.status, StatusCode::TOO_MANY_REQUESTS);
    // The body should mention the rule that fired; this is part of the
    // plugin's user-visible contract.
    assert!(
        resp.body_str().to_lowercase().contains("per_user")
            || resp.body_str().to_lowercase().contains("rate"),
        "rejection body should describe why: {}",
        resp.body_str()
    );
}

#[tokio::test]
async fn limits_isolate_per_identity() {
    let gateway = TestGateway::builder().plugin(build_plugin("1")).build();

    // Each user gets their own counter — alice's overflow doesn't block bob.
    let alice_first = gateway
        .send(request_as(alice(), Method::POST, "/v1/messages"))
        .await;
    assert_eq!(alice_first.status, StatusCode::OK);

    let alice_second = gateway
        .send(request_as(alice(), Method::POST, "/v1/messages"))
        .await;
    assert_eq!(alice_second.status, StatusCode::TOO_MANY_REQUESTS);

    let bob = Identity {
        user_id: Some("bob".to_owned()),
        ..Default::default()
    };
    let bob_first = gateway
        .send(request_as(bob, Method::POST, "/v1/messages"))
        .await;
    assert_eq!(
        bob_first.status,
        StatusCode::OK,
        "bob has his own counter; alice's overflow shouldn't block him"
    );
}

#[tokio::test]
async fn empty_chain_passes_everything_through() {
    // Sanity check on the harness itself: no plugins → every request
    // reaches the upstream echo handler.
    let gateway = TestGateway::builder().build();

    let resp = gateway
        .send(request_as(alice(), Method::GET, "/v1/anything"))
        .await;
    assert_eq!(resp.status, StatusCode::OK);
    assert!(resp.body_str().contains("/v1/anything"));
}
