//! `[rate_limiting]` configuration.
//!
//! Rate limiting is a structured tree. The position of a bucket in the
//! tree determines what it applies to:
//!
//! ```text
//! rate_limiting
//! ├── rules
//! │   ├── global                  → bucket set applied to every request
//! │   ├── workspaces.<ws>         → bucket set applied to requests from <ws>
//! │   └── api_keys.<key>          → bucket set applied to requests using <key>
//! └── defaults
//!     ├── workspaces              → workspace-tier default (any unlisted ws)
//!     │   └── <ws>.api_keys       → per-workspace api-key default
//!     └── api_keys                → global api-key default
//! ```
//!
//! Within any *bucket set* the keys are nested by `providers.<p>.models.<m>`,
//! and the leaf entries live under `inference.*`:
//!
//! ```toml
//! [rate_limiting.rules.global]
//! inference.requests_per_minute = 100
//! providers."openai".inference.tokens_per_hour = 1_000_000
//! providers."openai".models."gpt-5-mini".inference.requests_per_day = 10
//! ```
//!
//! ## Backend
//!
//! When `enabled = true` the gateway connects to a Valkey/Redis instance at
//! startup using these environment variables:
//!
//! - `NANOGATEWAY_VALKEY_URL` — required (e.g. `redis://localhost:6379`)
//! - `NANOGATEWAY_VALKEY_CONNECTION_POOL_SIZE` — optional, defaults to 10
//! - `NANOGATEWAY_VALKEY_COMMAND_TIMEOUT_MS` — optional, defaults to 250
//!
//! Missing URL or initial-connect failure is a hard startup error
//! (fail-closed).

use crate::auth::AuthConfig;
use serde::Deserialize;
use serde::de::Error as _;
use std::collections::HashMap;

/// Reserved sub-key names that cannot be used as workspace, api-key,
/// provider, or model names anywhere in the tree.
pub const RESERVED_SUB_KEYS: &[&str] = &["inference", "providers", "models", "api_keys"];

/// TOML shape for `[rate_limiting]`.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RateLimitingConfig {
    /// Master switch. Off by default. Turning it on requires
    /// `NANOGATEWAY_VALKEY_URL` to be set at startup; otherwise the gateway
    /// fails to start
    #[serde(default)]
    pub enabled: bool,

    /// Explicit per-scope rules.
    #[serde(default)]
    pub rules: RateLimitingRules,

    /// Fallback bucket sets consulted when no explicit rule applies.
    #[serde(default)]
    pub defaults: RateLimitingDefaults,
}

/// `[rate_limiting.rules.*]`.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RateLimitingRules {
    /// `rules.global` — bucket set applied to every request.
    #[serde(default)]
    pub global: BucketSet,

    /// `rules.workspaces.<name>` — bucket sets keyed by workspace name.
    #[serde(default)]
    pub workspaces: HashMap<String, BucketSet>,

    /// `rules.api_keys.<id>` — bucket sets keyed by api-key public id.
    #[serde(default)]
    pub api_keys: HashMap<String, BucketSet>,
}

/// `[rate_limiting.defaults.*]`.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RateLimitingDefaults {
    /// `defaults.workspaces` — workspace-tier default plus per-workspace
    /// api-key defaults nested below.
    #[serde(default)]
    pub workspaces: WorkspaceDefaults,

    /// `defaults.api_keys` — global api-key default applied to any api-key
    /// without a more specific rule or default.
    #[serde(default)]
    pub api_keys: BucketSet,
}

/// `[rate_limiting.defaults.workspaces]` is a dual-purpose node: its direct
/// children `inference` / `providers` form a [`BucketSet`] applied to any
/// workspace without an explicit `rules.workspaces.<ws>` entry; any other
/// direct child is treated as a workspace name carrying per-workspace api-key
/// defaults. [`Deserialize`] is implemented manually to split the flattened
/// on-disk layout into the two halves.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct WorkspaceDefaults {
    /// Default workspace bucket set (from `inference.*` / `providers.*`
    /// direct children).
    pub bucket_set: BucketSet,

    /// Per-workspace api-key default entries (other direct children).
    pub per_workspace: HashMap<String, PerWorkspaceDefaults>,
}

/// `[rate_limiting.defaults.workspaces.<ws>.api_keys]`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PerWorkspaceDefaults {
    /// Per-workspace api-key default bucket set.
    #[serde(default)]
    pub api_keys: BucketSet,
}

