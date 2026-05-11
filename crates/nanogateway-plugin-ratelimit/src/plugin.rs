//! [`RateLimitPlugin`] — atomic-counter rate limiter with CEL-driven
//! policy. Implements the [`nanogateway_plugin::Plugin`] trait at
//! [`nanogateway_plugin::Phase::PostAuth`].

use async_trait::async_trait;
use http::{HeaderName, HeaderValue, StatusCode};
use nanogateway_plugin::{
    CelEvaluator, CelValue, Decision, Phase, Plugin, RequestCtx, ResponseBody, StateError,
};

use crate::config::{ExceededAction, FailMode, RateLimitConfig};
use crate::rule::{CompiledRule, RuleCompileError};

/// `Phase`s this plugin participates in. Static slice so `phases()` can
/// return a borrow without allocating per call.
const PHASES: &[Phase] = &[Phase::PostAuth];

pub struct RateLimitPlugin {
    id: String,
    rules: Vec<CompiledRule>,
    fail_mode: FailMode,
}

#[derive(Debug, thiserror::Error)]
pub enum RateLimitPluginError {
    #[error(transparent)]
    Compile(#[from] RuleCompileError),
}

impl RateLimitPlugin {
    /// Compile every rule in the config at construction time, so the
    /// request path never touches the CEL parser.
    pub fn from_config(
        id: impl Into<String>,
        config: RateLimitConfig,
        cel: &CelEvaluator,
    ) -> Result<Self, RateLimitPluginError> {
        let rules = config
            .rules
            .into_iter()
            .map(|r| CompiledRule::compile(cel, r))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            id: id.into(),
            rules,
            fail_mode: config.fail_mode,
        })
    }

    pub fn num_rules(&self) -> usize {
        self.rules.len()
    }
}

#[async_trait]
impl Plugin for RateLimitPlugin {
    fn id(&self) -> &str {
        &self.id
    }

    fn phases(&self) -> &[Phase] {
        PHASES
    }

    async fn on_request(&self, ctx: &mut RequestCtx, _phase: Phase) -> Decision {
        for rule in &self.rules {
            match evaluate_rule(rule, ctx, self.fail_mode).await {
                RuleOutcome::Continue => continue,
                RuleOutcome::Reject(decision) => return decision,
            }
        }
        Decision::Continue
    }
}

enum RuleOutcome {
    Continue,
    Reject(Decision),
}

