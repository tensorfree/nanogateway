//! `[rate_limiting]` configuration.
//!
//! Layout:
//!
//! ```text
//! [rate_limiting]                   # top-level (enabled + rules)
//! [rate_limiting.rules.<name>]      # one block per named rule
//! ```
//!
//! Each rule lists one or more resource fields (e.g. `requests_per_minute = 100`
//! or `tokens_per_hour = { capacity = 1_000_000, refill_rate = 100_000 }`) plus
//! an optional `scope` array selecting which requests the rule applies to.
//!
//! ## Backend
//!
//! When `enabled = true` the gateway connects to a Valkey/Redis instance at
//! startup using these environment variables:
//!
//! - `NANOGATEWAY_VALKEY_URL` &mdash; required (e.g. `redis://localhost:6379`)
//! - `NANOGATEWAY_VALKEY_CONNECTION_POOL_SIZE` &mdash; optional, defaults to 10
//! - `NANOGATEWAY_VALKEY_COMMAND_TIMEOUT_MS` &mdash; optional, defaults to 250
//!
//! Missing URL or initial-connect failure is a hard startup error (fail-closed).

use crate::SpecialRouteKind;
use crate::auth::AuthConfig;
use crate::literal_or_regex::LiteralOrRegex;
use crate::user_identifier::UserIdentifier;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// TOML shape for `[rate_limiting]`.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RateLimitingConfig {
    /// Master switch. Off by default. Turning it on requires
    /// `NANOGATEWAY_VALKEY_URL` to be set at startup; otherwise the gateway
    /// fails to start.
    #[serde(default)]
    pub enabled: bool,

    /// Named rules: `[rate_limiting.rules.<name>]`. Each entry is independent;
    /// all matching rules are evaluated together at request time.
    #[serde(default)]
    pub rules: HashMap<UserIdentifier, RateLimitingRule>,
}

/// A single named rule. At least one resource field must be set when the rule
/// is loaded at startup; absence of all resource fields is rejected by the
/// validation pass in [`RateLimitingConfig::validate`].
#[derive(Debug, Serialize)]
pub struct RateLimitingRule {
    pub buckets: Vec<RuleBucket>,
    pub scope: Vec<RateLimitingScope>,
}

/// One `(resource, interval)` slot inside a rule.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RuleBucket {
    pub resource: Resource,
    pub interval: Interval,
    pub spec: BucketSpec,
}

impl RuleBucket {
    /// Resolves the bucket spec to a concrete capacity / refill rate.
    pub fn bucket(&self) -> Bucket {
        self.spec.resolve(self.interval)
    }
}

/// Resource kind that a rule meters.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Resource {
    Requests,
    Tokens,
}

impl Resource {
    pub fn as_str(self) -> &'static str {
        match self {
            Resource::Requests => "requests",
            Resource::Tokens => "tokens",
        }
    }
}

/// Refill interval. Time windows are aligned to wall-clock boundaries
/// (UTC): hour=HH:00, day=00:00, week=Monday 00:00, month=1st 00:00.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Interval {
    Second,
    Minute,
    Hour,
    Day,
    Week,
    Month,
}

impl Interval {
    pub fn as_str(self) -> &'static str {
        match self {
            Interval::Second => "second",
            Interval::Minute => "minute",
            Interval::Hour => "hour",
            Interval::Day => "day",
            Interval::Week => "week",
            Interval::Month => "month",
        }
    }
}

/// Bucket configuration as written in TOML.
///
/// Shorthand `requests_per_minute = 100` parses as [`BucketSpec::Shorthand`]
/// and expands to `{ capacity = 100, refill_rate = 100 }`. The full table
/// form decouples burst capacity from steady-state refill:
/// `tokens_per_minute = { capacity = 100_000, refill_rate = 10_000 }`.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(untagged)]
pub enum BucketSpec {
    Shorthand(u64),
    Expanded(ExpandedBucket),
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ExpandedBucket {
    pub capacity: u64,
    pub refill_rate: u64,
}

/// Resolved bucket parameters used by the runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bucket {
    pub capacity: u64,
    pub refill_rate: u64,
    pub interval: Interval,
}