/// Recursive bucket set: top-level inference buckets plus per-provider /
/// per-model sub-rules.
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BucketSet {
    /// Top-level inference buckets at this scope.
    #[serde(default)]
    pub inference: InferenceBuckets,

    /// Per-provider sub-rules.
    #[serde(default)]
    pub providers: HashMap<String, ProviderBucketSet>,
}

impl BucketSet {
    pub fn is_empty(&self) -> bool {
        self.inference.is_empty() && self.providers.is_empty()
    }
}

/// One provider entry inside a [`BucketSet`].
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderBucketSet {
    /// Provider-scoped inference buckets.
    #[serde(default)]
    pub inference: InferenceBuckets,

    /// Per-model sub-rules.
    #[serde(default)]
    pub models: HashMap<String, ModelBucketSet>,
}

impl ProviderBucketSet {
    pub fn is_empty(&self) -> bool {
        self.inference.is_empty() && self.models.is_empty()
    }
}

/// One model entry inside a [`ProviderBucketSet`].
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelBucketSet {
    /// Model-scoped inference buckets.
    #[serde(default)]
    pub inference: InferenceBuckets,
}

impl ModelBucketSet {
    pub fn is_empty(&self) -> bool {
        self.inference.is_empty()
    }
}

/// Concrete `(resource, interval)` slots. Twelve optional fields — two
/// resources (`requests`, `tokens`) × six intervals.
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InferenceBuckets {
    #[serde(default)]
    pub requests_per_second: Option<BucketSpec>,
    #[serde(default)]
    pub requests_per_minute: Option<BucketSpec>,
    #[serde(default)]
    pub requests_per_hour: Option<BucketSpec>,
    #[serde(default)]
    pub requests_per_day: Option<BucketSpec>,
    #[serde(default)]
    pub requests_per_week: Option<BucketSpec>,
    #[serde(default)]
    pub requests_per_month: Option<BucketSpec>,

    #[serde(default)]
    pub tokens_per_second: Option<BucketSpec>,
    #[serde(default)]
    pub tokens_per_minute: Option<BucketSpec>,
    #[serde(default)]
    pub tokens_per_hour: Option<BucketSpec>,
    #[serde(default)]
    pub tokens_per_day: Option<BucketSpec>,
    #[serde(default)]
    pub tokens_per_week: Option<BucketSpec>,
    #[serde(default)]
    pub tokens_per_month: Option<BucketSpec>,
}

impl InferenceBuckets {
    pub fn is_empty(&self) -> bool {
        let InferenceBuckets {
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
        } = self;
        requests_per_second.is_none()
            && requests_per_minute.is_none()
            && requests_per_hour.is_none()
            && requests_per_day.is_none()
            && requests_per_week.is_none()
            && requests_per_month.is_none()
            && tokens_per_second.is_none()
            && tokens_per_minute.is_none()
            && tokens_per_hour.is_none()
            && tokens_per_day.is_none()
            && tokens_per_week.is_none()
            && tokens_per_month.is_none()
    }
}

/// Resource kind that a rate-limit bucket meters.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Hash)]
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
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Hash)]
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
#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
#[serde(untagged)]
pub enum BucketSpec {
    Shorthand(u64),
    Expanded(ExpandedBucket),
}

#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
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

    pub fn capacity(&self) -> u64 {
        match self {
            BucketSpec::Shorthand(n) => *n,
            BucketSpec::Expanded(e) => e.capacity,
        }
    }

    pub fn refill_rate(&self) -> u64 {
        match self {
            BucketSpec::Shorthand(n) => *n,
            BucketSpec::Expanded(e) => e.refill_rate,
        }
    }
}

// --- WorkspaceDefaults custom deserialization ------------------------------

/// Reads [`WorkspaceDefaults`] from a TOML table that mixes `inference` /
/// `providers` (bucket-set fields) with arbitrary workspace names
/// (per-workspace sub-tables).
impl<'de> Deserialize<'de> for WorkspaceDefaults {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        // Parse the whole node as a TOML value, then split it into the
        // bucket-set fields (`inference`, `providers`) and the per-workspace
        // entries (everything else). Two deserialization passes keeps the
        // serde-derive on `BucketSet` and `PerWorkspaceDefaults` usable
        // verbatim.
        let raw = toml::value::Table::deserialize(deserializer)?;

        let mut bucket_table = toml::value::Table::new();
        let mut per_workspace_entries: HashMap<String, toml::Value> = HashMap::new();

