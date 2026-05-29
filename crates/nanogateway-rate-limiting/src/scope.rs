//! Tree walker that resolves a [`Target`] against the configured
//! [`RateLimitingConfig`] tree.
//!
//! For each request the walker emits a [`MatchedBucket`] for every bucket
//! that fires. The manager then runs an atomic batch against the backend.
//!
//! Bucket-key format (stable across restarts when the path stays put):
//!
//! ```text
//! nanogateway_rl:<tier>.<kind>[.<dims>].<bucket>:<resource>:<interval>
//! ```
//!
//! The `<kind>` segment is always present (today: `inference`). New Target kinds
//! get their own subtree without renaming any existing keys. Renaming the
//! path (workspace, api-key, provider, model) or moving a bucket between
//! resources or intervals produces a fresh key, by design — changing
//! `capacity` / `refill_rate` does not.
use nanogateway_config::{BucketLeavesRef, BucketSet, Interval, LlmBuckets, RateLimitingConfig};
use nanogateway_core::{Resource, Target};

pub const KEY_PREFIX: &str = "nanogateway_rl";

/// The slice of request state needed for bucket-tree resolution. Borrowed
/// for the life of one pre-check call; never stored.
#[derive(Debug, Clone)]
pub struct RequestContext<'a> {
    /// Auth-derived identity. `None` for unauthenticated requests
    /// (only legal when `auth.required = false`).
    pub auth: Option<Authenticated<'a>>,
    /// What this request meters against. The walker dispatches on this to
    /// emit only the buckets that apply to the variant's subtree (e.g.
    /// `Target::Llm` walks `llm.providers.<p>.models.<m>`).
    pub target: &'a Target,
}

/// Identity bundle for an authenticated request. Organization, workspace,
/// and api-key always travel together: the api key is what resolves the
/// other two, so either all three are known or none are. Only `workspace`
/// and `api_key_public_id` participate in rate-limit tree walking;
/// `organization` rides along so downstream code (e.g. OTel span recording)
/// can attribute the request without an extra plumbing path.
#[derive(Debug, Clone)]
pub struct Authenticated<'a> {
    pub organization: &'a str,
    pub workspace: &'a str,
    pub api_key_public_id: &'a str,
}

/// One bucket that fires for the current request.
#[derive(Debug, Clone)]
pub struct MatchedBucket {
    /// Tree path used both as the storage key (alongside resource+interval)
    /// and as a human-readable identifier in 429 responses.
    pub path: String,
    pub resource: Resource,
    pub interval: Interval,
    pub capacity: u64,
    pub refill_rate: u64,
}

impl MatchedBucket {
    /// Stable storage key for this bucket. The Valkey backend uses this
    /// directly; `capacity` / `refill_rate` are passed alongside.
    pub fn storage_key(&self) -> String {
        let MatchedBucket {
            path,
            resource,
            interval,
            capacity: _,
            refill_rate: _,
        } = self;
        format!(
            "{KEY_PREFIX}:{}:{}:{}",
            path,
            resource.as_str(),
            interval.as_str(),
        )
    }
}

/// Walk the configured tree and return every bucket that applies to `ctx`.
///
/// Three tiers are visited in order — global, workspace, api-key — and
/// within each tier the walker dispatches on `ctx.target` to descend the
/// matching variant's subtree. Returned buckets carry their tree-path
/// label so the manager can plug them straight into a 429.
pub fn applicable_buckets(
    cfg: &RateLimitingConfig,
    ctx: &RequestContext<'_>,
) -> Vec<MatchedBucket> {
    let mut out = Vec::new();

    // Tier 1: global.
    push_bucket_set(&cfg.rules.global, "rules.global", ctx, &mut out);

    // Tiers 2 & 3 only fire for authenticated requests. Workspace and
    // api-key always travel together (the key resolves the workspace), so
    // one `if let` gates both tiers.
    if let Some(auth) = &ctx.auth {
        let ws = auth.workspace;
        let key = auth.api_key_public_id;

        // Tier 2: workspace.
        match cfg.rules.workspaces.get(ws) {
            Some(b) => push_bucket_set(b, &format!("rules.workspaces.{ws}"), ctx, &mut out),
            None => push_bucket_set(
                &cfg.defaults.workspaces.bucket_set,
                "defaults.workspaces",
                ctx,
                &mut out,
            ),
        }

        // Tier 3: api-key. Resolves independently of the workspace tier; per
        // the spec, `defaults.workspaces.<ws>.api_keys` fires whenever a key
        // from `<ws>` makes a request and has no explicit
        // `rules.api_keys.<key>` entry — regardless of whether the workspace
        // itself has a rule.
        if let Some(b) = cfg.rules.api_keys.get(key) {
            push_bucket_set(b, &format!("rules.api_keys.{key}"), ctx, &mut out);
        } else if let Some(p) = cfg.defaults.workspaces.per_workspace.get(ws) {
            push_bucket_set(
                &p.api_keys,
                &format!("defaults.workspaces.{ws}.api_keys"),
                ctx,
                &mut out,
            );
        } else {
            push_bucket_set(&cfg.defaults.api_keys, "defaults.api_keys", ctx, &mut out);
        }
    }

    out
}

