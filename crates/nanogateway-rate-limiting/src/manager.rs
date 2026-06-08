//! Orchestrates tree-walking and backend calls.
//!
//! [`RateLimitManager`] is parameterized on a backend, so the valkey impl
//! (today) and a future postgres impl (follow-up) share the same matching
//! logic. The manager owns an `Arc<RateLimitingConfig>` so per-request
//! resolution is cheap; everything else is computed on the fly.

use crate::align::{retry_after_secs, window_index};
use crate::backend::{BackendError, BucketParams, ConsumeLabel, ConsumeRequest, RateLimitBackend};
use crate::error::{Exceeded, RateLimitError};
use crate::scope::{MatchedBucket, RequestContext, applicable_buckets};
use nanogateway_config::{Interval, RateLimitingConfig};
use nanogateway_core::Resource;
use std::sync::Arc;

/// Pre-check pass + post-consume hook.
pub struct RateLimitManager<B: RateLimitBackend> {
    backend: B,
    config: Arc<RateLimitingConfig>,
}

impl<B: RateLimitBackend> RateLimitManager<B> {
    pub fn new(backend: B, cfg: &RateLimitingConfig) -> Self {
        Self {
            backend,
            config: Arc::new(cfg.clone()),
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
        ctx: &RequestContext<'_>,
        now_micros: i64,
    ) -> Result<Ticket, RateLimitError> {
        let matched = applicable_buckets(&self.config, ctx);
        if matched.is_empty() {
            return Ok(Ticket::default());
        }

        let mut consume_requests = Vec::with_capacity(matched.len());
        let mut token_borrows = Vec::new();

        for bucket in matched {
            let req = build_consume_request(&bucket, now_micros)?;
            if bucket.resource == Resource::LlmTokens {
                token_borrows.push(TokenBorrow {
                    key: req.key.clone(),
                    path: bucket.path.clone(),
                    interval: bucket.interval,
                    capacity: bucket.capacity,
                    refill_rate: bucket.refill_rate,
                });
            }
            consume_requests.push(req);
        }

        let receipts = self.backend.consume(consume_requests).await?;

        // If any receipt failed, pick the lowest-remaining one so the message
        // reflects the tightest limit hit; ties broken by path for determinism.
        let failing = receipts.iter().filter(|r| !r.success).min_by(|a, b| {
            a.remaining
                .cmp(&b.remaining)
                .then_with(|| a.label.path.cmp(&b.label.path))
        });

        if let Some(receipt) = failing {
            let limit =
                lookup_capacity(&self.config, ctx, &receipt.label).unwrap_or(receipt.remaining);
            return Err(RateLimitError::Exceeded(Box::new(Exceeded {
                path: receipt.label.path.clone(),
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
                        path: b.path.clone(),
                        resource: Resource::LlmTokens,
                        interval: b.interval,
                    },
                })
            })
            .collect::<Result<Vec<_>, BackendError>>()?;
        self.backend.force_consume(force_requests).await?;
        Ok(())
    }

    /// Returns `true` if the configured tree has any per-model leaf
    /// (`llm.providers.<p>.models.<m>.*`). The proxy uses this to decide
    /// whether to pay the JSON-body parse for body-extracted-model routes
    /// when no provider `model_allowlist` / `model_denylist` is set.
    pub fn has_model_scoped_rule(&self) -> bool {
        fn check_set(set: &nanogateway_config::BucketSet) -> bool {
            set.inference
                .providers
                .values()
                .any(|p| !p.models.is_empty())
        }
        let cfg = &self.config;
        check_set(&cfg.rules.global)
            || cfg.rules.workspaces.values().any(check_set)
            || cfg.rules.api_keys.values().any(check_set)
            || check_set(&cfg.defaults.workspaces.bucket_set)
            || cfg
                .defaults
                .workspaces
                .per_workspace
                .values()
                .any(|p| check_set(&p.api_keys))
            || check_set(&cfg.defaults.api_keys)
    }
}

impl RateLimitManager<crate::backend::valkey::ValkeyBackend> {
    /// Backend reachability probe for the gateway's `/ready` endpoint.
    /// Specialized to the Valkey backend because `ping` is not on the
    /// general [`RateLimitBackend`] trait — see the comment on
    /// [`crate::backend::valkey::ValkeyBackend::ping`].
    pub async fn ping(&self) -> Result<(), BackendError> {
        self.backend.ping().await
    }
}

/// Hand-off from pre-check to post-consume. Carries per-token-bucket info so
/// post_consume doesn't have to re-resolve the tree.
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
    path: String,
    interval: Interval,
    capacity: u64,
    refill_rate: u64,
}