        for (key, val) in raw {
            match key.as_str() {
                "inference" | "providers" => {
                    bucket_table.insert(key, val);
                }
                _ => {
                    if RESERVED_SUB_KEYS.contains(&key.as_str()) {
                        return Err(D::Error::custom(format!(
                            "workspace name `{key}` collides with reserved sub-key; \
                             rename the workspace",
                        )));
                    }
                    per_workspace_entries.insert(key, val);
                }
            }
        }

        let bucket_set: BucketSet = toml::Value::Table(bucket_table)
            .try_into()
            .map_err(D::Error::custom)?;

        let per_workspace = per_workspace_entries
            .into_iter()
            .map(|(name, value)| {
                let entry: PerWorkspaceDefaults = value.try_into().map_err(D::Error::custom)?;
                Ok((name, entry))
            })
            .collect::<Result<HashMap<_, _>, D::Error>>()?;

        Ok(WorkspaceDefaults {
            bucket_set,
            per_workspace,
        })
    }
}

// --- Validation ------------------------------------------------------------

impl RateLimitingConfig {
    /// Cross-field validation. Called from `Config::from_file` after parsing.
    ///
    /// Hard errors (returned as `Err`):
    /// - A bucket with `refill_rate > capacity`.
    /// - A workspace / api-key / provider / model name collides with a
    ///   reserved sub-key.
    ///
    /// Soft warnings (emitted via `tracing::warn!` at the point of detection):
    /// - `auth.required = false` but workspace / api-key rules are configured.
    /// - Per-workspace api-key default whose workspace has neither an
    ///   explicit `rules.workspaces.<ws>` entry nor a `defaults.workspaces`
    ///   fallback bucket set (orphaned structure).
    /// - Buckets dominated by an ancestor (the ancestor will always trip
    ///   first; the narrower bucket is dead config).
    pub fn validate(&self, auth: &AuthConfig) -> Result<(), String> {
        if !self.enabled {
            return Ok(());
        }

        // Hard-error walks: refill_rate <= capacity, reserved names. Walk
        // every bucket set in the tree and check leaves.
        for (label, bucket_set) in self.iter_bucket_sets() {
            check_bucket_set(&label, bucket_set)?;
        }
        check_reserved_names(self)?;

        if !auth.required {
            warn_auth_disabled(self);
        }
        warn_orphaned_workspaces(self);
        warn_dominated_buckets(self);

        Ok(())
    }

    /// Iterate over `(label, &BucketSet)` for every bucket set in the tree.
    /// The label is a stable human-readable path used in error / warning
    /// messages, e.g. `"rules.global"`,
    /// `"defaults.workspaces.acme.api_keys"`.
    fn iter_bucket_sets(&self) -> Vec<(String, &BucketSet)> {
        let mut out = Vec::new();
        out.push(("rules.global".to_owned(), &self.rules.global));
        for (ws, b) in &self.rules.workspaces {
            out.push((format!("rules.workspaces.{ws}"), b));
        }
        for (key, b) in &self.rules.api_keys {
            out.push((format!("rules.api_keys.{key}"), b));
        }
        out.push((
            "defaults.workspaces".to_owned(),
            &self.defaults.workspaces.bucket_set,
        ));
        for (ws, pwd) in &self.defaults.workspaces.per_workspace {
            out.push((format!("defaults.workspaces.{ws}.api_keys"), &pwd.api_keys));
        }
        out.push(("defaults.api_keys".to_owned(), &self.defaults.api_keys));
        out
    }
}

/// Hard-error walk over one bucket set. Rejects `refill_rate > capacity`
/// and reserved provider/model names.
fn check_bucket_set(label: &str, set: &BucketSet) -> Result<(), String> {
    check_inference_buckets(label, &set.inference)?;
    for (provider, p) in &set.providers {
        if RESERVED_SUB_KEYS.contains(&provider.as_str()) {
            return Err(format!(
                "at `{label}`: provider name `{provider}` collides with reserved sub-key; \
                 rename the provider",
            ));
        }
        let p_label = format!("{label}.providers.{provider}");
        check_inference_buckets(&p_label, &p.inference)?;
        for (model, m) in &p.models {
            if RESERVED_SUB_KEYS.contains(&model.as_str()) {
                return Err(format!(
                    "at `{p_label}`: model name `{model}` collides with reserved sub-key; \
                     rename the model",
                ));
            }
            let m_label = format!("{p_label}.models.{model}");
            check_inference_buckets(&m_label, &m.inference)?;
        }
    }
    Ok(())
}