impl BucketSpec {
    pub fn resolve(&self, interval: Interval) -> Bucket {
        match self {
            BucketSpec::Shorthand(n) => Bucket {
                capacity: *n,
                refill_rate: *n,
                interval,
            },
            BucketSpec::Expanded(e) => Bucket {
                capacity: e.capacity,
                refill_rate: e.refill_rate,
                interval,
            },
        }
    }
}

/// One element of a rule's `scope` array. Exactly one scope kind per entry —
/// validated at parse time via [`RawRateLimitingScope::try_into`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum RateLimitingScope {
    Tag {
        tag_key: String,
        tag_value: TagValue,
    },
    Workspace {
        workspace: WorkspaceValue,
    },
    ApiKey {
        api_key_public_id: ApiKeyValue,
    },
    Provider {
        provider: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    SpecialRoute {
        special_route: SpecialRouteKind,
    },
    CustomRoute {
        custom_route: LiteralOrRegex,
    },
}

/// Discriminant identifying which scope kind a [`RateLimitingScope`] is. Used
/// by validation to detect duplicate scope kinds within a single rule (all
/// kinds except [`ScopeKind::Tag`] must be unique per rule).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScopeKind {
    Tag,
    Workspace,
    ApiKey,
    Provider,
    SpecialRoute,
    CustomRoute,
}

impl RateLimitingScope {
    pub fn kind(&self) -> ScopeKind {
        match self {
            RateLimitingScope::Tag { .. } => ScopeKind::Tag,
            RateLimitingScope::Workspace { .. } => ScopeKind::Workspace,
            RateLimitingScope::ApiKey { .. } => ScopeKind::ApiKey,
            RateLimitingScope::Provider { .. } => ScopeKind::Provider,
            RateLimitingScope::SpecialRoute { .. } => ScopeKind::SpecialRoute,
            RateLimitingScope::CustomRoute { .. } => ScopeKind::CustomRoute,
        }
    }

    /// If this scope can only be evaluated for an authenticated request,
    /// returns the TOML field name used inside the scope entry (e.g.
    /// `"api_key_public_id"`); returns `None` otherwise. The exhaustive
    /// match forces every new variant to opt in or out explicitly, and the
    /// returned string drives `validate`'s error message so the field name
    /// stays in sync with the data.
    pub fn auth_required_field(&self) -> Option<&'static str> {
        match self {
            RateLimitingScope::ApiKey { .. } => Some("api_key_public_id"),
            RateLimitingScope::Tag { .. }
            | RateLimitingScope::Workspace { .. }
            | RateLimitingScope::Provider { .. }
            | RateLimitingScope::SpecialRoute { .. }
            | RateLimitingScope::CustomRoute { .. } => None,
        }
    }
}

const SENTINEL_EACH: &str = "tensorzero::each";
const SENTINEL_TOTAL: &str = "tensorzero::total";

/// Value selector for `tag_value`. Tags are the only scope that admits the
/// `::total` sentinel (per spec).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TagValue {
    /// Match any value; each distinct value gets its own bucket.
    Each,
    /// Match any value; all values share one bucket.
    Total,
    /// Match this exact value.
    Concrete(String),
}

/// Value selector for `workspace`. Supports `::each` but not `::total`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceValue {
    Each,
    Concrete(String),
}

/// Value selector for `api_key_public_id`. Supports `::each` but not `::total`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiKeyValue {
    Each,
    Concrete(String),
}

impl<'de> Deserialize<'de> for TagValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Ok(match s.as_str() {
            SENTINEL_EACH => TagValue::Each,
            SENTINEL_TOTAL => TagValue::Total,
            _ => TagValue::Concrete(s),
        })
    }
}

impl Serialize for TagValue {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(match self {
            TagValue::Each => SENTINEL_EACH,
            TagValue::Total => SENTINEL_TOTAL,
            TagValue::Concrete(s) => s.as_str(),
        })
    }
}

impl<'de> Deserialize<'de> for WorkspaceValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        match s.as_str() {
            SENTINEL_EACH => Ok(WorkspaceValue::Each),
            SENTINEL_TOTAL => Err(serde::de::Error::custom(
                "`workspace` does not support `tensorzero::total` — omit the scope to apply across all workspaces",
            )),
            "" => Err(serde::de::Error::custom(
                "`workspace` must be a non-empty string",
            )),
            _ => Ok(WorkspaceValue::Concrete(s)),
        }
    }
}

