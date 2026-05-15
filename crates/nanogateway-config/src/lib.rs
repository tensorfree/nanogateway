mod auth;
mod credential;
mod deep_merge;
mod gateway;
mod literal_or_regex;
mod observability;
mod rate_limiting;
mod user_identifier;

pub use auth::{AuthCacheConfig, AuthConfig};
pub use credential::{
    AwsCred, BearerCred, Credential, CredentialError, CredentialKind, CredentialSource,
    GcpCredential, HeaderCred, LiteralOrCredentialSource, NoneCred, ResolvedCredentialKind,
};
pub use gateway::{DEFAULT_GLOBAL_OUTBOUND_HTTP_TIMEOUT_MS, GatewayConfig};
pub use literal_or_regex::{LiteralOrRegex, is_allowed};
pub use observability::{
    EnvSource, ObservabilityConfig, ObservabilityError, OtlpConfig, OtlpProtocol, OtlpTracesConfig,
    ResolvedOtlpTracesConfig, StdEnvSource,
};
pub use rate_limiting::{
    Bucket, BucketSet, BucketSpec, ExpandedBucket, InferenceBuckets, Interval, ModelBucketSet,
    PerWorkspaceDefaults, ProviderBucketSet, RESERVED_SUB_KEYS, RateLimitingConfig,
    RateLimitingDefaults, RateLimitingRules, Resource, WorkspaceDefaults,
};
pub use user_identifier::{RESERVED_PREFIX, UserIdentifier, UserIdentifierError};

use serde::Deserialize;
use std::collections::{HashMap, HashSet};

const DEFAULT_CONFIG_TOML: &str = include_str!("../builtin/defaults.toml");

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub providers: HashMap<UserIdentifier, ProviderConfig>,

    /// `[observability]` section — optional. If absent, trace export is
    /// disabled unless `OTEL_EXPORTER_OTLP_ENDPOINT` is set in the environment.
    #[serde(default)]
    pub observability: ObservabilityConfig,

    /// `[auth]` section — API-key authentication for the proxy port plus the
    /// admin REST API. Off by default; turning it on requires
    /// `NANOGATEWAY_POSTGRES_URL`. Setting `NANOGATEWAY_ADMIN_API_KEY`
    /// additionally enables the admin REST API listener; without it the
    /// proxy still authenticates but the admin port is not bound.
    #[serde(default)]
    pub auth: AuthConfig,

    /// `[rate_limiting]` section — per-rule request and token quotas. Off by
    /// default; turning it on requires `NANOGATEWAY_VALKEY_URL` to be set
    /// at startup.
    #[serde(default)]
    pub rate_limiting: RateLimitingConfig,

    /// `[gateway]` section — gateway-wide knobs, currently the two timeouts
    /// applied to outbound provider HTTP requests.
    #[serde(default)]
    pub gateway: GatewayConfig,
}

#[expect(
    clippy::expect_used,
    reason = "`DEFAULT_CONFIG_TOML` is a static string embedded at compile time; validated by `test_builtin_defaults_valid`."
)]
fn default_config() -> Config {
    toml::from_str(DEFAULT_CONFIG_TOML)
        .expect("Please open a bug report on GitHub: builtin `defaults.toml` is invalid")
}

#[expect(
    clippy::expect_used,
    reason = "`DEFAULT_CONFIG_TOML` is a static string embedded at compile time; validated by `test_builtin_defaults_valid`."
)]
fn default_config_value() -> toml::Value {
    toml::from_str(DEFAULT_CONFIG_TOML)
        .expect("Please open a bug report on GitHub: builtin `defaults.toml` is invalid")
}

impl Default for Config {
    fn default() -> Self {
        default_config()
    }
}

/// Configuration for a single upstream provider.
///
/// Allowlists and denylists default to `None` (no restriction).
/// `Some([])` allowlist explicitly denies all. `Some([])` denylist denies nothing.
/// The denylist takes precedence over the allowlist.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    #[serde(default)]
    pub credential: Credential,
    pub hostname: String,
    #[serde(default)]
    pub model_allowlist: Option<Vec<LiteralOrRegex>>,
    #[serde(default)]
    pub model_denylist: Option<Vec<LiteralOrRegex>>,
    /// Override for the `gen_ai.provider.name` OTel attribute, used when the
    /// TOML provider key isn't a built-in one. Lets a user-defined provider
    /// like `[providers.my_openai_proxy]` opt into spec-compliant tagging
    /// (e.g. `otel_provider_name = "openai"`). When unset, the OTel mapping
    /// falls back to the built-in table or the TOML key itself.
    ///
    /// An explicit empty string (`otel_provider_name = ""`) is rejected at
    /// load time — omit the field instead of supplying a blank value.
    #[serde(default, deserialize_with = "deserialize_non_empty_optional_string")]
    pub otel_provider_name: Option<String>,
    /// Allowlist/denylist against the region extracted from an AWS credential.
    /// Skipped when the resolved credential is not AWS (no region to check).
    #[serde(default)]
    pub region_allowlist: Option<Vec<LiteralOrRegex>>,
    #[serde(default)]
    pub region_denylist: Option<Vec<LiteralOrRegex>>,
    #[serde(default)]
    pub route_allowlist: Option<Vec<LiteralOrRegex>>,
    #[serde(default)]
    pub route_denylist: Option<Vec<LiteralOrRegex>>,
    #[serde(default)]
    pub special_routes: Vec<SpecialRoute>,
    #[serde(default = "default_use_tls")]
    pub use_tls: bool,
    #[serde(default)]
    pub workspace_allowlist: Option<Vec<LiteralOrRegex>>,
    #[serde(default)]
    pub workspace_denylist: Option<Vec<LiteralOrRegex>>,
}

/// Identifier mirror of [`SpecialRoute`] for use as a rate-limiting scope
/// selector. Variant string spellings must stay in lockstep with
/// `SpecialRoute`'s `tag = "type"`; [`tests::special_route_kind_strings`]
/// pins this.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum SpecialRouteKind {
    AnthropicV1Messages,
    AwsBedrockConverse,
    AwsBedrockConverseStream,
    AwsBedrockInvokeModel,
    AwsBedrockInvokeModelWithResponseStream,
    GcpVertexV1ModelsGenerateContent,
    GcpVertexV1ModelsStreamGenerateContent,
    GoogleV1betaModelsGenerateContent,
    GoogleV1betaModelsStreamGenerateContent,
    OpenaiV1ChatCompletions,
    OpenaiV1Embeddings,
    OpenaiV1Responses,
}

