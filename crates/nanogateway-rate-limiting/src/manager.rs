//! Orchestrates rule matching and backend calls.
//!
//! [`RateLimitManager`] is parameterized on a backend, so the valkey impl
//! (today) and a future postgres impl (follow-up) share the same matching
//! logic. The manager owns no async state of its own — every call takes the
//! request's [`ScopeInfo`] and a `now_micros` clock value, runs through the
//! rules, and dispatches a single batched consume.

use crate::align::{retry_after_secs, window_index};
use crate::backend::{BackendError, BucketParams, ConsumeLabel, ConsumeRequest, RateLimitBackend};
use crate::error::{Exceeded, RateLimitError};
use crate::scope::{ResolvedScope, ScopeInfo, bucket_key, resolve_rule_scope};
use nanogateway_config::{
    Interval, RateLimitingConfig, RateLimitingRule, RateLimitingScope, Resource, RuleBucket,
};
use std::collections::HashMap;
use std::sync::Arc;

/// Pre-check pass + post-consume hook.
pub struct RateLimitManager<B: RateLimitBackend> {
    backend: B,
    rules: Arc<HashMap<String, RateLimitingRule>>,
}

impl<B: RateLimitBackend> RateLimitManager<B> {
    pub fn new(backend: B, cfg: &RateLimitingConfig) -> Self {
        // Deep-clone the rules into an Arc'd HashMap so the manager can be
        // held by app state without borrowing the original config. The clone
        // walks every bucket/scope, but it's one-shot at startup; the Arc is
        // what keeps runtime sharing cheap.
        let rules = cfg
            .rules
            .iter()
            .map(|(name, rule)| {
                (
                    name.as_str().to_owned(),
                    RateLimitingRule {
                        buckets: rule.buckets.clone(),
                        scope: rule.scope.clone(),
                    },
                )
            })
            .collect();
        Self {
            backend,
            rules: Arc::new(rules),
        }
    }

    /// Run pre-request checks: consume 1 from every `requests_per_X` bucket
    /// that matches the request, and verify every matching `tokens_per_X`
    /// bucket has balance > 0. All-or-nothing atomic via the backend.
    ///
    /// On success, returns a [`Ticket`] that the caller threads through to
    /// [`Self::post_consume`] once actual token usage is known.
    pub async fn pre_check(
        &self,
        info: &ScopeInfo<'_>,
        now_micros: i64,
    ) -> Result<Ticket, RateLimitError> {
        let mut consume_requests = Vec::new();
        let mut token_borrows = Vec::new();

        for (rule_name, rule) in self.rules.iter() {
            let Some(resolved_scope) = resolve_rule_scope(rule_name, &rule.scope, info)? else {
                continue;
            };
            for bucket in &rule.buckets {
                let req = build_consume_request(rule_name, bucket, &resolved_scope, now_micros)?;
                if bucket.resource == Resource::Tokens {
                    token_borrows.push(TokenBorrow {
                        key: req.key.clone(),
                        rule_name: rule_name.clone(),
                        interval: bucket.interval,
                        scope: resolved_scope.clone(),
                        capacity: bucket.bucket().capacity,
                        refill_rate: bucket.bucket().refill_rate,
                    });
                }
                consume_requests.push(req);
            }
        }

        if consume_requests.is_empty() {
            return Ok(Ticket {
                token_borrows: Vec::new(),
            });
        }

        let receipts = self.backend.consume(consume_requests).await?;

        // If any receipt failed, build the most informative 429. We pick
        // the lowest-remaining receipt so the message reflects the tightest
        // limit hit; ties broken by rule_name for determinism.
        let failing = receipts.iter().filter(|r| !r.success).min_by(|a, b| {
            a.remaining
                .cmp(&b.remaining)
                .then_with(|| a.label.rule_name.cmp(&b.label.rule_name))
        });

        if let Some(receipt) = failing {
            let limit = self
                .lookup_capacity(&receipt.label)
                .unwrap_or(receipt.remaining);
            return Err(RateLimitError::Exceeded(Box::new(Exceeded {
                rule: receipt.label.rule_name.clone(),
                resource: receipt.label.resource,
                interval: receipt.label.interval,
                limit,
                remaining: receipt.remaining,
                retry_after_secs: retry_after_secs(now_micros, receipt.label.interval)?,
            })));
        }

        Ok(Ticket { token_borrows })
    }