fn check_inference_buckets(label: &str, inf: &InferenceBuckets) -> Result<(), String> {
    for (name, spec, _, _) in iter_resource_intervals(inf) {
        if let BucketSpec::Expanded(e) = spec
            && e.refill_rate > e.capacity
        {
            return Err(format!(
                "at `{label}.inference.{name}`: refill_rate ({}) must not exceed capacity ({})",
                e.refill_rate, e.capacity,
            ));
        }
    }
    Ok(())
}

fn check_reserved_names(cfg: &RateLimitingConfig) -> Result<(), String> {
    for ws in cfg.rules.workspaces.keys() {
        if RESERVED_SUB_KEYS.contains(&ws.as_str()) {
            return Err(format!(
                "workspace name `{ws}` in `rules.workspaces` collides with reserved sub-key",
            ));
        }
    }
    for key in cfg.rules.api_keys.keys() {
        if RESERVED_SUB_KEYS.contains(&key.as_str()) {
            return Err(format!(
                "api-key name `{key}` in `rules.api_keys` collides with reserved sub-key",
            ));
        }
    }
    // `defaults.workspaces` reserved-name check happens during deserialization
    // (see the custom `Deserialize` for `WorkspaceDefaults`).
    Ok(())
}

fn warn_auth_disabled(cfg: &RateLimitingConfig) {
    if !cfg.rules.workspaces.is_empty() {
        tracing::warn!(
            "rate-limiting config: `auth.required = false` but `rules.workspaces` is configured; \
             those rules will be ignored at runtime"
        );
    }
    if !cfg.rules.api_keys.is_empty() {
        tracing::warn!(
            "rate-limiting config: `auth.required = false` but `rules.api_keys` is configured; \
             those rules will be ignored at runtime"
        );
    }
    if !cfg.defaults.workspaces.bucket_set.is_empty()
        || !cfg.defaults.workspaces.per_workspace.is_empty()
    {
        tracing::warn!(
            "rate-limiting config: `auth.required = false` but `defaults.workspaces` is configured; \
             those defaults will be ignored at runtime"
        );
    }
    if !cfg.defaults.api_keys.is_empty() {
        tracing::warn!(
            "rate-limiting config: `auth.required = false` but `defaults.api_keys` is configured; \
             this default will be ignored at runtime"
        );
    }
}

fn warn_orphaned_workspaces(cfg: &RateLimitingConfig) {
    // Per-workspace api-key defaults whose workspace has no `rules.workspaces.<ws>`
    // AND no `defaults.workspaces` bucket set look orphaned. They still fire at
    // runtime (the api-key tier resolves independently of the workspace tier),
    // but the shape often signals a typo in the workspace name.
    if !cfg.defaults.workspaces.bucket_set.is_empty() {
        return;
    }
    for ws in cfg.defaults.workspaces.per_workspace.keys() {
        if !cfg.rules.workspaces.contains_key(ws) {
            tracing::warn!(
                "rate-limiting config: `defaults.workspaces.{ws}.api_keys` is set but workspace `{ws}` has no \
                 `rules.workspaces.{ws}` entry and no `defaults.workspaces` fallback exists; \
                 the api-key default still fires for keys in `{ws}` — confirm the workspace name is correct",
            );
        }
    }
}

// --- Dominated-bucket check ------------------------------------------------

/// Tier identifier used by the dominance check.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Tier {
    Global,
    Workspace(String),
    WorkspaceDefault,
    ApiKey(String),
    ApiKeyDefaultForWorkspace(String),
    ApiKeyDefault,
}

/// Scope path inside a bucket set: top-level, provider, or provider/model.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ScopePath {
    None,
    Provider(String),
    ProviderModel(String, String),
}

/// One bucket flattened out of the tree with everything needed for dominance
/// comparison.
#[derive(Debug, Clone)]
struct FlatBucket {
    tier: Tier,
    scope: ScopePath,
    resource: Resource,
    interval: Interval,
    capacity: u64,
    refill_rate: u64,
    /// Human-readable path used in warning messages.
    label: String,
}