/// A special route that triggers model extraction and allowlist/denylist checking.
///
/// The `type` determines how the model is extracted:
/// - Body-based types (`anthropic_v1_messages`, `openai_v1_chat_completions`,
///   `openai_v1_embeddings`, `openai_v1_responses`):
///   model is extracted from the `"model"` field in the JSON request body.
/// - URL-based types (`google_v1beta_models_generate_content`, `google_v1beta_models_stream_generate_content`,
///   `gcp_vertex_v1_models_generate_content`, `gcp_vertex_v1_models_stream_generate_content`):
///   model is extracted from the URL path between `/models/` and `:`.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SpecialRoute {
    AnthropicV1Messages {
        route: LiteralOrRegex,
        #[serde(default)]
        credential: Option<Credential>,
        /// Optional name of a regex capture group in `route` whose value is the
        /// AWS region for the request. Reconciled with the inbound SigV4
        /// `Authorization` header region at request time. Only valid on routes
        /// whose parent provider uses an AWS credential — validated at startup.
        #[serde(default)]
        region_capture_group: Option<String>,
        /// When `true`, the model is extracted from the `route` regex's named
        /// capture group `model`. Required (and must be `true`) on routes whose
        /// variant returns `true` from `must_check_model_in_url()`; must be
        /// `false` on body-based variants. Validated at startup.
        #[serde(default)]
        capture_model: bool,
    },
    AwsBedrockInvokeModel {
        route: LiteralOrRegex,
        #[serde(default)]
        credential: Option<Credential>,
        /// Optional name of a regex capture group in `route` whose value is the
        /// AWS region for the request. Reconciled with the inbound SigV4
        /// `Authorization` header region at request time. Only valid on routes
        /// whose parent provider uses an AWS credential — validated at startup.
        #[serde(default)]
        region_capture_group: Option<String>,
        /// When `true`, the model is extracted from the `route` regex's named
        /// capture group `model`. Required (and must be `true`) on routes whose
        /// variant returns `true` from `must_check_model_in_url()`; must be
        /// `false` on body-based variants. Validated at startup.
        #[serde(default)]
        capture_model: bool,
    },
    AwsBedrockConverse {
        route: LiteralOrRegex,
        #[serde(default)]
        credential: Option<Credential>,
        /// Optional name of a regex capture group in `route` whose value is the
        /// AWS region for the request. Reconciled with the inbound SigV4
        /// `Authorization` header region at request time. Only valid on routes
        /// whose parent provider uses an AWS credential — validated at startup.
        #[serde(default)]
        region_capture_group: Option<String>,
        /// When `true`, the model is extracted from the `route` regex's named
        /// capture group `model`. Required (and must be `true`) on routes whose
        /// variant returns `true` from `must_check_model_in_url()`; must be
        /// `false` on body-based variants. Validated at startup.
        #[serde(default)]
        capture_model: bool,
    },
    AwsBedrockConverseStream {
        route: LiteralOrRegex,
        #[serde(default)]
        credential: Option<Credential>,
        /// Optional name of a regex capture group in `route` whose value is the
        /// AWS region for the request. Reconciled with the inbound SigV4
        /// `Authorization` header region at request time. Only valid on routes
        /// whose parent provider uses an AWS credential — validated at startup.
        #[serde(default)]
        region_capture_group: Option<String>,
        /// When `true`, the model is extracted from the `route` regex's named
        /// capture group `model`. Required (and must be `true`) on routes whose
        /// variant returns `true` from `must_check_model_in_url()`; must be
        /// `false` on body-based variants. Validated at startup.
        #[serde(default)]
        capture_model: bool,
    },
    AwsBedrockInvokeModelWithResponseStream {
        route: LiteralOrRegex,
        #[serde(default)]
        credential: Option<Credential>,
        /// Optional name of a regex capture group in `route` whose value is the
        /// AWS region for the request. Reconciled with the inbound SigV4
        /// `Authorization` header region at request time. Only valid on routes
        /// whose parent provider uses an AWS credential — validated at startup.
        #[serde(default)]
        region_capture_group: Option<String>,
        /// When `true`, the model is extracted from the `route` regex's named
        /// capture group `model`. Required (and must be `true`) on routes whose
        /// variant returns `true` from `must_check_model_in_url()`; must be
        /// `false` on body-based variants. Validated at startup.
        #[serde(default)]
        capture_model: bool,
    },
    GcpVertexV1ModelsGenerateContent {
        route: LiteralOrRegex,
        #[serde(default)]
        credential: Option<Credential>,
        /// Optional name of a regex capture group in `route` whose value is the
        /// AWS region for the request. Reconciled with the inbound SigV4
        /// `Authorization` header region at request time. Only valid on routes
        /// whose parent provider uses an AWS credential — validated at startup.
        #[serde(default)]
        region_capture_group: Option<String>,
        /// When `true`, the model is extracted from the `route` regex's named
        /// capture group `model`. Required (and must be `true`) on routes whose
        /// variant returns `true` from `must_check_model_in_url()`; must be
        /// `false` on body-based variants. Validated at startup.
        #[serde(default)]
        capture_model: bool,
    },
    GcpVertexV1ModelsStreamGenerateContent {
        route: LiteralOrRegex,
        #[serde(default)]
        credential: Option<Credential>,
        /// Optional name of a regex capture group in `route` whose value is the
        /// AWS region for the request. Reconciled with the inbound SigV4
        /// `Authorization` header region at request time. Only valid on routes
        /// whose parent provider uses an AWS credential — validated at startup.
        #[serde(default)]
        region_capture_group: Option<String>,
        /// When `true`, the model is extracted from the `route` regex's named
        /// capture group `model`. Required (and must be `true`) on routes whose
        /// variant returns `true` from `must_check_model_in_url()`; must be
        /// `false` on body-based variants. Validated at startup.
        #[serde(default)]
        capture_model: bool,
    },
    GoogleV1betaModelsGenerateContent {
        route: LiteralOrRegex,
        #[serde(default)]
        credential: Option<Credential>,
        /// Optional name of a regex capture group in `route` whose value is the
        /// AWS region for the request. Reconciled with the inbound SigV4
        /// `Authorization` header region at request time. Only valid on routes
        /// whose parent provider uses an AWS credential — validated at startup.
        #[serde(default)]
        region_capture_group: Option<String>,
        /// When `true`, the model is extracted from the `route` regex's named
        /// capture group `model`. Required (and must be `true`) on routes whose
        /// variant returns `true` from `must_check_model_in_url()`; must be
        /// `false` on body-based variants. Validated at startup.
        #[serde(default)]
        capture_model: bool,
    },
    GoogleV1betaModelsStreamGenerateContent {
        route: LiteralOrRegex,
        #[serde(default)]
        credential: Option<Credential>,
        /// Optional name of a regex capture group in `route` whose value is the
        /// AWS region for the request. Reconciled with the inbound SigV4
        /// `Authorization` header region at request time. Only valid on routes
        /// whose parent provider uses an AWS credential — validated at startup.
        #[serde(default)]
        region_capture_group: Option<String>,
        /// When `true`, the model is extracted from the `route` regex's named
        /// capture group `model`. Required (and must be `true`) on routes whose
        /// variant returns `true` from `must_check_model_in_url()`; must be
        /// `false` on body-based variants. Validated at startup.
        #[serde(default)]
        capture_model: bool,
    },
    OpenaiV1ChatCompletions {
        route: LiteralOrRegex,
        #[serde(default)]
        credential: Option<Credential>,
        /// Optional name of a regex capture group in `route` whose value is the
        /// AWS region for the request. Reconciled with the inbound SigV4
        /// `Authorization` header region at request time. Only valid on routes
        /// whose parent provider uses an AWS credential — validated at startup.
        #[serde(default)]
        region_capture_group: Option<String>,
        /// When `true`, the model is extracted from the `route` regex's named
        /// capture group `model`. Required (and must be `true`) on routes whose
        /// variant returns `true` from `must_check_model_in_url()`; must be
        /// `false` on body-based variants. Validated at startup.
        #[serde(default)]
        capture_model: bool,
    },
    OpenaiV1Embeddings {
        route: LiteralOrRegex,
        #[serde(default)]
        credential: Option<Credential>,
        /// Optional name of a regex capture group in `route` whose value is the
        /// AWS region for the request. Reconciled with the inbound SigV4
        /// `Authorization` header region at request time. Only valid on routes
        /// whose parent provider uses an AWS credential — validated at startup.
        #[serde(default)]
        region_capture_group: Option<String>,
        /// When `true`, the model is extracted from the `route` regex's named
        /// capture group `model`. Required (and must be `true`) on routes whose
        /// variant returns `true` from `must_check_model_in_url()`; must be
        /// `false` on body-based variants. Validated at startup.
        #[serde(default)]
        capture_model: bool,
    },
    OpenaiV1Responses {
        route: LiteralOrRegex,
        #[serde(default)]
        credential: Option<Credential>,
        /// Optional name of a regex capture group in `route` whose value is the
        /// AWS region for the request. Reconciled with the inbound SigV4
        /// `Authorization` header region at request time. Only valid on routes
        /// whose parent provider uses an AWS credential — validated at startup.
        #[serde(default)]
        region_capture_group: Option<String>,
        /// When `true`, the model is extracted from the `route` regex's named
        /// capture group `model`. Required (and must be `true`) on routes whose
        /// variant returns `true` from `must_check_model_in_url()`; must be
        /// `false` on body-based variants. Validated at startup.
        #[serde(default)]
        capture_model: bool,
    },
}