impl Serialize for WorkspaceValue {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(match self {
            WorkspaceValue::Each => SENTINEL_EACH,
            WorkspaceValue::Concrete(s) => s.as_str(),
        })
    }
}

impl<'de> Deserialize<'de> for ApiKeyValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        match s.as_str() {
            SENTINEL_EACH => Ok(ApiKeyValue::Each),
            SENTINEL_TOTAL => Err(serde::de::Error::custom(
                "`api_key_public_id` does not support `tensorzero::total` — omit the scope to apply across all api keys",
            )),
            "" => Err(serde::de::Error::custom(
                "`api_key_public_id` must be a non-empty string",
            )),
            _ => Ok(ApiKeyValue::Concrete(s)),
        }
    }
}

impl Serialize for ApiKeyValue {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(match self {
            ApiKeyValue::Each => SENTINEL_EACH,
            ApiKeyValue::Concrete(s) => s.as_str(),
        })
    }
}

// --- Deserialization: RateLimitingRule via Raw* + TryFrom ---

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRateLimitingRule {
    #[serde(default)]
    requests_per_second: Option<BucketSpec>,
    #[serde(default)]
    requests_per_minute: Option<BucketSpec>,
    #[serde(default)]
    requests_per_hour: Option<BucketSpec>,
    #[serde(default)]
    requests_per_day: Option<BucketSpec>,
    #[serde(default)]
    requests_per_week: Option<BucketSpec>,
    #[serde(default)]
    requests_per_month: Option<BucketSpec>,
    #[serde(default)]
    tokens_per_second: Option<BucketSpec>,
    #[serde(default)]
    tokens_per_minute: Option<BucketSpec>,
    #[serde(default)]
    tokens_per_hour: Option<BucketSpec>,
    #[serde(default)]
    tokens_per_day: Option<BucketSpec>,
    #[serde(default)]
    tokens_per_week: Option<BucketSpec>,
    #[serde(default)]
    tokens_per_month: Option<BucketSpec>,
    #[serde(default)]
    scope: Vec<RawRateLimitingScope>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRateLimitingScope {
    #[serde(default)]
    tag_key: Option<String>,
    #[serde(default)]
    tag_value: Option<TagValue>,
    #[serde(default)]
    workspace: Option<WorkspaceValue>,
    #[serde(default)]
    api_key_public_id: Option<ApiKeyValue>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    special_route: Option<SpecialRouteKind>,
    #[serde(default)]
    custom_route: Option<LiteralOrRegex>,
}

impl<'de> Deserialize<'de> for RateLimitingRule {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = RawRateLimitingRule::deserialize(deserializer)?;
        raw.try_into().map_err(serde::de::Error::custom)
    }
}

impl TryFrom<RawRateLimitingScope> for RateLimitingScope {
    type Error = String;

    fn try_from(raw: RawRateLimitingScope) -> Result<Self, Self::Error> {
        // Destructure so adding a new field to `RawRateLimitingScope` forces an
        // update here (and to the `kinds` list below).
        let RawRateLimitingScope {
            tag_key,
            tag_value,
            workspace,
            api_key_public_id,
            provider,
            model,
            special_route,
            custom_route,
        } = raw;

        // `model` only makes sense alongside `provider`.
        if model.is_some() && provider.is_none() {
            return Err("`model` requires `provider` in the same scope entry".into());
        }

        // The non-tag scope kinds are mutually exclusive within a single entry;
        // `model` is allowed alongside `provider`.
        let mut kinds: Vec<&'static str> = Vec::new();
        let has_tag = tag_key.is_some() || tag_value.is_some();
        if has_tag {
            kinds.push("tag_key/tag_value");
        }
        if workspace.is_some() {
            kinds.push("workspace");
        }
        if api_key_public_id.is_some() {
            kinds.push("api_key_public_id");
        }
        if provider.is_some() {
            kinds.push("provider");
        }
        if special_route.is_some() {
            kinds.push("special_route");
        }
        if custom_route.is_some() {
            kinds.push("custom_route");
        }
        if kinds.is_empty() {
            return Err("scope entry has no fields".into());
        }
        if kinds.len() > 1 {
            return Err(format!(
                "scope entry mixes incompatible fields: {}",
                kinds.join(", ")
            ));
        }

        if has_tag {
            let tag_key =
                tag_key.ok_or("`tag_value` requires `tag_key` in the same scope entry")?;
            let tag_value =
                tag_value.ok_or("`tag_key` requires `tag_value` in the same scope entry")?;
            if tag_key.is_empty() {
                return Err("`tag_key` must be a non-empty string".into());
            }
            return Ok(RateLimitingScope::Tag { tag_key, tag_value });
        }
        if let Some(workspace) = workspace {
            return Ok(RateLimitingScope::Workspace { workspace });
        }
        if let Some(api_key_public_id) = api_key_public_id {
            return Ok(RateLimitingScope::ApiKey { api_key_public_id });
        }
        if let Some(provider) = provider {
            if provider.is_empty() {
                return Err("`provider` must be a non-empty string".into());
            }
            if let Some(ref m) = model
                && m.is_empty()
            {
                return Err("`model` must be a non-empty string".into());
            }
            return Ok(RateLimitingScope::Provider { provider, model });
        }
        if let Some(special_route) = special_route {
            return Ok(RateLimitingScope::SpecialRoute { special_route });
        }
        if let Some(custom_route) = custom_route {
            return Ok(RateLimitingScope::CustomRoute { custom_route });
        }
        // Unreachable: kinds was non-empty and we matched all six branches.
        Err("internal error: scope had a recognized field but matched no branch".into())
    }
}