    /// After the upstream call, debit `usage.total_tokens` from each
    /// `tokens_per_X` bucket the ticket reserved. Allowed to overdraw —
    /// the bucket simply goes negative and refills back toward zero on the
    /// next aligned boundary.
    pub async fn post_consume(
        &self,
        ticket: &Ticket,
        usage: ResponseTokenUsage,
        now_micros: i64,
    ) -> Result<(), BackendError> {
        if ticket.token_borrows.is_empty() || usage.total_tokens == 0 {
            return Ok(());
        }
        let force_requests = ticket
            .token_borrows
            .iter()
            .map(|b| {
                Ok(ConsumeRequest {
                    key: b.key.clone(),
                    requested: usage.total_tokens,
                    bucket: BucketParams {
                        capacity: b.capacity,
                        refill_rate: b.refill_rate,
                        now_window_index: window_index(now_micros, b.interval)?,
                        ttl_secs: ttl_secs_for(b.interval),
                    },
                    label: ConsumeLabel {
                        rule_name: b.rule_name.clone(),
                        resource: Resource::Tokens,
                        interval: b.interval,
                        scope: b.scope.clone(),
                    },
                })
            })
            .collect::<Result<Vec<_>, BackendError>>()?;
        self.backend.force_consume(force_requests).await?;
        Ok(())
    }

    /// Returns `true` if any configured rule has a `Provider { model: Some(_), .. }`
    /// scope. The proxy uses this to decide whether to pay the JSON body parse
    /// for body-extracted-model routes when no provider `model_allowlist` /
    /// `model_denylist` is set: when no rule cares about the model, the parse
    /// is pure overhead.
    pub fn has_provider_with_model_scope(&self) -> bool {
        self.rules.values().any(|rule| {
            rule.scope
                .iter()
                .any(|s| matches!(s, RateLimitingScope::Provider { model: Some(_), .. }))
        })
    }

    fn lookup_capacity(&self, label: &ConsumeLabel) -> Option<u64> {
        let rule = self.rules.get(&label.rule_name)?;
        rule.buckets
            .iter()
            .find(|b| b.resource == label.resource && b.interval == label.interval)
            .map(|b| b.bucket().capacity)
    }
}

/// Hand-off from pre-check to post-consume. Carries per-token-bucket info so
/// post_consume doesn't have to re-resolve scope.
#[derive(Debug, Clone, Default)]
pub struct Ticket {
    token_borrows: Vec<TokenBorrow>,
}

/// Token usage extracted from a parsed response body. `total_tokens` is the
/// input + output sum the rate-limit manager debits against each matching
/// `tokens_per_X` bucket in [`RateLimitManager::post_consume`].
#[derive(Debug, Clone, Copy)]
pub struct ResponseTokenUsage {
    pub total_tokens: u64,
}

impl Ticket {
    pub fn is_empty(&self) -> bool {
        self.token_borrows.is_empty()
    }
}

#[derive(Debug, Clone)]
struct TokenBorrow {
    key: String,
    rule_name: String,
    interval: Interval,
    scope: ResolvedScope,
    capacity: u64,
    refill_rate: u64,
}

fn build_consume_request(
    rule_name: &str,
    bucket: &RuleBucket,
    scope: &ResolvedScope,
    now_micros: i64,
) -> Result<ConsumeRequest, RateLimitError> {
    let resolved = bucket.bucket();
    let requested = match bucket.resource {
        // 1 ticket per request for `requests_per_X` buckets.
        Resource::Requests => 1,
        // `requested = 0` is the Lua sentinel for "check balance > 0 but do
        // not debit" — token usage is consumed *after* the
        // upstream call returns.
        Resource::Tokens => 0,
    };
    Ok(ConsumeRequest {
        key: bucket_key(rule_name, bucket.resource, bucket.interval, scope)?,
        requested,
        bucket: BucketParams {
            capacity: resolved.capacity,
            refill_rate: resolved.refill_rate,
            now_window_index: window_index(now_micros, bucket.interval)?,
            ttl_secs: ttl_secs_for(bucket.interval),
        },
        label: ConsumeLabel {
            rule_name: rule_name.to_owned(),
            resource: bucket.resource,
            interval: bucket.interval,
            scope: scope.clone(),
        },
    })
}