fn push_bucket_set(
    set: &BucketSet,
    path_prefix: &str,
    ctx: &RequestContext<'_>,
    out: &mut Vec<MatchedBucket>,
) {
    // The match dispatch makes each Target variant own its own descent —
    // adding a future variant adds one arm here and one sibling field on
    // `BucketSet`, with no changes to existing LLM keys. The kind segment
    // is sourced from `Target::kind_str()` so it never drifts from the
    // single source of truth in `nanogateway-core`.
    match ctx.target {
        Target::Llm { provider, model } => {
            let kind_path = format!("{path_prefix}.{}", ctx.target.kind_str());
            push_llm(&set.inference, &kind_path, provider, model.as_deref(), out);
        }
    }
}

fn push_llm(
    llm: &LlmBuckets,
    llm_path: &str,
    provider: &str,
    model: Option<&str>,
    out: &mut Vec<MatchedBucket>,
) {
    push_leaves(&llm.leaves(), llm_path, out);
    if let Some(p) = llm.providers.get(provider) {
        let p_path = format!("{llm_path}.providers.{provider}");
        push_leaves(&p.leaves(), &p_path, out);
        if let Some(model) = model
            && let Some(m) = p.models.get(model)
        {
            let m_path = format!("{p_path}.models.{model}");
            push_leaves(&m.leaves(), &m_path, out);
        }
    }
}