impl<'de> Deserialize<'de> for RateLimitingScope {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = RawRateLimitingScope::deserialize(deserializer)?;
        raw.try_into().map_err(serde::de::Error::custom)
    }
}

impl TryFrom<RawRateLimitingRule> for RateLimitingRule {
    type Error = String;

    fn try_from(raw: RawRateLimitingRule) -> Result<Self, Self::Error> {
        let buckets = collect_buckets(&raw);

        // Convert scopes and validate uniqueness of non-tag scope kinds and
        // uniqueness of tag_keys across tag scopes.
        let scope = raw
            .scope
            .into_iter()
            .map(RateLimitingScope::try_from)
            .collect::<Result<Vec<_>, _>>()?;

        let mut seen_non_tag: HashSet<ScopeKind> = HashSet::new();
        let mut seen_tag_keys: HashSet<&str> = HashSet::new();
        for s in &scope {
            match s {
                RateLimitingScope::Tag { tag_key, .. } => {
                    if !seen_tag_keys.insert(tag_key.as_str()) {
                        return Err(format!(
                            "duplicate tag_key `{tag_key}` in rule scope; each tag_key may appear at most once per rule",
                        ));
                    }
                }
                other => {
                    let k = other.kind();
                    if !seen_non_tag.insert(k) {
                        return Err(format!(
                            "duplicate scope kind `{k:?}` in rule; each non-tag scope may appear at most once per rule",
                        ));
                    }
                }
            }
        }

        Ok(RateLimitingRule { buckets, scope })
    }
}

/// Flatten the per-`Resource × Interval` `requests_per_*` / `tokens_per_*`
/// fields on a raw rule into a single `Vec<RuleBucket>`, skipping fields the
/// user left unset.
fn collect_buckets(raw: &RawRateLimitingRule) -> Vec<RuleBucket> {
    // Destructure so adding a new `<resource>_per_<interval>` field to
    // `RawRateLimitingRule` forces an update here.
    let RawRateLimitingRule {
        requests_per_second,
        requests_per_minute,
        requests_per_hour,
        requests_per_day,
        requests_per_week,
        requests_per_month,
        tokens_per_second,
        tokens_per_minute,
        tokens_per_hour,
        tokens_per_day,
        tokens_per_week,
        tokens_per_month,
        scope: _,
    } = raw;

    let mut out = Vec::with_capacity(2);
    let push = |out: &mut Vec<RuleBucket>,
                spec: &Option<BucketSpec>,
                resource: Resource,
                interval: Interval| {
        if let Some(spec) = spec {
            out.push(RuleBucket {
                resource,
                interval,
                spec: spec.clone(),
            });
        }
    };
    push(
        &mut out,
        requests_per_second,
        Resource::Requests,
        Interval::Second,
    );
    push(
        &mut out,
        requests_per_minute,
        Resource::Requests,
        Interval::Minute,
    );
    push(
        &mut out,
        requests_per_hour,
        Resource::Requests,
        Interval::Hour,
    );
    push(
        &mut out,
        requests_per_day,
        Resource::Requests,
        Interval::Day,
    );
    push(
        &mut out,
        requests_per_week,
        Resource::Requests,
        Interval::Week,
    );
    push(
        &mut out,
        requests_per_month,
        Resource::Requests,
        Interval::Month,
    );
    push(
        &mut out,
        tokens_per_second,
        Resource::Tokens,
        Interval::Second,
    );
    push(
        &mut out,
        tokens_per_minute,
        Resource::Tokens,
        Interval::Minute,
    );
    push(&mut out, tokens_per_hour, Resource::Tokens, Interval::Hour);
    push(&mut out, tokens_per_day, Resource::Tokens, Interval::Day);
    push(&mut out, tokens_per_week, Resource::Tokens, Interval::Week);
    push(
        &mut out,
        tokens_per_month,
        Resource::Tokens,
        Interval::Month,
    );
    out
}