async fn evaluate_rule(
    rule: &CompiledRule,
    ctx: &mut RequestCtx,
    fail_mode: FailMode,
) -> RuleOutcome {
    // 1. applies_when filter
    if let Some(applies_when) = &rule.applies_when {
        let eval_ctx = ctx.eval_context();
        match ctx.cel.evaluate(applies_when, &eval_ctx) {
            Ok(CelValue::Bool(true)) => {}
            Ok(CelValue::Bool(false)) => return RuleOutcome::Continue,
            Ok(other) => {
                tracing::warn!(
                    rule = %rule.name,
                    "applies_when returned non-bool {other:?}; skipping rule"
                );
                return RuleOutcome::Continue;
            }
            Err(err) => {
                tracing::warn!(rule = %rule.name, error = %err, "applies_when evaluation failed; skipping rule");
                return RuleOutcome::Continue;
            }
        }
    }

    // 2. scope key
    let key = {
        let eval_ctx = ctx.eval_context();
        match ctx.cel.evaluate(&rule.scope_key, &eval_ctx) {
            Ok(CelValue::String(s)) => (*s).clone(),
            Ok(other) => {
                tracing::warn!(
                    rule = %rule.name,
                    "scope_key returned non-string {other:?}; skipping rule"
                );
                return RuleOutcome::Continue;
            }
            Err(err) => {
                tracing::warn!(rule = %rule.name, error = %err, "scope_key evaluation failed; skipping rule");
                return RuleOutcome::Continue;
            }
        }
    };

    // 3. cost
    let cost = match &rule.cost_function {
        Some(expr) => {
            let eval_ctx = ctx.eval_context();
            match ctx.cel.evaluate(expr, &eval_ctx) {
                Ok(CelValue::Int(n)) => n,
                Ok(CelValue::UInt(n)) => i64::try_from(n).unwrap_or(i64::MAX),
                Ok(other) => {
                    tracing::warn!(
                        rule = %rule.name,
                        "cost_function returned non-int {other:?}; defaulting to 1"
                    );
                    1
                }
                Err(err) => {
                    tracing::warn!(rule = %rule.name, error = %err, "cost_function evaluation failed; defaulting to 1");
                    1
                }
            }
        }
        None => 1,
    };

    // 4. atomic increment
    let storage_key = format!("rl:{}:{}", rule.name, key);
    let current = match ctx
        .state_backend
        .incr_by(&storage_key, cost, rule.window)
        .await
    {
        Ok(c) => c,
        Err(StateError::Unavailable(msg)) => {
            tracing::error!(
                rule = %rule.name,
                error = %msg,
                "rate-limit backend unavailable"
            );
            return match fail_mode {
                FailMode::FailOpen => RuleOutcome::Continue,
                FailMode::FailClosed => RuleOutcome::Reject(Decision::Respond {
                    status: StatusCode::SERVICE_UNAVAILABLE,
                    headers: Vec::new(),
                    body: ResponseBody::Buffered(bytes::Bytes::from_static(
                        b"rate-limit backend unavailable",
                    )),
                }),
            };
        }
        Err(err) => {
            tracing::error!(rule = %rule.name, error = %err, "rate-limit error");
            return RuleOutcome::Continue;
        }
    };

    // 5. evaluate limit (with `state.count` populated)
    let limit = {
        let mut eval_ctx = ctx.eval_context();
        eval_ctx
            .state
            .insert("count".to_owned(), CelValue::Int(current));
        match ctx.cel.evaluate(&rule.limit, &eval_ctx) {
            Ok(CelValue::Int(n)) => n,
            Ok(CelValue::UInt(n)) => i64::try_from(n).unwrap_or(i64::MAX),
            Ok(other) => {
                tracing::warn!(
                    rule = %rule.name,
                    "limit returned non-int {other:?}; skipping rule"
                );
                return RuleOutcome::Continue;
            }
            Err(err) => {
                tracing::warn!(rule = %rule.name, error = %err, "limit evaluation failed; skipping rule");
                return RuleOutcome::Continue;
            }
        }
    };

    // 6. compare & act
    if current <= limit {
        return RuleOutcome::Continue;
    }

    match rule.on_exceeded {
        ExceededAction::Block => RuleOutcome::Reject(Decision::Respond {
            status: StatusCode::TOO_MANY_REQUESTS,
            headers: rate_limit_headers(limit, current, rule.window),
            body: ResponseBody::Buffered(bytes::Bytes::from(format!(
                "Rate limit exceeded: {}",
                rule.name
            ))),
        }),
        ExceededAction::Log => {
            tracing::info!(
                rule = %rule.name,
                key = %key,
                current = current,
                limit = limit,
                "rate limit exceeded (log-only)"
            );
            RuleOutcome::Continue
        }
    }
}