impl SpecialRoute {
    /// Discriminant of this variant, used by the rate-limiter to match
    /// `special_route` scopes. The string spelling is guaranteed to match
    /// the `serde(rename_all = "snake_case")` tag this enum deserializes
    /// with, so it stays in lockstep with [`SpecialRouteKind`].
    pub fn kind(&self) -> SpecialRouteKind {
        match self {
            SpecialRoute::AnthropicV1Messages { .. } => SpecialRouteKind::AnthropicV1Messages,
            SpecialRoute::AwsBedrockConverse { .. } => SpecialRouteKind::AwsBedrockConverse,
            SpecialRoute::AwsBedrockConverseStream { .. } => {
                SpecialRouteKind::AwsBedrockConverseStream
            }
            SpecialRoute::AwsBedrockInvokeModel { .. } => SpecialRouteKind::AwsBedrockInvokeModel,
            SpecialRoute::AwsBedrockInvokeModelWithResponseStream { .. } => {
                SpecialRouteKind::AwsBedrockInvokeModelWithResponseStream
            }
            SpecialRoute::GcpVertexV1ModelsGenerateContent { .. } => {
                SpecialRouteKind::GcpVertexV1ModelsGenerateContent
            }
            SpecialRoute::GcpVertexV1ModelsStreamGenerateContent { .. } => {
                SpecialRouteKind::GcpVertexV1ModelsStreamGenerateContent
            }
            SpecialRoute::GoogleV1betaModelsGenerateContent { .. } => {
                SpecialRouteKind::GoogleV1betaModelsGenerateContent
            }
            SpecialRoute::GoogleV1betaModelsStreamGenerateContent { .. } => {
                SpecialRouteKind::GoogleV1betaModelsStreamGenerateContent
            }
            SpecialRoute::OpenaiV1ChatCompletions { .. } => {
                SpecialRouteKind::OpenaiV1ChatCompletions
            }
            SpecialRoute::OpenaiV1Embeddings { .. } => SpecialRouteKind::OpenaiV1Embeddings,
            SpecialRoute::OpenaiV1Responses { .. } => SpecialRouteKind::OpenaiV1Responses,
        }
    }

    /// Returns the route pattern for this special route.
    pub fn route(&self) -> &LiteralOrRegex {
        match self {
            SpecialRoute::AnthropicV1Messages { route, .. }
            | SpecialRoute::AwsBedrockConverse { route, .. }
            | SpecialRoute::AwsBedrockConverseStream { route, .. }
            | SpecialRoute::AwsBedrockInvokeModel { route, .. }
            | SpecialRoute::AwsBedrockInvokeModelWithResponseStream { route, .. }
            | SpecialRoute::GcpVertexV1ModelsGenerateContent { route, .. }
            | SpecialRoute::GcpVertexV1ModelsStreamGenerateContent { route, .. }
            | SpecialRoute::GoogleV1betaModelsGenerateContent { route, .. }
            | SpecialRoute::GoogleV1betaModelsStreamGenerateContent { route, .. }
            | SpecialRoute::OpenaiV1ChatCompletions { route, .. }
            | SpecialRoute::OpenaiV1Embeddings { route, .. }
            | SpecialRoute::OpenaiV1Responses { route, .. } => route,
        }
    }

    /// Returns the credential override for this special route, if configured.
    pub fn credential(&self) -> Option<&Credential> {
        match self {
            SpecialRoute::AnthropicV1Messages { credential, .. }
            | SpecialRoute::AwsBedrockConverse { credential, .. }
            | SpecialRoute::AwsBedrockConverseStream { credential, .. }
            | SpecialRoute::AwsBedrockInvokeModel { credential, .. }
            | SpecialRoute::AwsBedrockInvokeModelWithResponseStream { credential, .. }
            | SpecialRoute::GcpVertexV1ModelsGenerateContent { credential, .. }
            | SpecialRoute::GcpVertexV1ModelsStreamGenerateContent { credential, .. }
            | SpecialRoute::GoogleV1betaModelsGenerateContent { credential, .. }
            | SpecialRoute::GoogleV1betaModelsStreamGenerateContent { credential, .. }
            | SpecialRoute::OpenaiV1ChatCompletions { credential, .. }
            | SpecialRoute::OpenaiV1Embeddings { credential, .. }
            | SpecialRoute::OpenaiV1Responses { credential, .. } => credential.as_ref(),
        }
    }

    /// Returns the name of the regex capture group used to extract the region
    /// from the request path, if configured. Only meaningful on routes whose
    /// parent provider uses an AWS credential.
    pub fn region_capture_group(&self) -> Option<&str> {
        match self {
            SpecialRoute::AnthropicV1Messages {
                region_capture_group,
                ..
            }
            | SpecialRoute::AwsBedrockConverse {
                region_capture_group,
                ..
            }
            | SpecialRoute::AwsBedrockConverseStream {
                region_capture_group,
                ..
            }
            | SpecialRoute::AwsBedrockInvokeModel {
                region_capture_group,
                ..
            }
            | SpecialRoute::AwsBedrockInvokeModelWithResponseStream {
                region_capture_group,
                ..
            }
            | SpecialRoute::GcpVertexV1ModelsGenerateContent {
                region_capture_group,
                ..
            }
            | SpecialRoute::GcpVertexV1ModelsStreamGenerateContent {
                region_capture_group,
                ..
            }
            | SpecialRoute::GoogleV1betaModelsGenerateContent {
                region_capture_group,
                ..
            }
            | SpecialRoute::GoogleV1betaModelsStreamGenerateContent {
                region_capture_group,
                ..
            }
            | SpecialRoute::OpenaiV1ChatCompletions {
                region_capture_group,
                ..
            }
            | SpecialRoute::OpenaiV1Embeddings {
                region_capture_group,
                ..
            }
            | SpecialRoute::OpenaiV1Responses {
                region_capture_group,
                ..
            } => region_capture_group.as_deref(),
        }
    }

    /// Whether the model should be extracted from the `route` regex's named
    /// capture group `model`. Required (and thus always `true` after config
    /// validation) on routes where [`Self::must_check_model_in_url`] is `true`.
    pub fn capture_model(&self) -> bool {
        match self {
            SpecialRoute::AnthropicV1Messages { capture_model, .. }
            | SpecialRoute::AwsBedrockConverse { capture_model, .. }
            | SpecialRoute::AwsBedrockConverseStream { capture_model, .. }
            | SpecialRoute::AwsBedrockInvokeModel { capture_model, .. }
            | SpecialRoute::AwsBedrockInvokeModelWithResponseStream { capture_model, .. }
            | SpecialRoute::GcpVertexV1ModelsGenerateContent { capture_model, .. }
            | SpecialRoute::GcpVertexV1ModelsStreamGenerateContent { capture_model, .. }
            | SpecialRoute::GoogleV1betaModelsGenerateContent { capture_model, .. }
            | SpecialRoute::GoogleV1betaModelsStreamGenerateContent { capture_model, .. }
            | SpecialRoute::OpenaiV1ChatCompletions { capture_model, .. }
            | SpecialRoute::OpenaiV1Embeddings { capture_model, .. }
            | SpecialRoute::OpenaiV1Responses { capture_model, .. } => *capture_model,
        }
    }