fn push_leaves(leaves: &BucketLeavesRef<'_>, path_prefix: &str, out: &mut Vec<MatchedBucket>) {
    for (name, spec, resource, interval) in leaves.iter_configured() {
        let bucket = spec.resolve(interval);
        out.push(MatchedBucket {
            path: format!("{path_prefix}.{name}"),
            resource,
            interval,
            capacity: bucket.capacity,
            refill_rate: bucket.refill_rate,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_from(toml_str: &str) -> RateLimitingConfig {
        toml::from_str(toml_str).expect("parse")
    }

    fn ctx<'a>(auth: Option<(&'a str, &'a str)>, target: &'a Target) -> RequestContext<'a> {
        RequestContext {
            auth: auth.map(|(workspace, api_key_public_id)| Authenticated {
                organization: "test_org",
                workspace,
                api_key_public_id,
            }),
            target,
        }
    }

    fn llm(provider: &str, model: Option<&str>) -> Target {
        Target::Llm {
            provider: provider.to_owned(),
            model: model.map(str::to_owned),
        }
    }

    fn paths(buckets: &[MatchedBucket]) -> Vec<String> {
        buckets.iter().map(|b| b.path.clone()).collect()
    }

    #[test]
    fn no_rules_no_buckets() {
        let cfg = RateLimitingConfig::default();
        let t = llm("openai", None);
        let c = ctx(None, &t);
        assert!(applicable_buckets(&cfg, &c).is_empty());
    }

    #[test]
    fn global_only_fires_for_unauthenticated_request() {
        let cfg = cfg_from(
            r#"
            enabled = true
            [rules.global.inference]
            requests_per_minute = 100
            "#,
        );
        let t = llm("openai", None);
        let c = ctx(None, &t);
        let b = applicable_buckets(&cfg, &c);
        assert_eq!(
            paths(&b),
            vec!["rules.global.inference.requests_per_minute"]
        );
        assert_eq!(b[0].capacity, 100);
        assert_eq!(b[0].refill_rate, 100);
    }

    #[test]
    fn explicit_workspace_rule_overrides_workspace_default() {
        let cfg = cfg_from(
            r#"
            enabled = true
            [rules.workspaces."acme".inference]
            requests_per_minute = 100
            [defaults.workspaces.inference]
            requests_per_minute = 50
            "#,
        );
        let t = llm("openai", None);
        let c = ctx(Some(("acme", "pk_test")), &t);
        let b = applicable_buckets(&cfg, &c);
        assert_eq!(
            paths(&b),
            vec!["rules.workspaces.acme.inference.requests_per_minute"],
        );
    }

    #[test]
    fn workspace_default_fires_when_no_explicit_rule() {
        let cfg = cfg_from(
            r#"
            enabled = true
            [defaults.workspaces.inference]
            requests_per_minute = 50
            "#,
        );
        let t = llm("openai", None);
        let c = ctx(Some(("acme", "pk_test")), &t);
        let b = applicable_buckets(&cfg, &c);
        assert_eq!(
            paths(&b),
            vec!["defaults.workspaces.inference.requests_per_minute"],
        );
    }

    #[test]
    fn api_key_tier_resolution_precedence() {
        // Three tiers, resolved by precedence: explicit api-key rule wins,
        // then per-workspace api-key default, then global api-key default.
        let cfg = cfg_from(
            r#"
            enabled = true
            [rules.api_keys."pk_explicit".inference]
            requests_per_minute = 1
            [defaults.workspaces."acme".api_keys.inference]
            requests_per_minute = 2
            [defaults.api_keys.inference]
            requests_per_minute = 3
            "#,
        );

        let t = llm("openai", None);
        let c = ctx(Some(("acme", "pk_explicit")), &t);
        let p = paths(&applicable_buckets(&cfg, &c));
        assert_eq!(
            p,
            vec!["rules.api_keys.pk_explicit.inference.requests_per_minute"],
        );

        let c = ctx(Some(("acme", "pk_acme_other")), &t);
        let p = paths(&applicable_buckets(&cfg, &c));
        assert_eq!(
            p,
            vec!["defaults.workspaces.acme.api_keys.inference.requests_per_minute"],
        );

        let c = ctx(Some(("other_ws", "pk_unknown")), &t);
        let p = paths(&applicable_buckets(&cfg, &c));
        assert_eq!(p, vec!["defaults.api_keys.inference.requests_per_minute"],);
    }

    #[test]
    fn provider_scope_only_fires_for_that_provider() {
        let cfg = cfg_from(
            r#"
            enabled = true
            [rules.global.inference]
            requests_per_minute = 100
            providers."openai".requests_per_minute = 50
            providers."anthropic".requests_per_minute = 25
            "#,
        );
        let openai_t = llm("openai", None);
        let openai = applicable_buckets(&cfg, &ctx(None, &openai_t));
        assert_eq!(
            paths(&openai),
            vec![
                "rules.global.inference.requests_per_minute",
                "rules.global.inference.providers.openai.requests_per_minute",
            ],
        );

        let google_t = llm("google", None);
        let google = applicable_buckets(&cfg, &ctx(None, &google_t));
        assert_eq!(
            paths(&google),
            vec!["rules.global.inference.requests_per_minute"],
        );
    }

    #[test]
    fn model_scope_only_fires_for_that_model() {
        let cfg = cfg_from(
            r#"
            enabled = true
            [rules.global.inference]
            providers."openai".models."gpt-5-mini".requests_per_minute = 10
            "#,
        );
        let small_t = llm("openai", Some("gpt-5-mini"));
        let small = applicable_buckets(&cfg, &ctx(None, &small_t));
        assert_eq!(
            paths(&small),
            vec!["rules.global.inference.providers.openai.models.gpt-5-mini.requests_per_minute"],
        );

        let big_t = llm("openai", Some("gpt-5"));
        let big = applicable_buckets(&cfg, &ctx(None, &big_t));
        assert!(big.is_empty());
    }

    #[test]
    fn all_three_tiers_fire_simultaneously() {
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
        let t = llm("openai", None);
        let c = ctx(Some(("acme", "pk_abc")), &t);
        let p = paths(&applicable_buckets(&cfg, &c));
        assert_eq!(
            p,
            vec![
                "rules.global.inference.requests_per_minute",
                "rules.workspaces.acme.inference.requests_per_minute",
                "rules.api_keys.pk_abc.inference.requests_per_minute",
            ],
        );
    }

    #[test]
    fn storage_key_is_stable() {
        let cfg = cfg_from(
            r#"
            enabled = true
            [rules.global.inference]
            requests_per_minute = 100
            "#,
        );
        let t = llm("openai", None);
        let c = ctx(None, &t);
        let b = applicable_buckets(&cfg, &c);
        assert_eq!(
            b[0].storage_key(),
            "nanogateway_rl:rules.global.inference.requests_per_minute:requests:minute",
        );
    }

    /// Snapshot of the exact storage-key shape the issue specifies. Pins
    /// every fragment (tier, `inference` kind, providers/models dimensions,
    /// bucket name, resource suffix, interval suffix) so a regression in
    /// any one of them shows up as a one-line diff against this byte
    /// string rather than a surprise on first Valkey deploy.
    #[test]
    fn storage_key_snapshot_for_provider_and_model() {
        let cfg = cfg_from(
            r#"
            enabled = true
            [rules.global.inference]
            providers."openai".models."gpt-5".requests_per_minute = 100
            "#,
        );
        let t = llm("openai", Some("gpt-5"));
        let c = ctx(None, &t);
        let b = applicable_buckets(&cfg, &c);
        assert_eq!(
            b[0].storage_key(),
            "nanogateway_rl:rules.global.inference.providers.openai.models.gpt-5.requests_per_minute:requests:minute",
        );
    }

    /// Snapshot for the token bucket: confirms the `:tokens:` suffix lives
    /// in the storage key for `tokens_per_*` fields. Pairs with the
    /// requests snapshot above so any drift between the field-name → suffix
    /// mapping is caught immediately.
    #[test]
    fn storage_key_snapshot_for_tokens() {
        let cfg = cfg_from(
            r#"
            enabled = true
            [rules.global.inference]
            tokens_per_minute = 1000
            "#,
        );
        let t = llm("openai", None);
        let c = ctx(None, &t);
        let b = applicable_buckets(&cfg, &c);
        assert_eq!(
            b[0].storage_key(),
            "nanogateway_rl:rules.global.inference.tokens_per_minute:tokens:minute",
        );
    }

    /// Per the refactor: every emitted bucket path must carry the kind
    /// segment (`inference` today) between the tier and the dimensions, so future
    /// Target kinds get their own subtree without colliding with LLM keys.
    #[test]
    fn every_emitted_path_carries_the_kind_segment() {
        let cfg = cfg_from(
            r#"
            enabled = true
            [rules.global.inference]
            requests_per_minute = 100
            providers."openai".requests_per_minute = 50
            providers."openai".models."gpt-5".requests_per_minute = 10
            [rules.workspaces."acme".inference]
            requests_per_minute = 200
            [rules.api_keys."pk_abc".inference]
            requests_per_minute = 20
            [defaults.workspaces.inference]
            requests_per_minute = 70
            [defaults.workspaces."other_ws".api_keys.inference]
            requests_per_minute = 30
            [defaults.api_keys.inference]
            requests_per_minute = 5
            "#,
        );
        // Walk every tier from a few different contexts so the union of
        // paths exercises every level of the tree.
        let openai_with_model = llm("openai", Some("gpt-5"));
        let openai_no_model = llm("openai", None);
        let other_provider = llm("anthropic", None);

        let mut all_paths: Vec<String> = Vec::new();
        for (auth, target) in [
            (None, &openai_with_model),
            (Some(("acme", "pk_abc")), &openai_with_model),
            (Some(("acme", "pk_unknown")), &openai_no_model),
            (Some(("other_ws", "pk_unknown")), &openai_no_model),
            (Some(("other_ws", "pk_orphan")), &other_provider),
            (Some(("nobody", "pk_nobody")), &other_provider),
        ] {
            let c = ctx(auth, target);
            for b in applicable_buckets(&cfg, &c) {
                all_paths.push(b.path);
            }
        }

        assert!(
            !all_paths.is_empty(),
            "test harness must hit at least one bucket"
        );
        // Every emitted path has at minimum `<tier>.inference.<bucket_name>`, so
        // the segment must be wrapped with dots on both sides.
        for path in &all_paths {
            assert!(
                path.contains(".inference."),
                "every emitted path must carry the `.inference.` kind segment, got `{path}`",
            );
        }
    }

    /// Auth-disabled requests skip both the workspace tier and the api-key
    /// tier, even when those tiers carry configured rules and defaults. Only
    /// `rules.global` may fire. Protects the `workspace = None` proxy path
    /// from accidentally matching workspace / api-key bucket sets.
    #[test]
    fn unauthenticated_request_skips_workspace_and_api_key_tiers() {
        let cfg = cfg_from(
            r#"
            enabled = true
            [rules.workspaces."acme".inference]
            requests_per_minute = 100
            [rules.api_keys."pk_abc".inference]
            requests_per_minute = 10
            [defaults.workspaces.inference]
            requests_per_minute = 50
            [defaults.workspaces."acme".api_keys.inference]
            requests_per_minute = 25
            [defaults.api_keys.inference]
            requests_per_minute = 5
            "#,
        );
        let t = llm("openai", None);
        let c = ctx(None, &t);
        assert!(
            applicable_buckets(&cfg, &c).is_empty(),
            "unauthenticated request must not fire workspace or api-key tiers",
        );
    }

    /// Storage keys must be derived from `(path, resource, interval)` only —
    /// changing `capacity` or `refill_rate` in TOML must NOT shift the key,
    /// otherwise an operator edit would silently reset every active bucket.
    #[test]
    fn storage_key_is_independent_of_capacity_and_refill_rate() {
        let shorthand = cfg_from(
            r#"
            enabled = true
            [rules.global.inference]
            requests_per_minute = 100
            "#,
        );
        let expanded_same_cap = cfg_from(
            r#"
            enabled = true
            [rules.global.inference]
            requests_per_minute = { capacity = 100, refill_rate = 25 }
            "#,
        );
        let expanded_other_cap = cfg_from(
            r#"
            enabled = true
            [rules.global.inference]
            requests_per_minute = { capacity = 999, refill_rate = 10 }
            "#,
        );
        let t = llm("openai", None);
        let c = ctx(None, &t);
        let key_short = applicable_buckets(&shorthand, &c)[0].storage_key();
        let key_same = applicable_buckets(&expanded_same_cap, &c)[0].storage_key();
        let key_other = applicable_buckets(&expanded_other_cap, &c)[0].storage_key();
        assert_eq!(
            key_short, key_same,
            "shorthand vs expanded with matching capacity must hash to same key",
        );
        assert_eq!(
            key_short, key_other,
            "changing capacity / refill_rate must not change the storage key",
        );
    }

    /// Inverse of the stability test: shifting any of `path`, `resource`, or
    /// `interval` MUST produce a fresh key. Three independent edits, three
    /// distinct keys.
    #[test]
    fn storage_key_changes_when_path_or_resource_or_interval_changes() {
        let base = cfg_from(
            r#"
            enabled = true
            [rules.global.inference]
            requests_per_minute = 100
            "#,
        );
        let renamed_path = cfg_from(
            r#"
            enabled = true
            [rules.workspaces."acme".inference]
            requests_per_minute = 100
            "#,
        );
        let other_resource = cfg_from(
            r#"
            enabled = true
            [rules.global.inference]
            tokens_per_minute = 100
            "#,
        );
        let other_interval = cfg_from(
            r#"
            enabled = true
            [rules.global.inference]
            requests_per_hour = 100
            "#,
        );
        let t = llm("openai", None);
        let base_key = applicable_buckets(&base, &ctx(None, &t))[0].storage_key();
        let renamed_key =
            applicable_buckets(&renamed_path, &ctx(Some(("acme", "pk_test")), &t))[0].storage_key();
        let resource_key = applicable_buckets(&other_resource, &ctx(None, &t))[0].storage_key();
        let interval_key = applicable_buckets(&other_interval, &ctx(None, &t))[0].storage_key();
        assert_ne!(
            base_key, renamed_key,
            "moving to a different scope path must change the key"
        );
        assert_ne!(
            base_key, resource_key,
            "switching resource must change the key"
        );
        assert_ne!(
            base_key, interval_key,
            "switching interval must change the key"
        );
    }
}