impl RateLimitingConfig {
    /// Cross-field validation. Called from `Config::from_file` after parsing.
    /// Backend reachability (i.e. that `NANOGATEWAY_VALKEY_URL` is set and
    /// the gateway can connect) is checked separately during startup, in
    /// `nanogateway::main`, so this stays a pure-config validation here.
    ///
    /// Cross-section invariants checked here:
    /// - Any rule whose scope can only be evaluated for authenticated
    ///   requests (see [`RateLimitingScope::auth_required_field`]) requires
    ///   `auth.required = true`. The matching runtime guard in
    ///   `nanogateway-rate-limiting::scope` fails closed if this invariant
    ///   is ever violated.
    pub fn validate(&self, auth: &AuthConfig) -> Result<(), String> {
        if !self.enabled {
            // Rules can be present but inert; skip strict validation.
            return Ok(());
        }
        for (name, rule) in &self.rules {
            if rule.buckets.is_empty() {
                return Err(format!(
                    "rate-limiting rule `{name}` has no resource limits (set at least one `requests_per_X` or `tokens_per_X`)",
                ));
            }
            if !auth.required {
                let mut fields: Vec<&'static str> = rule
                    .scope
                    .iter()
                    .filter_map(RateLimitingScope::auth_required_field)
                    .collect();
                fields.sort_unstable();
                fields.dedup();
                if !fields.is_empty() {
                    let list = fields
                        .iter()
                        .map(|f| format!("`{f}`"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    return Err(format!(
                        "rate-limiting rule `{name}` has scope entries that require an authenticated request ({list}), but `auth.required` is false; set `auth.required = true` or remove those scope entries",
                    ));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(toml_str: &str) -> RateLimitingConfig {
        toml::from_str(toml_str).expect("parse")
    }

    fn auth_required() -> AuthConfig {
        AuthConfig {
            required: true,
            ..AuthConfig::default()
        }
    }

    fn auth_unrequired() -> AuthConfig {
        AuthConfig::default()
    }

    #[test]
    fn defaults() {
        let cfg: RateLimitingConfig = toml::from_str("").expect("empty parses");
        assert!(!cfg.enabled);
        assert!(cfg.rules.is_empty());
        cfg.validate(&auth_unrequired())
            .expect("disabled config is always valid");
    }

    #[test]
    fn enabled_alone_is_valid_at_config_layer() {
        // Backend reachability is enforced at startup (env var present +
        // initial connect succeeds), not here at config-parse time.
        let cfg = parse("enabled = true");
        cfg.validate(&auth_unrequired())
            .expect("enabled with no rules is parse-valid");
    }

    #[test]
    fn redis_block_rejected_as_unknown_field() {
        // Backend config moved to env vars (NANOGATEWAY_VALKEY_*). The TOML
        // section is no longer accepted — `deny_unknown_fields` catches it
        // as a typo or stale config.
        let err = toml::from_str::<RateLimitingConfig>(
            r#"
            enabled = true
            [redis]
            url = "redis://localhost:6379"
            "#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("redis"));
    }

    #[test]
    fn shorthand_bucket() {
        let cfg = parse(
            r#"
            [rules.my_rule]
            requests_per_minute = 100
            "#,
        );
        let rule = &cfg.rules["my_rule"];
        assert_eq!(rule.buckets.len(), 1);
        let b = &rule.buckets[0];
        assert_eq!(b.resource, Resource::Requests);
        assert_eq!(b.interval, Interval::Minute);
        assert_eq!(b.bucket().capacity, 100);
        assert_eq!(b.bucket().refill_rate, 100);
    }

    #[test]
    fn expanded_bucket() {
        let cfg = parse(
            r#"
            [rules.my_rule]
            tokens_per_hour = { capacity = 1_000_000, refill_rate = 100_000 }
            "#,
        );
        let b = &cfg.rules["my_rule"].buckets[0];
        assert_eq!(b.resource, Resource::Tokens);
        assert_eq!(b.interval, Interval::Hour);
        assert_eq!(b.bucket().capacity, 1_000_000);
        assert_eq!(b.bucket().refill_rate, 100_000);
    }

    #[test]
    fn multiple_buckets_per_rule() {
        let cfg = parse(
            r#"
            [rules.my_rule]
            requests_per_minute = 10
            tokens_per_hour = 5000
            "#,
        );
        let rule = &cfg.rules["my_rule"];
        assert_eq!(rule.buckets.len(), 2);
        let resources: HashSet<_> = rule
            .buckets
            .iter()
            .map(|b| (b.resource, b.interval))
            .collect();
        assert!(resources.contains(&(Resource::Requests, Interval::Minute)));
        assert!(resources.contains(&(Resource::Tokens, Interval::Hour)));
    }

    #[test]
    fn empty_rule_rejected_when_enabled() {
        let cfg = parse(
            r#"
            enabled = true
            [rules.empty]
            "#,
        );
        let err = cfg.validate(&auth_required()).unwrap_err();
        assert!(err.contains("empty"), "got: {err}");
    }

    #[test]
    fn empty_rule_ok_when_disabled() {
        let cfg = parse(
            r#"
            [rules.empty]
            "#,
        );
        cfg.validate(&auth_unrequired())
            .expect("disabled validates");
    }

    #[test]
    fn api_key_scope_requires_auth_required() {
        // A rule scoped by api_key cannot work for unauthenticated requests
        // — there is no key to bucket against. Reject this combination at
        // startup rather than silently letting the rule never fire (or, post
        // runtime-guard, rather than failing every anonymous request 503).
        let cfg = parse(
            r#"
            enabled = true
            [rules.per_key]
            requests_per_minute = 100
            scope = [{ api_key_public_id = "tensorzero::each" }]
            "#,
        );
        let err = cfg.validate(&auth_unrequired()).unwrap_err();
        assert!(err.contains("per_key"), "rule name in message: {err}");
        assert!(err.contains("api_key"), "scope kind in message: {err}");
        assert!(
            err.contains("auth.required"),
            "remediation in message: {err}"
        );
    }

    #[test]
    fn api_key_scope_ok_when_auth_required() {
        let cfg = parse(
            r#"
            enabled = true
            [rules.per_key]
            requests_per_minute = 100
            scope = [{ api_key_public_id = "tensorzero::each" }]
            "#,
        );
        cfg.validate(&auth_required())
            .expect("api_key scope is fine when auth is required");
    }

    #[test]
    fn api_key_scope_ignored_when_rate_limiting_disabled() {
        // Rules are inert when `enabled = false`; cross-validation is
        // suppressed to match the existing skip-on-disabled behavior for the
        // empty-bucket check.
        let cfg = parse(
            r#"
            [rules.per_key]
            requests_per_minute = 100
            scope = [{ api_key_public_id = "tensorzero::each" }]
            "#,
        );
        cfg.validate(&auth_unrequired())
            .expect("disabled config skips cross-validation");
    }

    #[test]
    fn rejects_unknown_resource_field() {
        // `requests_per_year` is not a valid interval.
        let err = toml::from_str::<RateLimitingConfig>(
            r#"
            [rules.bad]
            requests_per_year = 10
            "#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("requests_per_year"));
    }

    #[test]
    fn rejects_unknown_top_level_field() {
        let err = toml::from_str::<RateLimitingConfig>(
            r#"
            enabled = true
            mystery = 1
            "#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("mystery"));
    }

    #[test]
    fn scope_workspace_each() {
        let cfg = parse(
            r#"
            [rules.r]
            requests_per_minute = 1
            scope = [{ workspace = "tensorzero::each" }]
            "#,
        );
        let scope = &cfg.rules["r"].scope;
        assert_eq!(scope.len(), 1);
        assert!(matches!(
            scope[0],
            RateLimitingScope::Workspace {
                workspace: WorkspaceValue::Each
            }
        ));
    }

    #[test]
    fn scope_workspace_concrete() {
        let cfg = parse(
            r#"
            [rules.r]
            requests_per_minute = 1
            scope = [{ workspace = "prod" }]
            "#,
        );
        let scope = &cfg.rules["r"].scope;
        assert!(matches!(
            scope[0],
            RateLimitingScope::Workspace {
                workspace: WorkspaceValue::Concrete(ref s)
            } if s == "prod"
        ));
    }

    #[test]
    fn scope_workspace_rejects_total() {
        let err = toml::from_str::<RateLimitingConfig>(
            r#"
            [rules.r]
            requests_per_minute = 1
            scope = [{ workspace = "tensorzero::total" }]
            "#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("tensorzero::total"));
    }

    #[test]
    fn scope_workspace_rejects_empty() {
        let err = toml::from_str::<RateLimitingConfig>(
            r#"
            [rules.r]
            requests_per_minute = 1
            scope = [{ workspace = "" }]
            "#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("non-empty"), "got: {err}");
    }

    #[test]
    fn scope_api_key_rejects_empty() {
        let err = toml::from_str::<RateLimitingConfig>(
            r#"
            [rules.r]
            requests_per_minute = 1
            scope = [{ api_key_public_id = "" }]
            "#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("non-empty"), "got: {err}");
    }

    #[test]
    fn scope_api_key_each() {
        let cfg = parse(
            r#"
            [rules.r]
            requests_per_minute = 1
            scope = [{ api_key_public_id = "tensorzero::each" }]
            "#,
        );
        assert!(matches!(
            cfg.rules["r"].scope[0],
            RateLimitingScope::ApiKey {
                api_key_public_id: ApiKeyValue::Each
            }
        ));
    }

    #[test]
    fn scope_tag_each_total_concrete() {
        let cfg = parse(
            r#"
            [rules.r]
            requests_per_minute = 1
            scope = [
              { tag_key = "user_id", tag_value = "tensorzero::each" },
              { tag_key = "feature", tag_value = "tensorzero::total" },
              { tag_key = "env", tag_value = "prod" },
            ]
            "#,
        );
        let scope = &cfg.rules["r"].scope;
        assert_eq!(scope.len(), 3);
        assert!(matches!(
            scope[0],
            RateLimitingScope::Tag {
                ref tag_key,
                tag_value: TagValue::Each,
            } if tag_key == "user_id"
        ));
        assert!(matches!(
            scope[1],
            RateLimitingScope::Tag {
                ref tag_key,
                tag_value: TagValue::Total,
            } if tag_key == "feature"
        ));
        assert!(matches!(
            scope[2],
            RateLimitingScope::Tag {
                ref tag_key,
                tag_value: TagValue::Concrete(ref v),
            } if tag_key == "env" && v == "prod"
        ));
    }

    #[test]
    fn scope_provider_only() {
        let cfg = parse(
            r#"
            [rules.r]
            requests_per_minute = 1
            scope = [{ provider = "openai" }]
            "#,
        );
        assert!(matches!(
            cfg.rules["r"].scope[0],
            RateLimitingScope::Provider {
                ref provider,
                model: None,
            } if provider == "openai"
        ));
    }

    #[test]
    fn scope_provider_with_model() {
        let cfg = parse(
            r#"
            [rules.r]
            requests_per_minute = 1
            scope = [{ provider = "openai", model = "gpt-5" }]
            "#,
        );
        assert!(matches!(
            cfg.rules["r"].scope[0],
            RateLimitingScope::Provider {
                ref provider,
                model: Some(ref m),
            } if provider == "openai" && m == "gpt-5"
        ));
    }

    #[test]
    fn scope_model_without_provider_rejected() {
        let err = toml::from_str::<RateLimitingConfig>(
            r#"
            [rules.r]
            requests_per_minute = 1
            scope = [{ model = "gpt-5" }]
            "#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("provider"));
    }

    #[test]
    fn scope_special_route() {
        let cfg = parse(
            r#"
            [rules.r]
            requests_per_minute = 1
            scope = [{ special_route = "openai_v1_chat_completions" }]
            "#,
        );
        assert!(matches!(
            cfg.rules["r"].scope[0],
            RateLimitingScope::SpecialRoute {
                special_route: SpecialRouteKind::OpenaiV1ChatCompletions,
            }
        ));
    }

    #[test]
    fn scope_custom_route_literal() {
        let cfg = parse(
            r#"
            [rules.r]
            requests_per_minute = 1
            scope = [{ custom_route = "/v1/embeddings" }]
            "#,
        );
        let scope = &cfg.rules["r"].scope;
        assert!(matches!(
            scope[0],
            RateLimitingScope::CustomRoute { ref custom_route }
                if matches!(custom_route, LiteralOrRegex::Literal(s) if s == "/v1/embeddings")
        ));
    }

    #[test]
    fn scope_custom_route_regex() {
        let cfg = parse(
            r#"
            [rules.r]
            requests_per_minute = 1
            scope = [{ custom_route = "regex::^/v1/admin/.*" }]
            "#,
        );
        let scope = &cfg.rules["r"].scope;
        assert!(matches!(
            scope[0],
            RateLimitingScope::CustomRoute {
                custom_route: LiteralOrRegex::Regex(_),
            }
        ));
    }

    #[test]
    fn rule_duplicate_custom_route_rejected() {
        let err = toml::from_str::<RateLimitingConfig>(
            r#"
            [rules.r]
            requests_per_minute = 1
            scope = [
              { custom_route = "/v1/embeddings" },
              { custom_route = "regex::^/v1/admin/.*" },
            ]
            "#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("duplicate"));
    }

    #[test]
    fn scope_mixed_kinds_in_one_entry_rejected() {
        let err = toml::from_str::<RateLimitingConfig>(
            r#"
            [rules.r]
            requests_per_minute = 1
            scope = [{ workspace = "prod", api_key_public_id = "abc" }]
            "#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("incompatible"));
    }

    #[test]
    fn scope_empty_entry_rejected() {
        let err = toml::from_str::<RateLimitingConfig>(
            r#"
            [rules.r]
            requests_per_minute = 1
            scope = [{}]
            "#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("no fields"));
    }

    #[test]
    fn rule_duplicate_workspace_rejected() {
        let err = toml::from_str::<RateLimitingConfig>(
            r#"
            [rules.r]
            requests_per_minute = 1
            scope = [
              { workspace = "prod" },
              { workspace = "tensorzero::each" },
            ]
            "#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("duplicate"));
    }

    #[test]
    fn rule_multiple_tag_keys_ok() {
        let cfg = parse(
            r#"
            [rules.r]
            requests_per_minute = 1
            scope = [
              { tag_key = "user_id", tag_value = "tensorzero::each" },
              { tag_key = "project_id", tag_value = "alpha" },
            ]
            "#,
        );
        assert_eq!(cfg.rules["r"].scope.len(), 2);
    }

    #[test]
    fn rule_name_rejects_reserved_prefix() {
        // Rule names live in a user-owned namespace; banning `tensorzero::`
        // keeps the prefix free for built-in rules.
        let err = toml::from_str::<RateLimitingConfig>(
            r#"
            [rules."tensorzero::reserved"]
            requests_per_minute = 1
            "#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("tensorzero::"));
    }

    #[test]
    fn rule_duplicate_tag_key_rejected() {
        let err = toml::from_str::<RateLimitingConfig>(
            r#"
            [rules.r]
            requests_per_minute = 1
            scope = [
              { tag_key = "user_id", tag_value = "alice" },
              { tag_key = "user_id", tag_value = "bob" },
            ]
            "#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("duplicate tag_key"));
    }

    #[test]
    fn scope_rejects_unknown_field() {
        let err = toml::from_str::<RateLimitingConfig>(
            r#"
            [rules.r]
            requests_per_minute = 1
            scope = [{ mystery = "x" }]
            "#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("mystery"));
    }

    #[test]
    fn expanded_bucket_rejects_extra_field() {
        let err = toml::from_str::<RateLimitingConfig>(
            r#"
            [rules.r]
            requests_per_minute = { capacity = 100, refill_rate = 50, extra = 1 }
            "#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("extra") || err.to_string().contains("invalid"));
    }
}