    /// Tries to extract the model from the URL path using the route's named
    /// capture group `model`. Returns `Some(model)` if extracted, `None` if
    /// this route type doesn't use URL extraction or the capture failed.
    pub fn check_model_in_url<'a>(&self, path: &'a str) -> Option<&'a str> {
        if !self.must_check_model_in_url() {
            return None;
        }
        // Config validation guarantees `capture_model` is `true` on URL-based
        // variants; fall through to `None` only if a caller bypasses validation.
        if !self.capture_model() {
            return None;
        }
        self.route().capture_named(path, "model")
    }

    /// Returns `true` if this route type extracts the model from the URL path.
    pub fn must_check_model_in_url(&self) -> bool {
        match self {
            SpecialRoute::AwsBedrockConverse { .. }
            | SpecialRoute::AwsBedrockConverseStream { .. }
            | SpecialRoute::AwsBedrockInvokeModel { .. }
            | SpecialRoute::AwsBedrockInvokeModelWithResponseStream { .. }
            | SpecialRoute::GcpVertexV1ModelsGenerateContent { .. }
            | SpecialRoute::GcpVertexV1ModelsStreamGenerateContent { .. }
            | SpecialRoute::GoogleV1betaModelsGenerateContent { .. }
            | SpecialRoute::GoogleV1betaModelsStreamGenerateContent { .. } => true,

            SpecialRoute::AnthropicV1Messages { .. }
            | SpecialRoute::OpenaiV1ChatCompletions { .. }
            | SpecialRoute::OpenaiV1Embeddings { .. }
            | SpecialRoute::OpenaiV1Responses { .. } => false,
        }
    }

    /// Returns `true` if this route type has the concept of a region(and is thus
    /// compatible with a provider-level `region_allowlist` / `region_denylist`).
    /// Currently only the AWS Bedrock route types qualify.
    pub fn is_region_compatible(&self) -> bool {
        match self {
            SpecialRoute::AwsBedrockConverse { .. }
            | SpecialRoute::AwsBedrockConverseStream { .. }
            | SpecialRoute::AwsBedrockInvokeModel { .. }
            | SpecialRoute::AwsBedrockInvokeModelWithResponseStream { .. } => true,

            SpecialRoute::AnthropicV1Messages { .. }
            | SpecialRoute::GcpVertexV1ModelsGenerateContent { .. }
            | SpecialRoute::GcpVertexV1ModelsStreamGenerateContent { .. }
            | SpecialRoute::GoogleV1betaModelsGenerateContent { .. }
            | SpecialRoute::GoogleV1betaModelsStreamGenerateContent { .. }
            | SpecialRoute::OpenaiV1ChatCompletions { .. }
            | SpecialRoute::OpenaiV1Embeddings { .. }
            | SpecialRoute::OpenaiV1Responses { .. } => false,
        }
    }

    /// Returns `true` if this route type extracts the model from the JSON request body.
    pub fn must_check_model_in_body(&self) -> bool {
        match self {
            SpecialRoute::AnthropicV1Messages { .. }
            | SpecialRoute::OpenaiV1ChatCompletions { .. }
            | SpecialRoute::OpenaiV1Embeddings { .. }
            | SpecialRoute::OpenaiV1Responses { .. } => true,

            SpecialRoute::AwsBedrockConverse { .. }
            | SpecialRoute::AwsBedrockConverseStream { .. }
            | SpecialRoute::AwsBedrockInvokeModel { .. }
            | SpecialRoute::AwsBedrockInvokeModelWithResponseStream { .. }
            | SpecialRoute::GcpVertexV1ModelsGenerateContent { .. }
            | SpecialRoute::GcpVertexV1ModelsStreamGenerateContent { .. }
            | SpecialRoute::GoogleV1betaModelsGenerateContent { .. }
            | SpecialRoute::GoogleV1betaModelsStreamGenerateContent { .. } => false,
        }
    }
}

fn default_use_tls() -> bool {
    true
}

/// Deserializer for fields that are semantically `Option<String>` but where
/// an explicit empty string is meaningless. Rejects `""` at load time so
/// the runtime never has to treat `Some("")` as "unset".
fn deserialize_non_empty_optional_string<'de, D>(
    deserializer: D,
) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s = String::deserialize(deserializer)?;
    if s.is_empty() {
        Err(serde::de::Error::custom(
            "must be a non-empty string; omit the field to leave it unset",
        ))
    } else {
        Ok(Some(s))
    }
}

/// The result of loading a config file, including metadata about which providers
/// the user explicitly mentioned (vs. inherited from defaults).
#[derive(Debug)]
pub struct LoadedConfig {
    pub config: Config,
    /// Provider names that appeared in the user's config file.
    /// Providers only from builtin defaults are NOT in this set.
    pub user_specified_providers: HashSet<String>,
}

impl Config {
    pub fn from_file(path: &std::path::Path) -> Result<LoadedConfig, ConfigError> {
        let contents = std::fs::read_to_string(path)
            .map_err(|e| ConfigError::ReadFile(path.to_path_buf(), e))?;
        let override_val: toml::Value =
            toml::from_str(&contents).map_err(|e| ConfigError::ParseToml(path.to_path_buf(), e))?;

        // Track which providers the user explicitly mentioned (they will require credentials)
        let user_specified_providers: HashSet<String> = override_val
            .get("providers")
            .and_then(|v| v.as_table())
            .map(|t| t.keys().cloned().collect())
            .unwrap_or_default();

        let mut base = default_config_value();
        deep_merge::deep_merge(&mut base, override_val);

        let config: Config = base
            .try_into()
            .map_err(|e| ConfigError::ParseToml(path.to_path_buf(), e))?;
        config
            .rate_limiting
            .validate(&config.auth)
            .map_err(|e| ConfigError::RateLimiting(path.to_path_buf(), e))?;
        validate_special_routes(&config)
            .map_err(|e| ConfigError::SpecialRoutes(path.to_path_buf(), e))?;

        // Providers with region_allowlist/denylist may only configure
        // region-compatible special routes (AWS Bedrock variants). A non-AWS
        // special route on such a provider would silently bypass the region
        // check, so reject the config at load time.
        for (name, provider) in &config.providers {
            let has_region_list =
                provider.region_allowlist.is_some() || provider.region_denylist.is_some();
            if !has_region_list {
                continue;
            }
            for route in &provider.special_routes {
                if !route.is_region_compatible() {
                    return Err(ConfigError::ProviderRegionIncompatibleRoute {
                        path: path.to_path_buf(),
                        provider: name.to_string(),
                        route_kind: route.kind(),
                    });
                }
            }
        }

        Ok(LoadedConfig {
            config,
            user_specified_providers,
        })
    }
}