fn flatten_buckets(cfg: &RateLimitingConfig) -> Vec<FlatBucket> {
    let mut out = Vec::new();
    flatten_bucket_set(Tier::Global, "rules.global", &cfg.rules.global, &mut out);
    for (ws, b) in &cfg.rules.workspaces {
        flatten_bucket_set(
            Tier::Workspace(ws.clone()),
            &format!("rules.workspaces.{ws}"),
            b,
            &mut out,
        );
    }
    for (key, b) in &cfg.rules.api_keys {
        flatten_bucket_set(
            Tier::ApiKey(key.clone()),
            &format!("rules.api_keys.{key}"),
            b,
            &mut out,
        );
    }
    flatten_bucket_set(
        Tier::WorkspaceDefault,
        "defaults.workspaces",
        &cfg.defaults.workspaces.bucket_set,
        &mut out,
    );
    for (ws, pwd) in &cfg.defaults.workspaces.per_workspace {
        flatten_bucket_set(
            Tier::ApiKeyDefaultForWorkspace(ws.clone()),
            &format!("defaults.workspaces.{ws}.api_keys"),
            &pwd.api_keys,
            &mut out,
        );
    }
    flatten_bucket_set(
        Tier::ApiKeyDefault,
        "defaults.api_keys",
        &cfg.defaults.api_keys,
        &mut out,
    );
    out
}

fn flatten_bucket_set(tier: Tier, label_prefix: &str, set: &BucketSet, out: &mut Vec<FlatBucket>) {
    push_inference(&tier, ScopePath::None, label_prefix, &set.inference, out);
    for (provider, p) in &set.providers {
        let p_label = format!("{label_prefix}.providers.{provider}");
        push_inference(
            &tier,
            ScopePath::Provider(provider.clone()),
            &p_label,
            &p.inference,
            out,
        );
        for (model, m) in &p.models {
            let m_label = format!("{p_label}.models.{model}");
            push_inference(
                &tier,
                ScopePath::ProviderModel(provider.clone(), model.clone()),
                &m_label,
                &m.inference,
                out,
            );
        }
    }
}

fn push_inference(
    tier: &Tier,
    scope: ScopePath,
    label_prefix: &str,
    inf: &InferenceBuckets,
    out: &mut Vec<FlatBucket>,
) {
    for (name, spec, resource, interval) in iter_resource_intervals(inf) {
        let bucket = spec.resolve(interval);
        out.push(FlatBucket {
            tier: tier.clone(),
            scope: scope.clone(),
            resource,
            interval,
            capacity: bucket.capacity,
            refill_rate: bucket.refill_rate,
            label: format!("{label_prefix}.inference.{name}"),
        });
    }
}

impl InferenceBuckets {
    /// Iterate over every configured bucket as
    /// `(field_name, spec, resource, interval)`.
    pub fn iter_configured(
        &self,
    ) -> impl Iterator<Item = (&'static str, &BucketSpec, Resource, Interval)> {
        iter_resource_intervals(self).into_iter()
    }
}