fn rate_limit_headers(
    limit: i64,
    current: i64,
    window: std::time::Duration,
) -> Vec<(HeaderName, HeaderValue)> {
    let mut out = Vec::with_capacity(3);
    if let Ok(v) = HeaderValue::from_str(&limit.to_string()) {
        out.push((HeaderName::from_static("x-ratelimit-limit"), v));
    }
    let remaining = (limit - current).max(0);
    if let Ok(v) = HeaderValue::from_str(&remaining.to_string()) {
        out.push((HeaderName::from_static("x-ratelimit-remaining"), v));
    }
    if let Ok(v) = HeaderValue::from_str(&window.as_secs().to_string()) {
        out.push((HeaderName::from_static("retry-after"), v));
    }
    out
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use http::{HeaderMap, Method};
    use nanogateway_plugin::{
        CelEvaluator, Identity, InMemoryStateBackend, Phase, RequestCtx, RequestSnapshot,
        StateBackend, TagMap,
    };

    use super::*;
    use crate::config::{ExceededAction, FailMode, RateLimitConfig, RuleConfig};

    fn make_ctx(
        cel: Arc<CelEvaluator>,
        backend: Arc<dyn StateBackend>,
        user_id: &str,
        path: &str,
        method: &Method,
        headers: &HeaderMap,
    ) -> RequestCtx {
        RequestCtx {
            identity: Identity {
                user_id: Some(user_id.to_owned()),
                ..Default::default()
            },
            request: RequestSnapshot {
                method: method.clone(),
                path: path.to_owned(),
                headers: headers.clone(),
                body: None,
            },
            tags: TagMap::new(),
            state_backend: backend,
            cel,
            pending_extensions: http::Extensions::new(),
        }
    }

    fn make_plugin(cel: &CelEvaluator) -> RateLimitPlugin {
        RateLimitPlugin::from_config(
            "ratelimit.test",
            RateLimitConfig {
                fail_mode: FailMode::FailOpen,
                rules: vec![RuleConfig {
                    name: "per_user".to_owned(),
                    scope_key: "identity.user_id".to_owned(),
                    applies_when: None,
                    window: Duration::from_secs(60),
                    limit: "3".to_owned(),
                    cost_function: None,
                    on_exceeded: ExceededAction::Block,
                }],
            },
            cel,
        )
        .expect("rule compiles")
    }

    #[tokio::test]
    async fn allows_until_limit_then_rejects() {
        let cel = Arc::new(CelEvaluator::new());
        let backend: Arc<dyn StateBackend> = Arc::new(InMemoryStateBackend::new());
        let plugin = make_plugin(&cel);
        let method = Method::POST;
        let headers = HeaderMap::new();

        for i in 1..=3 {
            let mut ctx = make_ctx(
                Arc::clone(&cel),
                Arc::clone(&backend),
                "alice",
                "/v1/messages",
                &method,
                &headers,
            );
            match plugin.on_request(&mut ctx, Phase::PostAuth).await {
                Decision::Continue => {}
                other => panic!("request {i} unexpectedly rejected: {other:?}"),
            }
        }

        // Fourth request crosses the limit.
        let mut ctx = make_ctx(
            Arc::clone(&cel),
            Arc::clone(&backend),
            "alice",
            "/v1/messages",
            &method,
            &headers,
        );
        match plugin.on_request(&mut ctx, Phase::PostAuth).await {
            Decision::Respond {
                status,
                body,
                headers,
            } => {
                assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
                let body_bytes = match body {
                    nanogateway_plugin::ResponseBody::Buffered(b) => b,
                    nanogateway_plugin::ResponseBody::Stream(_) => {
                        panic!("expected buffered body, got stream")
                    }
                };
                let body_str = std::str::from_utf8(&body_bytes).expect("body is UTF-8");
                assert!(body_str.contains("per_user"));
                assert!(
                    headers
                        .iter()
                        .any(|(k, _)| k.as_str() == "x-ratelimit-limit")
                );
            }
            other => panic!("expected reject, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn limits_are_per_scope_key() {
        // Two different users on the same rule each get their own counter.
        let cel = Arc::new(CelEvaluator::new());
        let backend: Arc<dyn StateBackend> = Arc::new(InMemoryStateBackend::new());
        let plugin = make_plugin(&cel);
        let method = Method::POST;
        let headers = HeaderMap::new();

        for user in ["alice", "bob"] {
            for i in 1..=3 {
                let mut ctx = make_ctx(
                    Arc::clone(&cel),
                    Arc::clone(&backend),
                    user,
                    "/v1/messages",
                    &method,
                    &headers,
                );
                let decision = plugin.on_request(&mut ctx, Phase::PostAuth).await;
                assert!(
                    matches!(decision, Decision::Continue),
                    "user {user} request {i} unexpectedly rejected"
                );
            }
        }
    }

    #[tokio::test]
    async fn applies_when_skips_unmatched_requests() {
        // Rule only applies to /v1/messages — /v1/responses requests are
        // unaffected even at request 100.
        let cel = Arc::new(CelEvaluator::new());
        let backend: Arc<dyn StateBackend> = Arc::new(InMemoryStateBackend::new());
        let plugin = RateLimitPlugin::from_config(
            "ratelimit.test",
            RateLimitConfig {
                fail_mode: FailMode::FailOpen,
                rules: vec![RuleConfig {
                    name: "messages_only".to_owned(),
                    scope_key: "identity.user_id".to_owned(),
                    applies_when: Some("request.path == \"/v1/messages\"".to_owned()),
                    window: Duration::from_secs(60),
                    limit: "1".to_owned(),
                    cost_function: None,
                    on_exceeded: ExceededAction::Block,
                }],
            },
            &cel,
        )
        .expect("rule compiles");

        let method = Method::POST;
        let headers = HeaderMap::new();

        // 100 calls to /v1/responses all pass — rule doesn't apply.
        for _ in 0..100 {
            let mut ctx = make_ctx(
                Arc::clone(&cel),
                Arc::clone(&backend),
                "alice",
                "/v1/responses",
                &method,
                &headers,
            );
            assert!(matches!(
                plugin.on_request(&mut ctx, Phase::PostAuth).await,
                Decision::Continue
            ));
        }

        // First /v1/messages call passes; second is rejected (limit = 1).
        let mut first = make_ctx(
            Arc::clone(&cel),
            Arc::clone(&backend),
            "alice",
            "/v1/messages",
            &method,
            &headers,
        );
        assert!(matches!(
            plugin.on_request(&mut first, Phase::PostAuth).await,
            Decision::Continue
        ));
        let mut second = make_ctx(
            Arc::clone(&cel),
            Arc::clone(&backend),
            "alice",
            "/v1/messages",
            &method,
            &headers,
        );
        assert!(matches!(
            plugin.on_request(&mut second, Phase::PostAuth).await,
            Decision::Respond { .. }
        ));
    }

    /// CEL ternary in the `limit` expression: free-tier callers get a
    /// stricter cap than pro-tier callers, expressed as one rule rather
    /// than N. Counters are isolated per user (scope key = `user_id`),
    /// so the tier-specific limit applies independently per caller.
    #[tokio::test]
    async fn tier_aware_limits_via_cel_ternary() {
        let cel = Arc::new(CelEvaluator::new());
        let backend: Arc<dyn StateBackend> = Arc::new(InMemoryStateBackend::new());
        let plugin = RateLimitPlugin::from_config(
            "ratelimit.test",
            RateLimitConfig {
                fail_mode: FailMode::FailOpen,
                rules: vec![RuleConfig {
                    name: "tiered".to_owned(),
                    scope_key: "identity.user_id".to_owned(),
                    applies_when: None,
                    window: Duration::from_secs(60),
                    limit: r#"identity.tier == "pro" ? 5 : 2"#.to_owned(),
                    cost_function: None,
                    on_exceeded: ExceededAction::Block,
                }],
            },
            &cel,
        )
        .expect("rule compiles");
        let method = Method::POST;
        let headers = HeaderMap::new();

        // Free-tier: 2 requests allowed, 3rd rejected.
        for i in 1..=2 {
            let mut ctx = RequestCtx {
                identity: Identity {
                    user_id: Some("alice".to_owned()),
                    tier: Some("free".to_owned()),
                    ..Default::default()
                },
                request: RequestSnapshot {
                    method: method.clone(),
                    path: "/v1/messages".to_owned(),
                    headers: headers.clone(),
                    body: None,
                },
                tags: TagMap::new(),
                state_backend: Arc::clone(&backend),
                cel: Arc::clone(&cel),
                pending_extensions: http::Extensions::new(),
            };
            assert!(
                matches!(
                    plugin.on_request(&mut ctx, Phase::PostAuth).await,
                    Decision::Continue
                ),
                "free-tier request {i} should pass"
            );
        }
        let mut ctx = RequestCtx {
            identity: Identity {
                user_id: Some("alice".to_owned()),
                tier: Some("free".to_owned()),
                ..Default::default()
            },
            request: RequestSnapshot {
                method: method.clone(),
                path: "/v1/messages".to_owned(),
                headers: headers.clone(),
                body: None,
            },
            tags: TagMap::new(),
            state_backend: Arc::clone(&backend),
            cel: Arc::clone(&cel),
            pending_extensions: http::Extensions::new(),
        };
        assert!(matches!(
            plugin.on_request(&mut ctx, Phase::PostAuth).await,
            Decision::Respond { .. }
        ));

        // Pro-tier user on the *same* rule gets 5 — independent counter.
        for i in 1..=5 {
            let mut ctx = RequestCtx {
                identity: Identity {
                    user_id: Some("bob".to_owned()),
                    tier: Some("pro".to_owned()),
                    ..Default::default()
                },
                request: RequestSnapshot {
                    method: method.clone(),
                    path: "/v1/messages".to_owned(),
                    headers: headers.clone(),
                    body: None,
                },
                tags: TagMap::new(),
                state_backend: Arc::clone(&backend),
                cel: Arc::clone(&cel),
                pending_extensions: http::Extensions::new(),
            };
            assert!(
                matches!(
                    plugin.on_request(&mut ctx, Phase::PostAuth).await,
                    Decision::Continue
                ),
                "pro-tier request {i} should pass"
            );
        }
        let mut ctx = RequestCtx {
            identity: Identity {
                user_id: Some("bob".to_owned()),
                tier: Some("pro".to_owned()),
                ..Default::default()
            },
            request: RequestSnapshot {
                method: method.clone(),
                path: "/v1/messages".to_owned(),
                headers: headers.clone(),
                body: None,
            },
            tags: TagMap::new(),
            state_backend: Arc::clone(&backend),
            cel: Arc::clone(&cel),
            pending_extensions: http::Extensions::new(),
        };
        assert!(matches!(
            plugin.on_request(&mut ctx, Phase::PostAuth).await,
            Decision::Respond { .. }
        ));
    }

    /// Token-cost metering: each request costs 5; a 15-token budget
    /// permits 3 requests (5 × 3 = 15) and rejects the 4th.
    #[tokio::test]
    async fn cost_function_charges_per_request() {
        let cel = Arc::new(CelEvaluator::new());
        let backend: Arc<dyn StateBackend> = Arc::new(InMemoryStateBackend::new());
        let plugin = RateLimitPlugin::from_config(
            "ratelimit.test",
            RateLimitConfig {
                fail_mode: FailMode::FailOpen,
                rules: vec![RuleConfig {
                    name: "token_budget".to_owned(),
                    scope_key: "identity.user_id".to_owned(),
                    applies_when: None,
                    window: Duration::from_secs(60),
                    limit: "15".to_owned(),
                    cost_function: Some("5".to_owned()),
                    on_exceeded: ExceededAction::Block,
                }],
            },
            &cel,
        )
        .expect("rule compiles");
        let method = Method::POST;
        let headers = HeaderMap::new();

        for i in 1..=3 {
            let mut ctx = make_ctx(
                Arc::clone(&cel),
                Arc::clone(&backend),
                "alice",
                "/v1/messages",
                &method,
                &headers,
            );
            assert!(
                matches!(
                    plugin.on_request(&mut ctx, Phase::PostAuth).await,
                    Decision::Continue
                ),
                "request {i} (cost 5, total {} should be ≤ 15)",
                i * 5
            );
        }
        let mut ctx = make_ctx(
            Arc::clone(&cel),
            Arc::clone(&backend),
            "alice",
            "/v1/messages",
            &method,
            &headers,
        );
        assert!(matches!(
            plugin.on_request(&mut ctx, Phase::PostAuth).await,
            Decision::Respond { .. }
        ));
    }

    /// Compound scope keys (`team_id + ":" + tags.agent`) keep each
    /// (team, agent) pair on its own counter while sharing one rule.
    #[tokio::test]
    async fn compound_scope_key_isolates_pairs() {
        let cel = Arc::new(CelEvaluator::new());
        let backend: Arc<dyn StateBackend> = Arc::new(InMemoryStateBackend::new());
        let plugin = RateLimitPlugin::from_config(
            "ratelimit.test",
            RateLimitConfig {
                fail_mode: FailMode::FailOpen,
                rules: vec![RuleConfig {
                    name: "per_team_per_agent".to_owned(),
                    scope_key: r#"identity.team_id + ":" + tags.agent"#.to_owned(),
                    applies_when: None,
                    window: Duration::from_secs(60),
                    limit: "2".to_owned(),
                    cost_function: None,
                    on_exceeded: ExceededAction::Block,
                }],
            },
            &cel,
        )
        .expect("rule compiles");
        let method = Method::POST;
        let headers = HeaderMap::new();

        // (acme, planner) burns through its limit.
        for _ in 1..=2 {
            let mut ctx = RequestCtx {
                identity: Identity {
                    team_id: Some("acme".to_owned()),
                    ..Default::default()
                },
                request: RequestSnapshot {
                    method: method.clone(),
                    path: "/v1/messages".to_owned(),
                    headers: headers.clone(),
                    body: None,
                },
                tags: TagMap::from([("agent".to_owned(), "planner".to_owned())]),
                state_backend: Arc::clone(&backend),
                cel: Arc::clone(&cel),
                pending_extensions: http::Extensions::new(),
            };
            assert!(matches!(
                plugin.on_request(&mut ctx, Phase::PostAuth).await,
                Decision::Continue
            ));
        }
        let mut ctx = RequestCtx {
            identity: Identity {
                team_id: Some("acme".to_owned()),
                ..Default::default()
            },
            request: RequestSnapshot {
                method: method.clone(),
                path: "/v1/messages".to_owned(),
                headers: headers.clone(),
                body: None,
            },
            tags: TagMap::from([("agent".to_owned(), "planner".to_owned())]),
            state_backend: Arc::clone(&backend),
            cel: Arc::clone(&cel),
            pending_extensions: http::Extensions::new(),
        };
        assert!(matches!(
            plugin.on_request(&mut ctx, Phase::PostAuth).await,
            Decision::Respond { .. }
        ));

        // (acme, builder) is a *different* pair — independent counter,
        // 2 more requests allowed even though `acme` already hit its
        // planner-budget.
        for _ in 1..=2 {
            let mut ctx = RequestCtx {
                identity: Identity {
                    team_id: Some("acme".to_owned()),
                    ..Default::default()
                },
                request: RequestSnapshot {
                    method: method.clone(),
                    path: "/v1/messages".to_owned(),
                    headers: headers.clone(),
                    body: None,
                },
                tags: TagMap::from([("agent".to_owned(), "builder".to_owned())]),
                state_backend: Arc::clone(&backend),
                cel: Arc::clone(&cel),
                pending_extensions: http::Extensions::new(),
            };
            assert!(matches!(
                plugin.on_request(&mut ctx, Phase::PostAuth).await,
                Decision::Continue
            ));
        }
    }

    /// `on_exceeded = "log"` lets the request through but should still
    /// have incremented the counter. Useful for soft thresholds.
    #[tokio::test]
    async fn log_action_does_not_block() {
        let cel = Arc::new(CelEvaluator::new());
        let backend: Arc<dyn StateBackend> = Arc::new(InMemoryStateBackend::new());
        let plugin = RateLimitPlugin::from_config(
            "ratelimit.test",
            RateLimitConfig {
                fail_mode: FailMode::FailOpen,
                rules: vec![RuleConfig {
                    name: "soft".to_owned(),
                    scope_key: "identity.user_id".to_owned(),
                    applies_when: None,
                    window: Duration::from_secs(60),
                    limit: "2".to_owned(),
                    cost_function: None,
                    on_exceeded: ExceededAction::Log,
                }],
            },
            &cel,
        )
        .expect("rule compiles");
        let method = Method::POST;
        let headers = HeaderMap::new();

        for _ in 1..=10 {
            let mut ctx = make_ctx(
                Arc::clone(&cel),
                Arc::clone(&backend),
                "alice",
                "/v1/messages",
                &method,
                &headers,
            );
            assert!(matches!(
                plugin.on_request(&mut ctx, Phase::PostAuth).await,
                Decision::Continue
            ));
        }
    }

    /// Multiple rules in one plugin: each evaluated in order, *any* rule
    /// can short-circuit with a reject. Here a coarse limit (per-team =
    /// 4) and a finer limit (per-user = 2) coexist; the finer one fires
    /// for the same user first.
    #[tokio::test]
    async fn multiple_rules_short_circuit_on_first_reject() {
        let cel = Arc::new(CelEvaluator::new());
        let backend: Arc<dyn StateBackend> = Arc::new(InMemoryStateBackend::new());
        let plugin = RateLimitPlugin::from_config(
            "ratelimit.test",
            RateLimitConfig {
                fail_mode: FailMode::FailOpen,
                rules: vec![
                    RuleConfig {
                        name: "per_team".to_owned(),
                        scope_key: "identity.team_id".to_owned(),
                        applies_when: None,
                        window: Duration::from_secs(60),
                        limit: "4".to_owned(),
                        cost_function: None,
                        on_exceeded: ExceededAction::Block,
                    },
                    RuleConfig {
                        name: "per_user".to_owned(),
                        scope_key: "identity.user_id".to_owned(),
                        applies_when: None,
                        window: Duration::from_secs(60),
                        limit: "2".to_owned(),
                        cost_function: None,
                        on_exceeded: ExceededAction::Block,
                    },
                ],
            },
            &cel,
        )
        .expect("rules compile");
        let method = Method::POST;
        let headers = HeaderMap::new();

        let single_call = |user: &'static str| {
            let backend = Arc::clone(&backend);
            let cel = Arc::clone(&cel);
            let plugin = &plugin;
            let method = method.clone();
            let headers = headers.clone();
            async move {
                let mut ctx = RequestCtx {
                    identity: Identity {
                        user_id: Some(user.to_owned()),
                        team_id: Some("acme".to_owned()),
                        ..Default::default()
                    },
                    request: RequestSnapshot {
                        method,
                        path: "/v1/messages".to_owned(),
                        headers,
                        body: None,
                    },
                    tags: TagMap::new(),
                    state_backend: backend,
                    cel,
                    pending_extensions: http::Extensions::new(),
                };
                plugin.on_request(&mut ctx, Phase::PostAuth).await
            }
        };

        // Alice: 2 OK, then per_user rule fires before per_team budget
        // is exhausted.
        assert!(matches!(single_call("alice").await, Decision::Continue));
        assert!(matches!(single_call("alice").await, Decision::Continue));
        match single_call("alice").await {
            Decision::Respond { body, .. } => {
                let body_bytes = match body {
                    nanogateway_plugin::ResponseBody::Buffered(b) => b,
                    nanogateway_plugin::ResponseBody::Stream(_) => {
                        panic!("expected buffered body, got stream")
                    }
                };
                let body_str = std::str::from_utf8(&body_bytes).expect("body is UTF-8");
                assert!(
                    body_str.contains("per_user"),
                    "fine rule should fire first; got body {body_str}"
                );
            }
            other => panic!("expected reject from per_user, got {other:?}"),
        }
    }

    /// Fail-open: when the state backend reports `Unavailable`, the rule
    /// is skipped and the request goes through. Fail-closed: same
    /// condition rejects with HTTP 503.
    #[tokio::test]
    async fn fail_mode_governs_unavailable_backend_behavior() {
        use async_trait::async_trait;
        use nanogateway_plugin::{HealthStatus, StateBackend, StateError};

        struct UnavailableBackend;

        #[async_trait]
        impl StateBackend for UnavailableBackend {
            async fn incr_by(&self, _: &str, _: i64, _: Duration) -> Result<i64, StateError> {
                Err(StateError::Unavailable("simulated outage".to_owned()))
            }
            async fn get(&self, _: &str) -> Result<Option<Vec<u8>>, StateError> {
                Err(StateError::Unavailable("simulated outage".to_owned()))
            }
            async fn set(&self, _: &str, _: &[u8], _: Option<Duration>) -> Result<(), StateError> {
                Err(StateError::Unavailable("simulated outage".to_owned()))
            }
            async fn delete(&self, _: &str) -> Result<(), StateError> {
                Err(StateError::Unavailable("simulated outage".to_owned()))
            }
            async fn ttl(&self, _: &str) -> Result<Option<Duration>, StateError> {
                Err(StateError::Unavailable("simulated outage".to_owned()))
            }
            fn supports_multi_pod(&self) -> bool {
                false
            }
            fn name(&self) -> &'static str {
                "unavailable_test"
            }
            async fn health(&self) -> HealthStatus {
                HealthStatus::Unhealthy("simulated outage".to_owned())
            }
        }

        let cel = Arc::new(CelEvaluator::new());
        let backend: Arc<dyn StateBackend> = Arc::new(UnavailableBackend);
        let method = Method::POST;
        let headers = HeaderMap::new();

        for (mode, expected_continue) in [(FailMode::FailOpen, true), (FailMode::FailClosed, false)]
        {
            let plugin = RateLimitPlugin::from_config(
                "ratelimit.test",
                RateLimitConfig {
                    fail_mode: mode,
                    rules: vec![RuleConfig {
                        name: "demo".to_owned(),
                        scope_key: "identity.user_id".to_owned(),
                        applies_when: None,
                        window: Duration::from_secs(60),
                        limit: "1".to_owned(),
                        cost_function: None,
                        on_exceeded: ExceededAction::Block,
                    }],
                },
                &cel,
            )
            .expect("rule compiles");

            let mut ctx = RequestCtx {
                identity: Identity {
                    user_id: Some("alice".to_owned()),
                    ..Default::default()
                },
                request: RequestSnapshot {
                    method: method.clone(),
                    path: "/v1/messages".to_owned(),
                    headers: headers.clone(),
                    body: None,
                },
                tags: TagMap::new(),
                state_backend: Arc::clone(&backend),
                cel: Arc::clone(&cel),
                pending_extensions: http::Extensions::new(),
            };
            let decision = plugin.on_request(&mut ctx, Phase::PostAuth).await;
            match (expected_continue, &decision) {
                (true, Decision::Continue) => {}
                (false, Decision::Respond { status, .. }) => {
                    assert_eq!(*status, StatusCode::SERVICE_UNAVAILABLE);
                }
                _ => panic!("mode {mode:?}: unexpected decision {decision:?}"),
            }
        }
    }
}