fn build_consume_request(
    bucket: &MatchedBucket,
    now_micros: i64,
) -> Result<ConsumeRequest, RateLimitError> {
    let requested = match bucket.resource {
        // 1 ticket per request for `requests_per_X` buckets.
        Resource::Requests => 1,
        // `requested = 0` is the Lua sentinel for "check balance > 0 but do
        // not debit" — token usage is consumed *after* the upstream call.
        Resource::LlmTokens => 0,
    };
    Ok(ConsumeRequest {
        key: bucket.storage_key(),
        requested,
        bucket: BucketParams {
            capacity: bucket.capacity,
            refill_rate: bucket.refill_rate,
            now_window_index: window_index(now_micros, bucket.interval)?,
            ttl_secs: ttl_secs_for(bucket.interval),
        },
        label: ConsumeLabel {
            path: bucket.path.clone(),
            resource: bucket.resource,
            interval: bucket.interval,
        },
    })
}

/// Re-walk the tree for the failing receipt's path to recover its configured
/// capacity. The walk is cheap (one pass over already-matched buckets) and
/// keeps `ConsumeLabel` free of capacity data.
fn lookup_capacity(
    cfg: &RateLimitingConfig,
    ctx: &RequestContext<'_>,
    label: &ConsumeLabel,
) -> Option<u64> {
    applicable_buckets(cfg, ctx)
        .into_iter()
        .find(|b| {
            b.path == label.path && b.resource == label.resource && b.interval == label.interval
        })
        .map(|b| b.capacity)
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
    use crate::backend::ConsumeReceipt;
    use std::sync::Mutex;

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

    fn cfg_from(toml_str: &str) -> RateLimitingConfig {
        toml::from_str(toml_str).expect("parse")
    }

    fn llm(provider: &str, model: Option<&str>) -> nanogateway_core::Target {
        nanogateway_core::Target::Llm {
            provider: provider.to_owned(),
            model: model.map(str::to_owned),
        }
    }

    fn ctx<'a>(
        auth: Option<(&'a str, &'a str)>,
        target: &'a nanogateway_core::Target,
    ) -> RequestContext<'a> {
        RequestContext {
            auth: auth.map(
                |(workspace, api_key_public_id)| crate::scope::Authenticated {
                    organization: "test_org",
                    workspace,
                    api_key_public_id,
                },
            ),
            target,
        }
    }

    #[tokio::test]
    async fn pre_check_no_rules_returns_empty_ticket() {
        let backend = SpyBackend::new();
        let cfg = RateLimitingConfig::default();
        let mgr = RateLimitManager::new(backend, &cfg);

        let t = llm("openai", None);
        let ticket = mgr.pre_check(&ctx(None, &t), 0).await.expect("ok");
        assert!(ticket.is_empty());
        assert!(mgr.backend.consume_log.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn pre_check_global_requests_rule_consumes_one() {
        let cfg = cfg_from(
            r#"
            enabled = true
            [rules.global.inference]
            requests_per_minute = 10
            "#,
        );
        let backend = SpyBackend::new();
        let mgr = RateLimitManager::new(backend, &cfg);

        let t = llm("openai", None);
        mgr.pre_check(&ctx(None, &t), 0).await.expect("ok");

        let log = mgr.backend.consume_log.lock().unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].len(), 1);
        assert_eq!(log[0][0].requested, 1);
        assert_eq!(
            log[0][0].label.path,
            "rules.global.inference.requests_per_minute",
        );
    }

    #[tokio::test]
    async fn pre_check_token_pre_check_uses_zero_requested() {
        let cfg = cfg_from(
            r#"
            enabled = true
            [rules.global.inference]
            tokens_per_minute = 1000
            "#,
        );
        let backend = SpyBackend::new();
        let mgr = RateLimitManager::new(backend, &cfg);

        let t = llm("openai", None);
        let ticket = mgr.pre_check(&ctx(None, &t), 0).await.expect("ok");
        assert!(!ticket.is_empty());
        let log = mgr.backend.consume_log.lock().unwrap();
        assert_eq!(log[0][0].requested, 0);
    }

    #[tokio::test]
    async fn pre_check_failure_maps_to_exceeded_with_capacity() {
        let cfg = cfg_from(
            r#"
            enabled = true
            [rules.global.inference]
            requests_per_minute = { capacity = 100, refill_rate = 10 }
            "#,
        );
        let backend = SpyBackend::new();
        backend.queue_consume_ok(vec![ConsumeReceipt {
            key: "irrelevant".into(),
            success: false,
            remaining: 0,
            stale_clock: false,
            label: ConsumeLabel {
                path: "rules.global.inference.requests_per_minute".into(),
                resource: Resource::Requests,
                interval: Interval::Minute,
            },
        }]);
        let mgr = RateLimitManager::new(backend, &cfg);

        let t = llm("openai", None);
        let err = mgr.pre_check(&ctx(None, &t), 0).await.unwrap_err();
        match err {
            RateLimitError::Exceeded(e) => {
                assert_eq!(e.path, "rules.global.inference.requests_per_minute");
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
        let cfg = cfg_from(
            r#"
            enabled = true
            [rules.global.inference]
            requests_per_minute = 10
            "#,
        );
        let backend = SpyBackend::new();
        backend.queue_consume_err(BackendError::Unavailable("conn refused".into()));
        let mgr = RateLimitManager::new(backend, &cfg);

        let t = llm("openai", None);
        let err = mgr.pre_check(&ctx(None, &t), 0).await.unwrap_err();
        assert!(matches!(err, RateLimitError::BackendUnavailable(_)));
    }

    #[tokio::test]
    async fn workspace_default_falls_back_when_no_rule() {
        let cfg = cfg_from(
            r#"
            enabled = true
            [defaults.workspaces.inference]
            requests_per_minute = 50
            "#,
        );
        let backend = SpyBackend::new();
        let mgr = RateLimitManager::new(backend, &cfg);

        let t = llm("openai", None);
        mgr.pre_check(&ctx(Some(("acme", "pk_test")), &t), 0)
            .await
            .expect("ok");

        let log = mgr.backend.consume_log.lock().unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(
            log[0][0].label.path,
            "defaults.workspaces.inference.requests_per_minute",
        );
    }

    #[tokio::test]
    async fn post_consume_force_consumes_actual_tokens() {
        let cfg = cfg_from(
            r#"
            enabled = true
            [rules.global.inference]
            tokens_per_minute = 1000
            "#,
        );
        let backend = SpyBackend::new();
        backend.queue_force_ok(vec![]);
        let mgr = RateLimitManager::new(backend, &cfg);

        let t = llm("openai", None);
        let ticket = mgr.pre_check(&ctx(None, &t), 0).await.expect("ok");
        mgr.post_consume(&ticket, ResponseTokenUsage { total_tokens: 250 }, 0)
            .await
            .expect("ok");

        let log = mgr.backend.force_log.lock().unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0][0].requested, 250);
    }

    #[tokio::test]
    async fn post_consume_with_no_token_borrows_skips_call() {
        let cfg = cfg_from(
            r#"
            enabled = true
            [rules.global.inference]
            requests_per_minute = 10
            "#,
        );
        let backend = SpyBackend::new();
        let mgr = RateLimitManager::new(backend, &cfg);

        let t = llm("openai", None);
        let ticket = mgr.pre_check(&ctx(None, &t), 0).await.expect("ok");
        mgr.post_consume(
            &ticket,
            ResponseTokenUsage {
                total_tokens: 9_999,
            },
            0,
        )
        .await
        .expect("ok");

        assert!(mgr.backend.force_log.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn multi_rule_all_or_nothing_picks_lowest_remaining() {
        let cfg = cfg_from(
            r#"
            enabled = true
            [rules.global.inference]
            requests_per_minute = 1
            providers."openai".requests_per_minute = 1000
            "#,
        );
        let backend = SpyBackend::new();
        backend.queue_consume_ok(vec![
            ConsumeReceipt {
                key: "small".into(),
                success: false,
                remaining: 0,
                stale_clock: false,
                label: ConsumeLabel {
                    path: "rules.global.inference.requests_per_minute".into(),
                    resource: Resource::Requests,
                    interval: Interval::Minute,
                },
            },
            ConsumeReceipt {
                key: "big".into(),
                success: false,
                remaining: 500,
                stale_clock: false,
                label: ConsumeLabel {
                    path: "rules.global.inference.providers.openai.requests_per_minute".into(),
                    resource: Resource::Requests,
                    interval: Interval::Minute,
                },
            },
        ]);
        let mgr = RateLimitManager::new(backend, &cfg);

        let t = llm("openai", None);
        let err = mgr.pre_check(&ctx(None, &t), 0).await.unwrap_err();
        match err {
            RateLimitError::Exceeded(e) => {
                assert_eq!(e.path, "rules.global.inference.requests_per_minute")
            }
            _ => panic!("expected Exceeded"),
        }
    }

    #[test]
    fn has_model_scoped_rule_detects_per_model_leaf() {
        let no_model = cfg_from(
            r#"
            enabled = true
            [rules.global.inference]
            providers."openai".requests_per_minute = 10
            "#,
        );
        assert!(!RateLimitManager::new(SpyBackend::new(), &no_model).has_model_scoped_rule());

        let with_model = cfg_from(
            r#"
            enabled = true
            [rules.global.inference]
            providers."openai".models."gpt-5".requests_per_minute = 10
            "#,
        );
        assert!(RateLimitManager::new(SpyBackend::new(), &with_model).has_model_scoped_rule());
    }

    /// A per-model leaf may live under any of six sources in the tree. The
    /// proxy fast-path depends on this method being honest about all of them
    /// — false negatives silently disable model-scoped rate limiting for the
    /// body-extracted-model route.
    #[test]
    fn has_model_scoped_rule_covers_all_six_sources() {
        let sources = [
            (
                "rules.global",
                r#"[rules.global.inference]
                   providers."openai".models."gpt-5".requests_per_minute = 1"#,
            ),
            (
                "rules.workspaces",
                r#"[rules.workspaces."acme".inference]
                   providers."openai".models."gpt-5".requests_per_minute = 1"#,
            ),
            (
                "rules.api_keys",
                r#"[rules.api_keys."pk_abc".inference]
                   providers."openai".models."gpt-5".requests_per_minute = 1"#,
            ),
            (
                "defaults.workspaces (bucket_set)",
                r#"[defaults.workspaces.inference]
                   providers."openai".models."gpt-5".requests_per_minute = 1"#,
            ),
            (
                "defaults.workspaces.<ws>.api_keys",
                r#"[defaults.workspaces."acme".api_keys.inference]
                   providers."openai".models."gpt-5".requests_per_minute = 1"#,
            ),
            (
                "defaults.api_keys",
                r#"[defaults.api_keys.inference]
                   providers."openai".models."gpt-5".requests_per_minute = 1"#,
            ),
        ];
        for (source_name, fragment) in sources {
            let toml_str = format!("enabled = true\n{fragment}");
            let cfg = cfg_from(&toml_str);
            let mgr = RateLimitManager::new(SpyBackend::new(), &cfg);
            assert!(
                mgr.has_model_scoped_rule(),
                "expected has_model_scoped_rule=true for source `{source_name}`",
            );
        }
    }

    /// Provider-only buckets (no per-model leaf) at every source must yield
    /// `false`. Guards against the method confusing "any provider scope" for
    /// "any model scope" — they're distinct branches in the tree walker.
    #[test]
    fn has_model_scoped_rule_false_for_provider_only_buckets() {
        let cfg = cfg_from(
            r#"
            enabled = true
            [rules.global.inference]
            providers."openai".requests_per_minute = 1
            [rules.workspaces."acme".inference]
            providers."openai".requests_per_minute = 1
            [rules.api_keys."pk_abc".inference]
            providers."openai".requests_per_minute = 1
            [defaults.workspaces.inference]
            providers."openai".requests_per_minute = 1
            [defaults.workspaces."acme".api_keys.inference]
            providers."openai".requests_per_minute = 1
            [defaults.api_keys.inference]
            providers."openai".requests_per_minute = 1
            "#,
        );
        let mgr = RateLimitManager::new(SpyBackend::new(), &cfg);
        assert!(!mgr.has_model_scoped_rule());
    }

    /// All three tiers fire, all three exhaust at different remaining counts.
    /// The error must surface the lowest-remaining one so the operator sees
    /// the tightest limit hit, not whichever the backend happened to return
    /// first. Two-bucket atomicity is covered above; this pins the cross-tier
    /// case which adds the workspace and api-key paths into the mix.
    #[tokio::test]
    async fn three_tiers_atomicity_picks_lowest_remaining() {
        let cfg = cfg_from(
            r#"
            enabled = true
            [rules.global.inference]
            requests_per_minute = 1000
            [rules.workspaces."acme".inference]
            requests_per_minute = 100
            [rules.api_keys."pk_abc".inference]
            requests_per_minute = 10
            "#,
        );
        let backend = SpyBackend::new();
        backend.queue_consume_ok(vec![
            ConsumeReceipt {
                key: "global".into(),
                success: false,
                remaining: 50,
                stale_clock: false,
                label: ConsumeLabel {
                    path: "rules.global.inference.requests_per_minute".into(),
                    resource: Resource::Requests,
                    interval: Interval::Minute,
                },
            },
            ConsumeReceipt {
                key: "ws".into(),
                success: false,
                remaining: 25,
                stale_clock: false,
                label: ConsumeLabel {
                    path: "rules.workspaces.acme.inference.requests_per_minute".into(),
                    resource: Resource::Requests,
                    interval: Interval::Minute,
                },
            },
            ConsumeReceipt {
                key: "ak".into(),
                success: false,
                remaining: 0,
                stale_clock: false,
                label: ConsumeLabel {
                    path: "rules.api_keys.pk_abc.inference.requests_per_minute".into(),
                    resource: Resource::Requests,
                    interval: Interval::Minute,
                },
            },
        ]);
        let mgr = RateLimitManager::new(backend, &cfg);

        let t = llm("openai", None);
        let err = mgr
            .pre_check(&ctx(Some(("acme", "pk_abc")), &t), 0)
            .await
            .unwrap_err();
        match err {
            RateLimitError::Exceeded(e) => {
                assert_eq!(
                    e.path,
                    "rules.api_keys.pk_abc.inference.requests_per_minute"
                );
                assert_eq!(e.remaining, 0);
                assert_eq!(e.limit, 10);
            }
            other => panic!("expected Exceeded, got {other:?}"),
        }
    }

    /// If the failing receipt's path no longer exists in the configured tree
    /// (config edit after a request was in-flight, key collision, etc.),
    /// `lookup_capacity` returns `None` and `pre_check` must fall back to the
    /// receipt's `remaining` as the reported limit instead of panicking.
    #[tokio::test]
    async fn lookup_capacity_falls_back_to_remaining_when_path_missing() {
        let cfg = cfg_from(
            r#"
            enabled = true
            [rules.global.inference]
            requests_per_minute = 100
            "#,
        );
        let backend = SpyBackend::new();
        backend.queue_consume_ok(vec![ConsumeReceipt {
            key: "stale".into(),
            success: false,
            remaining: 7,
            stale_clock: false,
            label: ConsumeLabel {
                // Path that the current config does not contain. Simulates a
                // hot-reload race.
                path: "rules.workspaces.gone.inference.requests_per_minute".into(),
                resource: Resource::Requests,
                interval: Interval::Minute,
            },
        }]);
        let mgr = RateLimitManager::new(backend, &cfg);

        let t = llm("openai", None);
        let err = mgr.pre_check(&ctx(None, &t), 0).await.unwrap_err();
        match err {
            RateLimitError::Exceeded(e) => {
                assert_eq!(
                    e.path,
                    "rules.workspaces.gone.inference.requests_per_minute"
                );
                // No capacity in the tree → limit reports remaining.
                assert_eq!(e.limit, 7);
                assert_eq!(e.remaining, 7);
            }
            other => panic!("expected Exceeded, got {other:?}"),
        }
    }
}