/// TTL hint: at least 2× the bucket's window, never less than 48h. Bounds
/// storage growth for abandoned keys without affecting active buckets.
fn ttl_secs_for(interval: Interval) -> u64 {
    let two_windows_secs: u64 = match interval {
        Interval::Second => 2,
        Interval::Minute => 2 * 60,
        Interval::Hour => 2 * 60 * 60,
        Interval::Day => 2 * 86_400,
        Interval::Week => 2 * 7 * 86_400,
        // Calendar months vary; over-estimate using 31 days × 2.
        Interval::Month => 2 * 31 * 86_400,
    };
    two_windows_secs.max(48 * 60 * 60)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{BackendError, ConsumeReceipt};
    use nanogateway_config::{
        ApiKeyValue, BucketSpec, ExpandedBucket, RateLimitingScope, TagValue, UserIdentifier,
        WorkspaceValue,
    };
    use std::sync::Mutex;

    fn uid(s: &str) -> UserIdentifier {
        UserIdentifier::try_from(s).expect("test identifier is valid")
    }

    /// Spy backend: records every `consume` / `force_consume` call and lets
    /// tests script the receipts returned.
    struct SpyBackend {
        consume_log: Mutex<Vec<Vec<ConsumeRequest>>>,
        force_log: Mutex<Vec<Vec<ConsumeRequest>>>,
        next_consume: Mutex<Vec<Result<Vec<ConsumeReceipt>, BackendError>>>,
        next_force: Mutex<Vec<Result<Vec<ConsumeReceipt>, BackendError>>>,
    }

    impl SpyBackend {
        fn new() -> Self {
            Self {
                consume_log: Mutex::new(Vec::new()),
                force_log: Mutex::new(Vec::new()),
                next_consume: Mutex::new(Vec::new()),
                next_force: Mutex::new(Vec::new()),
            }
        }

        fn queue_consume_ok(&self, receipts: Vec<ConsumeReceipt>) {
            self.next_consume.lock().unwrap().push(Ok(receipts));
        }

        fn queue_consume_err(&self, e: BackendError) {
            self.next_consume.lock().unwrap().push(Err(e));
        }

        fn queue_force_ok(&self, receipts: Vec<ConsumeReceipt>) {
            self.next_force.lock().unwrap().push(Ok(receipts));
        }
    }

    impl RateLimitBackend for SpyBackend {
        async fn consume(
            &self,
            requests: Vec<ConsumeRequest>,
        ) -> Result<Vec<ConsumeReceipt>, BackendError> {
            self.consume_log.lock().unwrap().push(requests.clone());
            self.next_consume
                .lock()
                .unwrap()
                .pop()
                .unwrap_or_else(|| Ok(default_success_receipts(&requests)))
        }

        async fn force_consume(
            &self,
            requests: Vec<ConsumeRequest>,
        ) -> Result<Vec<ConsumeReceipt>, BackendError> {
            self.force_log.lock().unwrap().push(requests.clone());
            self.next_force
                .lock()
                .unwrap()
                .pop()
                .unwrap_or_else(|| Ok(default_success_receipts(&requests)))
        }
    }

    fn default_success_receipts(requests: &[ConsumeRequest]) -> Vec<ConsumeReceipt> {
        requests
            .iter()
            .map(|r| ConsumeReceipt {
                key: r.key.clone(),
                success: true,
                remaining: r.bucket.capacity.saturating_sub(r.requested),
                stale_clock: false,
                label: r.label.clone(),
            })
            .collect()
    }

    fn mk_rule(buckets: Vec<RuleBucket>, scope: Vec<RateLimitingScope>) -> RateLimitingRule {
        RateLimitingRule { buckets, scope }
    }

    fn mk_bucket(resource: Resource, interval: Interval, capacity: u64) -> RuleBucket {
        RuleBucket {
            resource,
            interval,
            spec: BucketSpec::Shorthand(capacity),
        }
    }

    fn cfg_with_rules(rules: HashMap<String, RateLimitingRule>) -> RateLimitingConfig {
        RateLimitingConfig {
            enabled: true,
            rules: rules.into_iter().map(|(k, v)| (uid(&k), v)).collect(),
        }
    }

    fn empty_info<'a>(workspace: &'a str, tags: &'a HashMap<String, String>) -> ScopeInfo<'a> {
        ScopeInfo {
            workspace,
            api_key_public_id: None,
            tags,
            provider: "openai",
            model: Some("gpt-5"),
            special_route: None,
            route_path: "/v1/chat/completions",
        }
    }

    #[tokio::test]
    async fn pre_check_no_rules_returns_empty_ticket() {
        let backend = SpyBackend::new();
        let cfg = cfg_with_rules(HashMap::new());
        let mgr = RateLimitManager::new(backend, &cfg);

        let tags = HashMap::new();
        let info = empty_info("default", &tags);
        let ticket = mgr.pre_check(&info, 0).await.expect("pre-check ok");
        assert!(ticket.is_empty());

        let log = mgr.backend.consume_log.lock().unwrap();
        // No buckets to consume — no backend call issued at all.
        assert!(log.is_empty());
    }

    #[tokio::test]
    async fn pre_check_single_requests_rule_allows() {
        let mut rules = HashMap::new();
        rules.insert(
            "r".into(),
            mk_rule(
                vec![mk_bucket(Resource::Requests, Interval::Minute, 10)],
                vec![],
            ),
        );
        let backend = SpyBackend::new();
        let cfg = cfg_with_rules(rules);
        let mgr = RateLimitManager::new(backend, &cfg);

        let tags = HashMap::new();
        let info = empty_info("default", &tags);
        mgr.pre_check(&info, 0).await.expect("ok");

        let log = mgr.backend.consume_log.lock().unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].len(), 1);
        assert_eq!(log[0][0].requested, 1);
    }

    #[tokio::test]
    async fn pre_check_token_pre_check_uses_zero_requested() {
        let mut rules = HashMap::new();
        rules.insert(
            "r".into(),
            mk_rule(
                vec![mk_bucket(Resource::Tokens, Interval::Minute, 1000)],
                vec![],
            ),
        );
        let backend = SpyBackend::new();
        let cfg = cfg_with_rules(rules);
        let mgr = RateLimitManager::new(backend, &cfg);

        let tags = HashMap::new();
        let info = empty_info("default", &tags);
        let ticket = mgr.pre_check(&info, 0).await.expect("ok");
        // Token bucket reserved for post_consume.
        assert!(!ticket.is_empty());

        let log = mgr.backend.consume_log.lock().unwrap();
        assert_eq!(log[0][0].requested, 0);
    }

    #[tokio::test]
    async fn pre_check_failure_maps_to_exceeded_with_capacity() {
        let mut rules = HashMap::new();
        rules.insert(
            "r".into(),
            mk_rule(
                vec![RuleBucket {
                    resource: Resource::Requests,
                    interval: Interval::Minute,
                    spec: BucketSpec::Expanded(ExpandedBucket {
                        capacity: 100,
                        refill_rate: 10,
                    }),
                }],
                vec![],
            ),
        );
        let backend = SpyBackend::new();
        // Queue a failed receipt.
        backend.queue_consume_ok(vec![ConsumeReceipt {
            key: "irrelevant".into(),
            success: false,
            remaining: 0,
            stale_clock: false,
            label: ConsumeLabel {
                rule_name: "r".into(),
                resource: Resource::Requests,
                interval: Interval::Minute,
                scope: ResolvedScope {
                    entries: Vec::new(),
                },
            },
        }]);
        let cfg = cfg_with_rules(rules);
        let mgr = RateLimitManager::new(backend, &cfg);

        let tags = HashMap::new();
        let info = empty_info("default", &tags);
        let err = mgr.pre_check(&info, 0).await.unwrap_err();

        match err {
            RateLimitError::Exceeded(e) => {
                assert_eq!(e.rule, "r");
                assert_eq!(e.resource, Resource::Requests);
                assert_eq!(e.interval, Interval::Minute);
                assert_eq!(e.limit, 100);
                assert_eq!(e.remaining, 0);
                assert!(e.retry_after_secs >= 1);
            }
            other => panic!("expected Exceeded, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn pre_check_backend_error_fails_closed() {
        let mut rules = HashMap::new();
        rules.insert(
            "r".into(),
            mk_rule(
                vec![mk_bucket(Resource::Requests, Interval::Minute, 10)],
                vec![],
            ),
        );
        let backend = SpyBackend::new();
        backend.queue_consume_err(BackendError::Unavailable("conn refused".into()));
        let cfg = cfg_with_rules(rules);
        let mgr = RateLimitManager::new(backend, &cfg);

        let tags = HashMap::new();
        let info = empty_info("default", &tags);
        let err = mgr.pre_check(&info, 0).await.unwrap_err();
        match err {
            RateLimitError::BackendUnavailable(_) => {}
            other => panic!("expected BackendUnavailable, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn rule_with_unmatched_scope_is_skipped() {
        let mut rules = HashMap::new();
        rules.insert(
            "only_prod".into(),
            mk_rule(
                vec![mk_bucket(Resource::Requests, Interval::Minute, 10)],
                vec![RateLimitingScope::Workspace {
                    workspace: WorkspaceValue::Concrete("prod".into()),
                }],
            ),
        );
        let backend = SpyBackend::new();
        let cfg = cfg_with_rules(rules);
        let mgr = RateLimitManager::new(backend, &cfg);

        // workspace=default ≠ prod, so the rule shouldn't match.
        let tags = HashMap::new();
        let info = empty_info("default", &tags);
        mgr.pre_check(&info, 0).await.expect("ok");

        let log = mgr.backend.consume_log.lock().unwrap();
        assert!(log.is_empty());
    }

    #[tokio::test]
    async fn anonymous_request_against_api_key_rule_fails_closed() {
        let mut rules = HashMap::new();
        rules.insert(
            "per_key".into(),
            mk_rule(
                vec![mk_bucket(Resource::Requests, Interval::Minute, 10)],
                vec![RateLimitingScope::ApiKey {
                    api_key_public_id: ApiKeyValue::Each,
                }],
            ),
        );
        let backend = SpyBackend::new();
        let cfg = cfg_with_rules(rules);
        let mgr = RateLimitManager::new(backend, &cfg);

        let tags = HashMap::new();
        // No api_key_public_id on info. Startup validation should keep this
        // configuration from launching; the runtime guard makes the
        // invariant hard rather than silently exempting the request.
        let info = empty_info("default", &tags);
        let err = mgr.pre_check(&info, 0).await.unwrap_err();
        match err {
            RateLimitError::MissingApiKeyForScope(rule) => assert_eq!(rule, "per_key"),
            other => panic!("expected MissingApiKeyForScope, got {other:?}"),
        }

        let log = mgr.backend.consume_log.lock().unwrap();
        assert!(log.is_empty());
    }

    #[tokio::test]
    async fn post_consume_force_consumes_actual_tokens() {
        let mut rules = HashMap::new();
        rules.insert(
            "r".into(),
            mk_rule(
                vec![mk_bucket(Resource::Tokens, Interval::Minute, 1000)],
                vec![],
            ),
        );
        let backend = SpyBackend::new();
        backend.queue_force_ok(vec![]);
        let cfg = cfg_with_rules(rules);
        let mgr = RateLimitManager::new(backend, &cfg);

        let tags = HashMap::new();
        let info = empty_info("default", &tags);
        let ticket = mgr.pre_check(&info, 0).await.expect("ok");
        mgr.post_consume(&ticket, ResponseTokenUsage { total_tokens: 250 }, 0)
            .await
            .expect("ok");

        let log = mgr.backend.force_log.lock().unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0][0].requested, 250);
    }

    #[tokio::test]
    async fn post_consume_with_no_tokens_skips_call() {
        let mut rules = HashMap::new();
        rules.insert(
            "r".into(),
            mk_rule(
                vec![mk_bucket(Resource::Requests, Interval::Minute, 10)],
                vec![],
            ),
        );
        let backend = SpyBackend::new();
        let cfg = cfg_with_rules(rules);
        let mgr = RateLimitManager::new(backend, &cfg);

        let tags = HashMap::new();
        let info = empty_info("default", &tags);
        let ticket = mgr.pre_check(&info, 0).await.expect("ok");
        // Requests-only rule → no token borrows → post_consume no-ops.
        mgr.post_consume(
            &ticket,
            ResponseTokenUsage {
                total_tokens: 9_999,
            },
            0,
        )
        .await
        .expect("ok");

        let log = mgr.backend.force_log.lock().unwrap();
        assert!(log.is_empty());
    }

    #[tokio::test]
    async fn multi_rule_all_or_nothing_picks_lowest_remaining() {
        let mut rules = HashMap::new();
        rules.insert(
            "small".into(),
            mk_rule(
                vec![mk_bucket(Resource::Requests, Interval::Minute, 1)],
                vec![],
            ),
        );
        rules.insert(
            "big".into(),
            mk_rule(
                vec![mk_bucket(Resource::Requests, Interval::Minute, 1000)],
                vec![],
            ),
        );
        let backend = SpyBackend::new();
        backend.queue_consume_ok(vec![
            ConsumeReceipt {
                key: "small".into(),
                success: false,
                remaining: 0,
                stale_clock: false,
                label: ConsumeLabel {
                    rule_name: "small".into(),
                    resource: Resource::Requests,
                    interval: Interval::Minute,
                    scope: ResolvedScope {
                        entries: Vec::new(),
                    },
                },
            },
            ConsumeReceipt {
                key: "big".into(),
                success: false,
                remaining: 500,
                stale_clock: false,
                label: ConsumeLabel {
                    rule_name: "big".into(),
                    resource: Resource::Requests,
                    interval: Interval::Minute,
                    scope: ResolvedScope {
                        entries: Vec::new(),
                    },
                },
            },
        ]);
        let cfg = cfg_with_rules(rules);
        let mgr = RateLimitManager::new(backend, &cfg);

        let tags = HashMap::new();
        let info = empty_info("default", &tags);
        let err = mgr.pre_check(&info, 0).await.unwrap_err();
        match err {
            RateLimitError::Exceeded(e) => assert_eq!(e.rule, "small"),
            _ => panic!("expected Exceeded"),
        }
    }

    #[tokio::test]
    async fn tag_each_scoped_rule_propagates_tag_value_into_key() {
        let mut rules = HashMap::new();
        rules.insert(
            "per_user".into(),
            mk_rule(
                vec![mk_bucket(Resource::Requests, Interval::Minute, 10)],
                vec![RateLimitingScope::Tag {
                    tag_key: "user_id".into(),
                    tag_value: TagValue::Each,
                }],
            ),
        );
        let backend = SpyBackend::new();
        let cfg = cfg_with_rules(rules);
        let mgr = RateLimitManager::new(backend, &cfg);

        let mut tags = HashMap::new();
        tags.insert("user_id".into(), "alice".into());
        let info = empty_info("default", &tags);
        mgr.pre_check(&info, 0).await.expect("ok");

        let log = mgr.backend.consume_log.lock().unwrap();
        assert_eq!(log.len(), 1);
        assert!(log[0][0].key.contains("alice"));
    }

    #[test]
    fn has_provider_with_model_scope_detects_provider_plus_model() {
        let no_rules = cfg_with_rules(HashMap::new());
        assert!(
            !RateLimitManager::new(SpyBackend::new(), &no_rules).has_provider_with_model_scope()
        );

        let mut rules = HashMap::new();
        rules.insert(
            "provider_only".into(),
            mk_rule(
                vec![mk_bucket(Resource::Requests, Interval::Minute, 1)],
                vec![RateLimitingScope::Provider {
                    provider: "openai".into(),
                    model: None,
                }],
            ),
        );
        let cfg = cfg_with_rules(rules);
        assert!(!RateLimitManager::new(SpyBackend::new(), &cfg).has_provider_with_model_scope());

        let mut rules = HashMap::new();
        rules.insert(
            "provider_and_model".into(),
            mk_rule(
                vec![mk_bucket(Resource::Requests, Interval::Minute, 1)],
                vec![RateLimitingScope::Provider {
                    provider: "openai".into(),
                    model: Some("gpt-5".into()),
                }],
            ),
        );
        let cfg = cfg_with_rules(rules);
        assert!(RateLimitManager::new(SpyBackend::new(), &cfg).has_provider_with_model_scope());
    }
}