fn iter_resource_intervals(
    inf: &InferenceBuckets,
) -> Vec<(&'static str, &BucketSpec, Resource, Interval)> {
    let entries: [(&'static str, &Option<BucketSpec>, Resource, Interval); 12] = [
        (
            "requests_per_second",
            &inf.requests_per_second,
            Resource::Requests,
            Interval::Second,
        ),
        (
            "requests_per_minute",
            &inf.requests_per_minute,
            Resource::Requests,
            Interval::Minute,
        ),
        (
            "requests_per_hour",
            &inf.requests_per_hour,
            Resource::Requests,
            Interval::Hour,
        ),
        (
            "requests_per_day",
            &inf.requests_per_day,
            Resource::Requests,
            Interval::Day,
        ),
        (
            "requests_per_week",
            &inf.requests_per_week,
            Resource::Requests,
            Interval::Week,
        ),
        (
            "requests_per_month",
            &inf.requests_per_month,
            Resource::Requests,
            Interval::Month,
        ),
        (
            "tokens_per_second",
            &inf.tokens_per_second,
            Resource::Tokens,
            Interval::Second,
        ),
        (
            "tokens_per_minute",
            &inf.tokens_per_minute,
            Resource::Tokens,
            Interval::Minute,
        ),
        (
            "tokens_per_hour",
            &inf.tokens_per_hour,
            Resource::Tokens,
            Interval::Hour,
        ),
        (
            "tokens_per_day",
            &inf.tokens_per_day,
            Resource::Tokens,
            Interval::Day,
        ),
        (
            "tokens_per_week",
            &inf.tokens_per_week,
            Resource::Tokens,
            Interval::Week,
        ),
        (
            "tokens_per_month",
            &inf.tokens_per_month,
            Resource::Tokens,
            Interval::Month,
        ),
    ];
    entries
        .into_iter()
        .filter_map(|(name, opt, r, i)| opt.as_ref().map(|spec| (name, spec, r, i)))
        .collect()
}

/// `true` when `a`'s matching set is a superset of `b`'s: a request that
/// fires `b` also fires `a`. Restricted to relationships we can prove at
/// startup (no workspace↔api-key mapping is known here, so cross-tier checks
/// between explicit workspace and api-key rules are skipped).
fn tier_dominates(a: &Tier, b: &Tier, rules: &RateLimitingRules) -> bool {
    match (a, b) {
        (Tier::Global, _) => true,
        (a, b) if a == b => true,
        (Tier::Workspace(a_ws), Tier::ApiKeyDefaultForWorkspace(b_ws)) => a_ws == b_ws,
        (Tier::WorkspaceDefault, Tier::ApiKeyDefaultForWorkspace(ws)) => {
            !rules.workspaces.contains_key(ws)
        }
        _ => false,
    }
}

/// `true` when `a`'s scope path covers `b`'s. `None` (top-level) covers
/// everything; `Provider(P)` covers `Provider(P)` and `ProviderModel(P, _)`;
/// `ProviderModel(P, M)` covers only itself.
fn scope_dominates(a: &ScopePath, b: &ScopePath) -> bool {
    match (a, b) {
        (ScopePath::None, _) => true,
        (ScopePath::Provider(a_p), ScopePath::Provider(b_p)) => a_p == b_p,
        (ScopePath::Provider(a_p), ScopePath::ProviderModel(b_p, _)) => a_p == b_p,
        (ScopePath::ProviderModel(a_p, a_m), ScopePath::ProviderModel(b_p, b_m)) => {
            a_p == b_p && a_m == b_m
        }
        _ => false,
    }
}

fn warn_dominated_buckets(cfg: &RateLimitingConfig) {
    let flat = flatten_buckets(cfg);
    for (i, b) in flat.iter().enumerate() {
        for (j, a) in flat.iter().enumerate() {
            if i == j {
                continue;
            }
            if a.resource != b.resource || a.interval != b.interval {
                continue;
            }
            if !tier_dominates(&a.tier, &b.tier, &cfg.rules) {
                continue;
            }
            if !scope_dominates(&a.scope, &b.scope) {
                continue;
            }
            // Same path is its own ancestor by definition (a==b), but we
            // already skipped i==j; only flag distinct paths.
            if a.label == b.label {
                continue;
            }
            if a.capacity <= b.capacity && a.refill_rate <= b.refill_rate {
                tracing::warn!(
                    "rate-limiting config: `{}` (capacity {}, refill {}) is dominated by `{}` (capacity {}, refill {}); \
                     the wider rule will trip first and the narrower one is dead config",
                    b.label,
                    b.capacity,
                    b.refill_rate,
                    a.label,
                    a.capacity,
                    a.refill_rate,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_test::traced_test;

    fn auth_required() -> AuthConfig {
        AuthConfig {
            required: true,
            ..Default::default()
        }
    }

    fn auth_off() -> AuthConfig {
        AuthConfig {
            required: false,
            ..Default::default()
        }
    }

    fn parse(toml_str: &str) -> RateLimitingConfig {
        toml::from_str(toml_str).expect("parse")
    }

    fn parse_err(toml_str: &str) -> toml::de::Error {
        toml::from_str::<RateLimitingConfig>(toml_str).expect_err("parse should fail")
    }

    #[test]
    fn parse_minimum() {
        let cfg = parse("enabled = true");
        assert!(cfg.enabled);
        assert!(cfg.rules.global.is_empty());
        assert!(cfg.rules.workspaces.is_empty());
        assert!(cfg.rules.api_keys.is_empty());
        assert!(cfg.defaults.workspaces.bucket_set.is_empty());
        assert!(cfg.defaults.workspaces.per_workspace.is_empty());
        assert!(cfg.defaults.api_keys.is_empty());
    }

    #[test]
    fn parse_full_tree() {
        let cfg = parse(
            r#"
            enabled = true

            [rules.global]
            inference.requests_per_minute = 100
            providers."openai".inference.requests_per_minute = 50
            providers."openai".models."gpt-5-mini".inference.requests_per_minute = 10

            [rules.workspaces."acme"]
            inference.tokens_per_hour = 10_000

            [rules.api_keys."pk_live_abc"]
            inference.requests_per_minute = 60

            [defaults.workspaces]
            inference.requests_per_minute = 50

            [defaults.api_keys]
            inference.requests_per_minute = 10

            [defaults.workspaces."acme".api_keys]
            inference.requests_per_minute = 25
            "#,
        );
        assert!(cfg.enabled);

        let global = &cfg.rules.global;
        assert_eq!(
            global.inference.requests_per_minute,
            Some(BucketSpec::Shorthand(100)),
        );
        let openai = &global.providers["openai"];
        assert_eq!(
            openai.inference.requests_per_minute,
            Some(BucketSpec::Shorthand(50)),
        );
        assert_eq!(
            openai.models["gpt-5-mini"].inference.requests_per_minute,
            Some(BucketSpec::Shorthand(10)),
        );

        let acme = &cfg.rules.workspaces["acme"];
        assert_eq!(
            acme.inference.tokens_per_hour,
            Some(BucketSpec::Shorthand(10_000)),
        );

        let pk = &cfg.rules.api_keys["pk_live_abc"];
        assert_eq!(
            pk.inference.requests_per_minute,
            Some(BucketSpec::Shorthand(60)),
        );

        let ws_default = &cfg.defaults.workspaces.bucket_set;
        assert_eq!(
            ws_default.inference.requests_per_minute,
            Some(BucketSpec::Shorthand(50)),
        );

        let acme_ak_default = &cfg.defaults.workspaces.per_workspace["acme"].api_keys;
        assert_eq!(
            acme_ak_default.inference.requests_per_minute,
            Some(BucketSpec::Shorthand(25)),
        );

        let ak_default = &cfg.defaults.api_keys;
        assert_eq!(
            ak_default.inference.requests_per_minute,
            Some(BucketSpec::Shorthand(10)),
        );
    }

    #[test]
    fn shorthand_and_expanded_equivalent() {
        let cfg = parse(
            r#"
            enabled = true
            [rules.global]
            inference.requests_per_minute = 100
            inference.tokens_per_hour = { capacity = 1_000_000, refill_rate = 100_000 }
            "#,
        );
        let inf = cfg.rules.global.inference;
        assert_eq!(inf.requests_per_minute, Some(BucketSpec::Shorthand(100)));
        assert_eq!(
            inf.tokens_per_hour,
            Some(BucketSpec::Expanded(ExpandedBucket {
                capacity: 1_000_000,
                refill_rate: 100_000,
            })),
        );
        let resolved = BucketSpec::Shorthand(100).resolve(Interval::Minute);
        assert_eq!(resolved.capacity, 100);
        assert_eq!(resolved.refill_rate, 100);
    }

    #[test]
    fn workspace_named_inference_in_defaults_is_structurally_impossible() {
        // Under `[defaults.workspaces]`, a key of `inference` is unambiguously
        // the bucket-set's inference field, not a workspace named "inference".
        // Trying to put `api_keys` underneath surfaces as a serde "unknown
        // field" error against `InferenceBuckets`.
        let err = parse_err(
            r#"
            enabled = true
            [defaults.workspaces."inference"]
            api_keys.inference.requests_per_minute = 1
            "#,
        );
        assert!(err.to_string().contains("unknown field"), "got: {err}",);
    }

    #[test]
    fn reserved_workspace_name_in_rules_is_rejected_at_validate() {
        let cfg = parse(
            r#"
            enabled = true
            [rules.workspaces."inference"]
            inference.requests_per_minute = 1
            "#,
        );
        let err = cfg.validate(&auth_required()).unwrap_err();
        assert!(err.contains("reserved sub-key"), "got: {err}");
    }

    #[test]
    fn reserved_provider_name_is_rejected() {
        let cfg = parse(
            r#"
            enabled = true
            [rules.global]
            providers."inference".inference.requests_per_minute = 1
            "#,
        );
        let err = cfg.validate(&auth_required()).unwrap_err();
        assert!(err.contains("reserved sub-key"), "got: {err}");
    }

    #[test]
    fn reserved_api_key_name_in_rules_is_rejected_at_validate() {
        // Mirrors `reserved_workspace_name_in_rules_is_rejected_at_validate`
        // for the api-key tier — same collision risk, different sub-tree.
        for reserved in RESERVED_SUB_KEYS {
            let toml_str = format!(
                r#"
                enabled = true
                [rules.api_keys."{reserved}"]
                inference.requests_per_minute = 1
                "#,
            );
            let cfg = parse(&toml_str);
            let err = cfg.validate(&auth_required()).unwrap_err();
            assert!(
                err.contains("reserved sub-key") && err.contains(*reserved),
                "expected `{reserved}` to be rejected; got: {err}",
            );
        }
    }

    #[test]
    fn reserved_model_name_is_rejected() {
        // Model names live one level deeper than provider names; their
        // collision check is on a separate code path in `check_bucket_set`.
        let cfg = parse(
            r#"
            enabled = true
            [rules.global]
            providers."openai".models."inference".inference.requests_per_minute = 1
            "#,
        );
        let err = cfg.validate(&auth_required()).unwrap_err();
        assert!(
            err.contains("model name `inference`") && err.contains("reserved sub-key"),
            "got: {err}",
        );
    }

    #[test]
    fn refill_rate_exceeding_capacity_is_rejected() {
        let cfg = parse(
            r#"
            enabled = true
            [rules.global]
            inference.requests_per_minute = { capacity = 10, refill_rate = 50 }
            "#,
        );
        let err = cfg.validate(&auth_required()).unwrap_err();
        assert!(err.contains("refill_rate"), "got: {err}");
    }

    #[traced_test]
    #[test]
    fn disabled_config_skips_all_checks() {
        // An otherwise-rejectable config (refill > capacity) is allowed because
        // `enabled = false` short-circuits validation.
        let cfg = parse(
            r#"
            enabled = false
            [rules.global]
            inference.requests_per_minute = { capacity = 10, refill_rate = 50 }
            "#,
        );
        cfg.validate(&auth_off()).expect("ok when disabled");
        assert!(!logs_contain("rate-limiting config:"));
    }

    #[traced_test]
    #[test]
    fn auth_disabled_with_workspace_rules_warns() {
        let cfg = parse(
            r#"
            enabled = true
            [rules.workspaces."acme"]
            inference.requests_per_minute = 100
            [defaults.api_keys]
            inference.requests_per_minute = 10
            "#,
        );
        cfg.validate(&auth_off()).expect("ok");
        assert!(logs_contain("rules.workspaces"));
        assert!(logs_contain("defaults.api_keys"));
    }

    #[traced_test]
    #[test]
    fn auth_required_with_workspace_rules_does_not_warn() {
        let cfg = parse(
            r#"
            enabled = true
            [rules.workspaces."acme"]
            inference.requests_per_minute = 100
            "#,
        );
        cfg.validate(&auth_required()).expect("ok");
        assert!(!logs_contain("rate-limiting config:"));
    }

    #[traced_test]
    #[test]
    fn orphaned_per_workspace_api_key_default_warns() {
        let cfg = parse(
            r#"
            enabled = true
            [defaults.workspaces."acme".api_keys]
            inference.requests_per_minute = 25
            "#,
        );
        cfg.validate(&auth_required()).expect("ok");
        assert!(logs_contain("acme"));
    }

    #[traced_test]
    #[test]
    fn dominated_bucket_global_tighter_than_workspace_warns() {
        // Global = 100/min ≤ workspace = 200/min → workspace bucket is dead.
        let cfg = parse(
            r#"
            enabled = true
            [rules.global]
            inference.requests_per_minute = 100
            [rules.workspaces."acme"]
            inference.requests_per_minute = 200
            "#,
        );
        cfg.validate(&auth_required()).expect("ok");
        assert!(logs_contain("dominated"));
        assert!(logs_contain("acme"));
    }

    #[traced_test]
    #[test]
    fn dominated_bucket_provider_looser_than_global_inference_warns() {
        // Global no-scope = 100/min ≤ global provider-scope = 200/min → provider bucket is dead.
        let cfg = parse(
            r#"
            enabled = true
            [rules.global]
            inference.requests_per_minute = 100
            providers."openai".inference.requests_per_minute = 200
            "#,
        );
        cfg.validate(&auth_required()).expect("ok");
        assert!(logs_contain("dominated"));
        assert!(logs_contain("openai"));
    }

    #[traced_test]
    #[test]
    fn non_dominated_buckets_do_not_warn() {
        // Tighter narrower limit, looser broader limit — the narrow rule still bites.
        let cfg = parse(
            r#"
            enabled = true
            [rules.global]
            inference.requests_per_minute = 1000
            providers."openai".inference.requests_per_minute = 100
            "#,
        );
        cfg.validate(&auth_required()).expect("ok");
        assert!(!logs_contain("dominated"));
    }

    #[traced_test]
    #[test]
    fn dominated_default_workspace_to_per_workspace_api_keys_warns() {
        // defaults.workspaces (workspace tier) is ancestor of
        // defaults.workspaces.acme.api_keys when rules.workspaces.acme is absent.
        let cfg = parse(
            r#"
            enabled = true
            [defaults.workspaces]
            inference.requests_per_minute = 50
            [defaults.workspaces."acme".api_keys]
            inference.requests_per_minute = 75
            "#,
        );
        cfg.validate(&auth_required()).expect("ok");
        assert!(logs_contain("dominated"));
        assert!(logs_contain("acme.api_keys"));
        assert!(logs_contain("defaults.workspaces.inference"));
    }
}