/// Cross-field validation between providers and their `special_routes`.
///
/// Checks `region_capture_group`:
/// - The parent provider must use an AWS credential (only AWS supports per-request
///   region selection).
/// - The named capture group must exist in the route's regex.
///
/// Checks `capture_model`:
/// - Must be `true` on every route variant where `must_check_model_in_url()` is true.
/// - Must be `false` on body-based variants where it would be meaningless.
/// - When `true`, the route's regex must define a named capture group `model`.
fn validate_special_routes(config: &Config) -> Result<(), String> {
    for (provider_name, provider) in &config.providers {
        for special_route in &provider.special_routes {
            if let Some(name) = special_route.region_capture_group() {
                if !matches!(provider.credential.kind, CredentialKind::Aws(_)) {
                    return Err(format!(
                        "provider '{provider_name}' is not region-capable (only AWS providers \
                         support `region_capture_group`), but a special_route declares \
                         `region_capture_group = \"{name}\"`"
                    ));
                }
                if !special_route.route().has_capture_name(name) {
                    return Err(format!(
                        "special_route in provider '{provider_name}' declares \
                         `region_capture_group = \"{name}\"` but the route regex `{route}` \
                         does not define a capture group with that name",
                        route = special_route.route(),
                    ));
                }
            }

            match (
                special_route.must_check_model_in_url(),
                special_route.capture_model(),
            ) {
                (true, false) => {
                    return Err(format!(
                        "special_route of type `{kind:?}` in provider '{provider_name}' \
                         extracts the model from the URL and must set `capture_model = true`; \
                         its `route` regex must define a named capture group `model`",
                        kind = special_route.kind(),
                    ));
                }
                (true, true) => {
                    if !special_route.route().has_capture_name("model") {
                        return Err(format!(
                            "special_route in provider '{provider_name}' sets \
                             `capture_model = true` but the route regex `{route}` \
                             does not define a named capture group `model`",
                            route = special_route.route(),
                        ));
                    }
                }
                (false, true) => {
                    return Err(format!(
                        "special_route of type `{kind:?}` in provider '{provider_name}' \
                         extracts the model from the request body, so `capture_model = true` \
                         is not valid here",
                        kind = special_route.kind(),
                    ));
                }
                (false, false) => {}
            }
        }
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("failed to read config file {0}: {1}")]
    ReadFile(std::path::PathBuf, std::io::Error),
    #[error("failed to parse config file {0}: {1}")]
    ParseToml(std::path::PathBuf, toml::de::Error),
    #[error("invalid `[rate_limiting]` in config file {0}: {1}")]
    RateLimiting(std::path::PathBuf, String),
    #[error("invalid `special_routes` in config file {0}: {1}")]
    SpecialRoutes(std::path::PathBuf, String),
    #[error(
        "provider `{provider}` in {path} sets `region_allowlist`/`region_denylist` but has a special route of type `{route_kind:?}` which does not support region checks"
    )]
    ProviderRegionIncompatibleRoute {
        path: std::path::PathBuf,
        provider: String,
        route_kind: SpecialRouteKind,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn test_builtin_defaults_valid() {
        let _config: Config = default_config();
        let _value: toml::Value = default_config_value();
    }

    #[test]
    fn test_config_from_file_good() {
        let file_toml = r#"
            [providers.openai]
            model_denylist = ["gpt-6", "gpt-5-preview"]

            [providers.anthropic]
            hostname = "api.anthropic.com"
            model_allowlist = ["claude-sonnet-4-20250514"]

            [providers.custom]
            hostname = "localhost:3000"
            model_allowlist = ["my-model"]
            model_denylist = ["my-model-deprecated"]
        "#;

        let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
        tmp.write_all(file_toml.as_bytes())
            .expect("write temp file");

        let config = Config::from_file(tmp.path()).expect("parse config").config;

        // OpenAI: hostname kept from defaults, denylist overridden, allowlist not set
        let openai = &config.providers["openai"];
        assert_eq!(openai.hostname, "api.openai.com");
        assert!(openai.model_allowlist.is_none());
        assert_eq!(
            openai.model_denylist.as_deref(),
            Some(
                vec![
                    LiteralOrRegex::Literal("gpt-6".into()),
                    LiteralOrRegex::Literal("gpt-5-preview".into())
                ]
                .as_slice()
            )
        );

        // Anthropic: builtin provider overridden by user, allowlist set, denylist not set
        let anthropic = &config.providers["anthropic"];
        assert_eq!(anthropic.hostname, "api.anthropic.com");
        assert_eq!(
            anthropic.model_allowlist.as_deref(),
            Some(vec![LiteralOrRegex::Literal("claude-sonnet-4-20250514".into())].as_slice())
        );
        assert!(anthropic.model_denylist.is_none());

        // Custom: new provider, all fields explicitly set
        let custom = &config.providers["custom"];
        assert_eq!(custom.hostname, "localhost:3000");
        assert_eq!(
            custom.model_allowlist.as_deref(),
            Some(vec![LiteralOrRegex::Literal("my-model".into())].as_slice())
        );
        assert_eq!(
            custom.model_denylist.as_deref(),
            Some(vec![LiteralOrRegex::Literal("my-model-deprecated".into())].as_slice())
        );

        // Total provider count: builtin (openai + anthropic + google_ai_studio + aws_bedrock + gcp_vertex) + custom
        assert_eq!(config.providers.len(), 6);
    }

    #[test]
    fn test_user_specified_providers_tracked() {
        let tmp = write_temp_config(
            r#"
            [providers.openai]
            model_denylist = ["gpt-6"]

            [providers.custom]
            hostname = "api.example.com"
            "#,
        );

        let loaded = Config::from_file(tmp.path()).expect("parse config");
        // User mentioned openai and custom
        assert!(loaded.user_specified_providers.contains("openai"));
        assert!(loaded.user_specified_providers.contains("custom"));
        // Builtin providers not mentioned by user are absent
        assert_eq!(loaded.user_specified_providers.len(), 2);
    }

    #[test]
    fn test_user_specified_providers_empty_config() {
        // Empty config — no user-specified providers
        let tmp = write_temp_config("");

        let loaded = Config::from_file(tmp.path()).expect("parse config");
        assert!(loaded.user_specified_providers.is_empty());
        // But builtin providers are still present
        assert!(loaded.config.providers.contains_key("openai"));
        assert!(loaded.config.providers.contains_key("anthropic"));
    }

    fn write_temp_config(content: &str) -> tempfile::NamedTempFile {
        let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
        tmp.write_all(content.as_bytes()).expect("write temp file");
        tmp
    }

    #[test]
    fn test_config_from_file_good_with_regex_patterns() {
        let tmp = write_temp_config(
            r#"
            [providers.openai]
            model_allowlist = ["regex::^gpt-4.*", "gpt-3.5-turbo"]
            model_denylist = ["regex::.*-preview$"]
            "#,
        );

        let config = Config::from_file(tmp.path()).expect("parse config").config;
        let openai = &config.providers["openai"];
        assert_eq!(
            openai.model_allowlist.as_deref(),
            Some(
                vec![
                    LiteralOrRegex::regex("^gpt-4.*").expect("valid regex"),
                    LiteralOrRegex::Literal("gpt-3.5-turbo".into()),
                ]
                .as_slice()
            )
        );
        assert_eq!(
            openai.model_denylist.as_deref(),
            Some(vec![LiteralOrRegex::regex(".*-preview$").expect("valid regex")].as_slice())
        );
    }

    #[test]
    fn test_config_from_file_good_with_region_allowlist_denylist() {
        let tmp = write_temp_config(
            r#"
            [providers.aws_bedrock]
            region_allowlist = ["us-east-1", "regex::^us-west-.*"]
            region_denylist = ["us-west-1"]
            "#,
        );

        let config = Config::from_file(tmp.path()).expect("parse config").config;
        let aws = &config.providers["aws_bedrock"];
        assert_eq!(
            aws.region_allowlist.as_deref(),
            Some(
                vec![
                    LiteralOrRegex::Literal("us-east-1".into()),
                    LiteralOrRegex::regex("^us-west-.*").expect("valid regex"),
                ]
                .as_slice()
            )
        );
        assert_eq!(
            aws.region_denylist.as_deref(),
            Some(vec![LiteralOrRegex::Literal("us-west-1".into())].as_slice())
        );

        // Defaults: providers without explicit region lists leave them as None.
        let default_config = Config::default();
        let default_aws = &default_config.providers["aws_bedrock"];
        assert!(default_aws.region_allowlist.is_none());
        assert!(default_aws.region_denylist.is_none());
    }

    #[test]
    fn test_config_from_file_good_with_credential() {
        let tmp = write_temp_config(
            r#"
            [providers.openai]
            credential = { type = "bearer", source = "env::MY_API_KEY" }
            special_routes = [
              { type = "openai_v1_responses", route = "/v1/responses", credential = { type = "none" } },
              { type = "openai_v1_chat_completions", route = "/v1/chat/completions" },
            ]

            [providers.nocred]
            hostname = "api.example.com"
            credential = { type = "none" }

            [providers.custom_header]
            hostname = "api.example.com"
            credential = { type = "header", source = "env::CUSTOM_KEY", header = "X-Custom-Key" }
            "#,
        );

        let config = Config::from_file(tmp.path()).expect("parse config").config;

        // OpenAI: bearer credential set
        let openai = &config.providers["openai"];
        match &openai.credential.kind {
            CredentialKind::Bearer(b) => {
                assert_eq!(b.source, CredentialSource::Env("MY_API_KEY".into()));
            }
            other => panic!("expected Bearer, got {other:?}"),
        }
        assert!(matches!(
            openai.special_routes[0].credential().map(|c| &c.kind),
            Some(CredentialKind::None(_))
        ));
        assert!(openai.special_routes[1].credential().is_none());

        // nocred: explicit none
        assert!(matches!(
            config.providers["nocred"].credential.kind,
            CredentialKind::None(_)
        ));

        // custom_header: header credential
        match &config.providers["custom_header"].credential.kind {
            CredentialKind::Header(h) => {
                assert_eq!(h.source, CredentialSource::Env("CUSTOM_KEY".into()));
                assert_eq!(h.header, "X-Custom-Key");
            }
            other => panic!("expected Header, got {other:?}"),
        }

        // Default config: OpenAI has bearer credential from defaults.toml
        let default_config = Config::default();
        assert!(matches!(
            default_config.providers["openai"].credential.kind,
            CredentialKind::Bearer(_)
        ));

        // Default config: Anthropic has header credential from defaults.toml
        match &default_config.providers["anthropic"].credential.kind {
            CredentialKind::Header(h) => {
                assert_eq!(h.source, CredentialSource::Env("ANTHROPIC_API_KEY".into()));
                assert_eq!(h.header, "X-API-Key");
            }
            other => panic!("expected Header for anthropic, got {other:?}"),
        }

        // Default config: Google AI Studio uses header auth by default, but the
        // OpenAI-compatible route overrides to Bearer auth.
        let google = &default_config.providers["google_ai_studio"];
        match &google.credential.kind {
            CredentialKind::Header(h) => {
                assert_eq!(h.source, CredentialSource::Env("GEMINI_API_KEY".into()));
                assert_eq!(h.header, "x-goog-api-key");
            }
            other => panic!("expected Header for google_ai_studio, got {other:?}"),
        }
        let openai_compat_route = google
            .special_routes
            .iter()
            .find(|route| route.route().matches("/v1beta/openai/chat/completions"))
            .expect("google openai-compatible route should exist");
        match openai_compat_route.credential().map(|c| &c.kind) {
            Some(CredentialKind::Bearer(b)) => {
                assert_eq!(b.source, CredentialSource::Env("GEMINI_API_KEY".into()));
            }
            other => {
                panic!("expected Bearer override for google openai-compatible route, got {other:?}")
            }
        }
    }

    #[test]
    fn test_region_list_with_only_bedrock_routes_is_accepted() {
        let tmp = write_temp_config(
            r#"
            [providers.aws_bedrock]
            region_allowlist = ["us-east-1"]
            "#,
        );
        // Default aws_bedrock provider's special_routes are all AwsBedrock*
        // variants, so the validation passes.
        let _ = Config::from_file(tmp.path()).expect("parse config");
    }

    #[test]
    fn test_region_list_with_non_bedrock_route_is_rejected() {
        // openai provider's defaults include openai_v1_chat_completions, which
        // is not region-compatible. Adding a region list must error.
        let tmp = write_temp_config(
            r#"
            [providers.openai]
            region_allowlist = ["us-east-1"]
            "#,
        );
        let err = Config::from_file(tmp.path()).unwrap_err();
        assert!(
            matches!(
                err,
                ConfigError::ProviderRegionIncompatibleRoute { ref provider, .. }
                    if provider == "openai"
            ),
            "expected ProviderRegionIncompatibleRoute, got: {err}"
        );
    }

    #[test]
    fn test_region_denylist_alone_triggers_validation() {
        // Same check but via region_denylist on a brand-new provider that
        // explicitly declares a non-bedrock special route.
        let tmp = write_temp_config(
            r#"
            [providers.custom]
            hostname = "api.example.com"
            region_denylist = ["us-west-1"]
            special_routes = [
              { type = "anthropic_v1_messages", route = "/v1/messages" },
            ]
            "#,
        );
        let err = Config::from_file(tmp.path()).unwrap_err();
        assert!(
            matches!(
                err,
                ConfigError::ProviderRegionIncompatibleRoute {
                    route_kind: SpecialRouteKind::AnthropicV1Messages,
                    ..
                }
            ),
            "expected ProviderRegionIncompatibleRoute for anthropic_v1_messages, got: {err}"
        );
    }

    #[test]
    fn test_region_list_with_mixed_routes_is_rejected() {
        // Both bedrock-compatible and non-bedrock routes — the non-bedrock
        // one must trip the validation.
        let tmp = write_temp_config(
            r#"
            [providers.custom]
            hostname = "amazonaws.com"
            region_allowlist = ["us-east-1"]
            credential = { type = "aws", service_name = "bedrock", service_subdomain = "bedrock-runtime" }
            special_routes = [
              { type = "aws_bedrock_converse", route = "regex::/model/(?<model>[^/]+)/converse$", capture_model = true },
              { type = "openai_v1_chat_completions", route = "/v1/chat/completions" },
            ]
            "#,
        );
        let err = Config::from_file(tmp.path()).unwrap_err();
        assert!(
            matches!(
                err,
                ConfigError::ProviderRegionIncompatibleRoute {
                    route_kind: SpecialRouteKind::OpenaiV1ChatCompletions,
                    ..
                }
            ),
            "expected ProviderRegionIncompatibleRoute for openai_v1_chat_completions, got: {err}"
        );
    }

    #[test]
    fn test_no_region_list_allows_any_special_routes() {
        // Without region_allowlist/denylist set, the validation is skipped.
        let tmp = write_temp_config(
            r#"
            [providers.openai]
            "#,
        );
        let _ = Config::from_file(tmp.path()).expect("parse config");
    }

    #[test]
    fn test_config_from_file_bad_missing_hostname() {
        let tmp = write_temp_config(
            r#"
            [providers.new_provider]
            model_allowlist = ["my-model"]
            "#,
        );
        let err = Config::from_file(tmp.path()).unwrap_err();
        assert!(
            err.to_string().contains("hostname"),
            "expected error about missing hostname, got: {err}"
        );
    }

    #[test]
    fn test_config_from_file_bad_invalid_toml() {
        let tmp = write_temp_config("this is not [valid toml");
        assert!(Config::from_file(tmp.path()).is_err());
    }

    #[test]
    fn test_config_from_file_bad_wrong_type_hostname() {
        let tmp = write_temp_config(
            r#"
            [providers.bad]
            hostname = 12345
            "#,
        );
        assert!(Config::from_file(tmp.path()).is_err());
    }

    #[test]
    fn test_config_from_file_bad_wrong_type_allowlist() {
        let tmp = write_temp_config(
            r#"
            [providers.openai]
            model_allowlist = "not-an-array"
            "#,
        );
        assert!(Config::from_file(tmp.path()).is_err());
    }

    #[test]
    fn test_config_from_file_bad_invalid_regex_allowlist() {
        let tmp = write_temp_config(
            r#"
            [providers.openai]
            route_allowlist = ["regex::[invalid"]
            "#,
        );
        assert!(Config::from_file(tmp.path()).is_err());
    }

    #[test]
    fn test_config_from_file_bad_nonexistent_file() {
        let path = std::path::Path::new("/tmp/nonexistent_nanogateway_config.toml");
        let err = Config::from_file(path).unwrap_err();
        assert!(matches!(err, ConfigError::ReadFile(..)));
    }

    #[test]
    fn test_otel_provider_name_override_round_trips() {
        // Built-in provider keeps its default mapping when no override is set.
        // User-defined provider declares the spec-blessed alias.
        let tmp = write_temp_config(
            r#"
            [providers.my_openai_proxy]
            hostname = "openai-proxy.internal"
            otel_provider_name = "openai"
            "#,
        );
        let config = Config::from_file(tmp.path()).expect("parse config").config;

        let openai = &config.providers["openai"];
        assert!(openai.otel_provider_name.is_none());

        let proxy = &config.providers["my_openai_proxy"];
        assert_eq!(proxy.otel_provider_name.as_deref(), Some("openai"));
        assert_eq!(proxy.hostname, "openai-proxy.internal");
    }

    #[test]
    fn test_otel_provider_name_empty_string_rejected() {
        // `Some("")` is meaningless — force users to either omit the field
        // or supply a real value, instead of silently treating `""` as unset.
        let tmp = write_temp_config(
            r#"
            [providers.my_openai_proxy]
            hostname = "openai-proxy.internal"
            otel_provider_name = ""
            "#,
        );
        let err = Config::from_file(tmp.path()).unwrap_err();
        assert!(
            err.to_string().contains("non-empty"),
            "expected non-empty-string error, got: {err}"
        );
    }

    #[test]
    fn test_config_from_file_bad_unknown_field() {
        let tmp = write_temp_config(
            r#"
            [providers.openai]
            not_a_real_field = "surprise"
            "#,
        );
        assert!(Config::from_file(tmp.path()).is_err());
    }

    #[test]
    fn test_config_from_file_bad_unknown_top_level_field() {
        let tmp = write_temp_config(
            r#"
            [provider.openai]
            hostname = "api.openai.com"
            "#,
        );
        assert!(Config::from_file(tmp.path()).is_err());
    }

    #[test]
    fn test_config_rejects_reserved_provider_name() {
        // `tensorzero::` is reserved for built-in resources; a user-defined
        // provider key may not collide with that namespace.
        let tmp = write_temp_config(
            r#"
            [providers."tensorzero::ghost"]
            hostname = "api.example.com"
            "#,
        );
        let err = Config::from_file(tmp.path()).unwrap_err();
        assert!(
            err.to_string().contains("tensorzero::"),
            "expected reserved-prefix error, got: {err}"
        );
    }

    #[test]
    fn test_must_check_model_in_url() {
        let route =
            LiteralOrRegex::Literal("/v1beta/models/gemini-2.0-flash:generateContent".into());
        let google = SpecialRoute::GoogleV1betaModelsGenerateContent {
            route: route.clone(),
            credential: None,
            region_capture_group: None,
            capture_model: false,
        };
        let google_stream = SpecialRoute::GoogleV1betaModelsStreamGenerateContent {
            route,
            credential: None,
            region_capture_group: None,
            capture_model: false,
        };
        let openai = SpecialRoute::OpenaiV1ChatCompletions {
            route: LiteralOrRegex::Literal("/v1/chat/completions".into()),
            credential: None,
            region_capture_group: None,
            capture_model: false,
        };
        let anthropic = SpecialRoute::AnthropicV1Messages {
            route: LiteralOrRegex::Literal("/v1/messages".into()),
            credential: None,
            region_capture_group: None,
            capture_model: false,
        };

        assert!(google.must_check_model_in_url());
        assert!(google_stream.must_check_model_in_url());
        assert!(!openai.must_check_model_in_url());
        assert!(!anthropic.must_check_model_in_url());
    }

    #[test]
    fn test_check_model_in_url_capture_disabled() {
        // `capture_model = false` short-circuits — even on a route whose regex
        // *would* match, no model is extracted from the URL.
        let route = LiteralOrRegex::parse("regex::/v1beta/models/(?<model>[^/:]+):generateContent")
            .unwrap();
        let special = SpecialRoute::GoogleV1betaModelsGenerateContent {
            route,
            credential: None,
            region_capture_group: None,
            capture_model: false,
        };

        let path = "/v1beta/models/gemini-2.0-flash:generateContent";
        assert!(special.must_check_model_in_url());
        assert!(special.route().matches(path));
        assert!(special.check_model_in_url(path).is_none());
    }

    #[test]
    fn test_check_model_in_url_with_capture_group() {
        let route = LiteralOrRegex::parse("regex::/v1beta/models/(?<model>[^/:]+):generateContent")
            .unwrap();
        let special = SpecialRoute::GoogleV1betaModelsGenerateContent {
            route,
            credential: None,
            region_capture_group: None,
            capture_model: true,
        };

        let path = "/v1beta/models/gemini-2.0-flash:generateContent";
        assert!(special.must_check_model_in_url());
        assert_eq!(special.check_model_in_url(path), Some("gemini-2.0-flash"));
    }

    #[test]
    fn test_gcp_vertex_special_routes_capture_model() {
        let route = LiteralOrRegex::parse(
            "regex::/publishers/[^/]+/models/(?<model>[^/:]+):generateContent",
        )
        .unwrap();
        let special = SpecialRoute::GcpVertexV1ModelsGenerateContent {
            route,
            credential: None,
            region_capture_group: None,
            capture_model: true,
        };

        // Google publisher (Gemini)
        let path = "/v1/projects/my-proj/locations/global/publishers/google/models/gemini-3-flash-preview:generateContent";
        assert!(special.must_check_model_in_url());
        assert!(!special.must_check_model_in_body());
        assert!(special.route().matches(path));
        assert_eq!(
            special.check_model_in_url(path),
            Some("gemini-3-flash-preview")
        );

        // Anthropic publisher (Claude on Vertex) — same regex captures
        let claude_path = "/v1/projects/my-proj/locations/us-central1/publishers/anthropic/models/claude-sonnet-4-5@20250929:generateContent";
        assert_eq!(
            special.check_model_in_url(claude_path),
            Some("claude-sonnet-4-5@20250929")
        );
    }

    #[test]
    fn test_gcp_vertex_stream_special_route_does_not_match_non_stream() {
        let route =
            LiteralOrRegex::parse("regex::/publishers/[^/]+/models/([^/:]+):streamGenerateContent")
                .unwrap();
        let special = SpecialRoute::GcpVertexV1ModelsStreamGenerateContent {
            route,
            credential: None,
            region_capture_group: None,
            capture_model: false,
        };
        let non_stream = "/v1/projects/p/locations/global/publishers/google/models/gemini-3-flash-preview:generateContent";
        assert!(
            !special.route().matches(non_stream),
            "stream route must not match :generateContent"
        );
    }

    #[test]
    fn test_gcp_vertex_builtin_routes_present() {
        // The builtin defaults must register both Vertex routes so that
        // `model_allowlist` / `model_denylist` work out of the box.
        let cfg = default_config();
        let provider = cfg
            .providers
            .get("gcp_vertex")
            .expect("gcp_vertex provider missing from defaults");
        let kinds: Vec<_> = provider
            .special_routes
            .iter()
            .map(|sr| match sr {
                SpecialRoute::GcpVertexV1ModelsGenerateContent { .. } => "generate",
                SpecialRoute::GcpVertexV1ModelsStreamGenerateContent { .. } => "stream",
                _ => "other",
            })
            .collect();
        assert!(kinds.contains(&"generate"), "kinds: {kinds:?}");
        assert!(kinds.contains(&"stream"), "kinds: {kinds:?}");
    }

    #[test]
    fn test_region_capture_group_accepted_on_aws_provider() {
        let tmp = write_temp_config(
            r#"
            [providers.aws_bedrock]
            special_routes = [
                { type = "aws_bedrock_converse",
                  route = "regex::/regions/(?<region>[^/]+)/model/(?<model>[^/]+)/converse$",
                  region_capture_group = "region",
                  capture_model = true },
            ]
            "#,
        );
        let cfg = Config::from_file(tmp.path()).expect("parse config").config;
        let bedrock = &cfg.providers["aws_bedrock"];
        let sr = bedrock
            .special_routes
            .iter()
            .find(|sr| matches!(sr, SpecialRoute::AwsBedrockConverse { .. }))
            .expect("aws_bedrock_converse route present");
        assert_eq!(sr.region_capture_group(), Some("region"));
        assert!(sr.capture_model());
    }

    #[test]
    fn test_region_capture_group_rejected_on_non_aws_provider() {
        let tmp = write_temp_config(
            r#"
            [providers.openai]
            special_routes = [
                { type = "openai_v1_chat_completions",
                  route = "regex::/regions/(?<region>[^/]+)/v1/chat/completions$",
                  region_capture_group = "region" },
            ]
            "#,
        );
        let err = Config::from_file(tmp.path()).unwrap_err();
        assert!(matches!(err, ConfigError::SpecialRoutes(..)));
        let msg = err.to_string();
        assert!(
            msg.contains("not region-capable") && msg.contains("openai"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn test_region_capture_group_validates_named_group_exists() {
        // Regex has a named group called `service` but the config references `region`.
        let tmp = write_temp_config(
            r#"
            [providers.aws_bedrock]
            special_routes = [
                { type = "aws_bedrock_converse",
                  route = "regex::/(?<service>[^/]+)/model/([^/]+)/converse$",
                  region_capture_group = "region" },
            ]
            "#,
        );
        let ConfigError::SpecialRoutes(_, msg) = Config::from_file(tmp.path()).unwrap_err() else {
            panic!("expected ConfigError::SpecialRoutes");
        };
        assert_eq!(
            msg,
            "special_route in provider 'aws_bedrock' declares \
             `region_capture_group = \"region\"` but the route regex \
             `regex::/(?<service>[^/]+)/model/([^/]+)/converse$` \
             does not define a capture group with that name",
        );
    }

    #[test]
    fn test_capture_model_required_on_url_based_route() {
        // URL-based variants (must_check_model_in_url) must set
        // `capture_model = true`. Omitting it (default `false`) is a config error.
        let tmp = write_temp_config(
            r#"
            [providers.aws_bedrock]
            special_routes = [
                { type = "aws_bedrock_converse", route = "regex::/model/(?<model>[^/]+)/converse$" },
            ]
            "#,
        );
        let err = Config::from_file(tmp.path()).unwrap_err();
        assert!(matches!(err, ConfigError::SpecialRoutes(..)));
        let msg = err.to_string();
        assert!(
            msg.contains("capture_model") && msg.contains("AwsBedrockConverse"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn test_capture_model_rejected_on_body_based_route() {
        // Body-based variants extract the model from the JSON body, so
        // `capture_model = true` makes no sense and is rejected.
        let tmp = write_temp_config(
            r#"
            [providers.openai]
            special_routes = [
                { type = "openai_v1_chat_completions",
                  route = "regex::/v1/(?<model>chat)/completions",
                  capture_model = true },
            ]
            "#,
        );
        let err = Config::from_file(tmp.path()).unwrap_err();
        assert!(matches!(err, ConfigError::SpecialRoutes(..)));
        let msg = err.to_string();
        assert!(
            msg.contains("capture_model") && msg.contains("OpenaiV1ChatCompletions"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn test_capture_model_validates_named_group_exists() {
        // Regex has a named group called `not_model` but `capture_model = true`
        // requires a capture group literally named `model`.
        let tmp = write_temp_config(
            r#"
            [providers.aws_bedrock]
            special_routes = [
                { type = "aws_bedrock_converse",
                  route = "regex::/model/(?<not_model>[^/]+)/converse$",
                  capture_model = true },
            ]
            "#,
        );
        let ConfigError::SpecialRoutes(_, msg) = Config::from_file(tmp.path()).unwrap_err() else {
            panic!("expected ConfigError::SpecialRoutes");
        };
        assert_eq!(
            msg,
            "special_route in provider 'aws_bedrock' sets `capture_model = true` \
             but the route regex `regex::/model/(?<not_model>[^/]+)/converse$` \
             does not define a named capture group `model`",
        );
    }

    #[test]
    fn test_region_capture_group_rejected_on_literal_route() {
        // A literal route cannot contain a named capture group.
        let tmp = write_temp_config(
            r#"
            [providers.aws_bedrock]
            special_routes = [
                { type = "aws_bedrock_converse",
                  route = "/model/foo/converse",
                  region_capture_group = "region" },
            ]
            "#,
        );
        let err = Config::from_file(tmp.path()).unwrap_err();
        assert!(matches!(err, ConfigError::SpecialRoutes(..)));
    }

    /// Pins the snake_case spelling of `SpecialRouteKind` to the same set of
    /// strings used by the `SpecialRoute` enum. If a new special-route variant
    /// is added, this test must be updated in both places.
    #[test]
    fn special_route_kind_strings() {
        let kinds = [
            (
                "anthropic_v1_messages",
                SpecialRouteKind::AnthropicV1Messages,
            ),
            ("aws_bedrock_converse", SpecialRouteKind::AwsBedrockConverse),
            (
                "aws_bedrock_converse_stream",
                SpecialRouteKind::AwsBedrockConverseStream,
            ),
            (
                "aws_bedrock_invoke_model",
                SpecialRouteKind::AwsBedrockInvokeModel,
            ),
            (
                "aws_bedrock_invoke_model_with_response_stream",
                SpecialRouteKind::AwsBedrockInvokeModelWithResponseStream,
            ),
            (
                "gcp_vertex_v1_models_generate_content",
                SpecialRouteKind::GcpVertexV1ModelsGenerateContent,
            ),
            (
                "gcp_vertex_v1_models_stream_generate_content",
                SpecialRouteKind::GcpVertexV1ModelsStreamGenerateContent,
            ),
            (
                "google_v1beta_models_generate_content",
                SpecialRouteKind::GoogleV1betaModelsGenerateContent,
            ),
            (
                "google_v1beta_models_stream_generate_content",
                SpecialRouteKind::GoogleV1betaModelsStreamGenerateContent,
            ),
            (
                "openai_v1_chat_completions",
                SpecialRouteKind::OpenaiV1ChatCompletions,
            ),
            ("openai_v1_embeddings", SpecialRouteKind::OpenaiV1Embeddings),
            ("openai_v1_responses", SpecialRouteKind::OpenaiV1Responses),
        ];
        #[derive(Deserialize)]
        struct KindWrapper {
            k: SpecialRouteKind,
        }
        for (s, expected) in kinds {
            let parsed: SpecialRouteKind = toml::from_str(&format!(r#"k = "{s}""#))
                .map(|w: KindWrapper| w.k)
                .expect("parse");
            assert_eq!(parsed, expected, "string {s}");
        }
    }
}
