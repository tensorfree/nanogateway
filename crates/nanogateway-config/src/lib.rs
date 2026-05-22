mod auth;
mod cache;
mod credential;
mod deep_merge;
pub mod env;
mod gateway;
mod literal_or_regex;
mod observability;
mod rate_limiting;
mod route;
mod routing;
mod user_identifier;

pub use auth::{AuthCacheConfig, AuthConfig};
pub use cache::{CacheBackendKind, CacheConfig};
pub use credential::{
    AwsCred, BearerCred, Credential, CredentialError, CredentialKind, CredentialResolution,
    CredentialSource, Credentials, DYNAMIC_HEADER_PREFIX, GcpCredential, HeaderCred,
    LiteralOrCredentialSource, NoneCred, ResolvedCredentialKind, credential_header,
};
pub use env::{EnvKey, EnvSource, StdEnvSource};
pub use gateway::{DEFAULT_GLOBAL_OUTBOUND_HTTP_TIMEOUT_MS, GatewayConfig};
pub use literal_or_regex::{LiteralOrRegex, is_allowed, is_route_allowed};
pub use observability::{
    DEFAULT_MAX_ATTRIBUTE_BYTES, ObservabilityConfig, ObservabilityError, OtlpConfig,
    OtlpTracesConfig, ResolvedOtlpTracesConfig,
};
pub use rate_limiting::{
    Bucket, BucketLeavesRef, BucketSet, BucketSpec, ExpandedBucket, Interval, LlmBuckets,
    LlmModelBuckets, LlmProviderBuckets, PerWorkspaceDefaults, RESERVED_SUB_KEYS,
    RateLimitingConfig, RateLimitingDefaults, RateLimitingRules, WorkspaceDefaults,
};
pub use route::Route;
pub use routing::{FallbackStrategy, RequestStrategy, RoutingEntry, Strategy};
pub use user_identifier::{RESERVED_SEPARATOR, UserIdentifier, UserIdentifierError};

use http::Method;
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

    /// `[cache]` section — inference response cache. Off by default;
    /// turning it on requires `NANOGATEWAY_VALKEY_URL` to be set at
    /// startup (the cache shares the rate-limiter's Valkey connection
    /// for MVP).
    #[serde(default)]
    pub cache: CacheConfig,

    /// `[gateway]` section — gateway-wide knobs, currently the two timeouts
    /// applied to outbound provider HTTP requests.
    #[serde(default)]
    pub gateway: GatewayConfig,

    /// `[routing]` section — named entries that resolve a client request to
    /// one or more upstream attempts via a (recursive) strategy tree. Optional
    /// and empty by default. See `routing` module for the data model and
    /// `Config::from_file` for validation.
    #[serde(default)]
    pub routing: HashMap<UserIdentifier, RoutingEntry>,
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
    pub credentials: Credentials,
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
    /// Optional default region for this provider. Used only as a fallback
    /// when neither the URL `region_capture_group` nor the inbound SigV4
    /// `Authorization` header yields a region. Only valid on providers whose
    /// special routes are all region-compatible (AWS Bedrock and GCP Vertex
    /// variants) — validated at startup. Must also satisfy `region_allowlist`/
    /// `region_denylist` if set. An explicit empty string is rejected at load
    /// time — omit the field instead.
    #[serde(default, deserialize_with = "deserialize_non_empty_optional_string")]
    pub default_region: Option<String>,
    /// Allowlist/denylist against the **upstream request path** the gateway
    /// will forward to this provider, *not* against the path the client
    /// originally hit. The same rule applies uniformly across dispatch
    /// surfaces:
    ///
    /// - `/v1/proxy/<provider>/...` — checked against the client path with
    ///   the `/v1/proxy/<provider>` prefix stripped (the proxy surface is
    ///   passthrough, so client path minus the provider prefix *is* the
    ///   upstream path).
    /// - `/v1/gateway/<schema>/...` body-based routes (OpenAI, Anthropic) —
    ///   checked against the *provider's configured* `special_route.route()`
    ///   literal. E.g. Google AI Studio's `openai_v1_chat_completions` is
    ///   configured at `/v1beta/openai/chat/completions`, so a gateway-
    ///   surface request hitting it must allow that path, *not*
    ///   `/v1/chat/completions` (which is the gateway URL the client used).
    /// - `/v1/gateway/<schema>/...` URL-based routes (Google, Vertex,
    ///   Bedrock) — checked against the gateway-prefix-stripped path with
    ///   the resolved model token spliced in (e.g.
    ///   `/v1beta/models/gemini-2.0-flash:generateContent`, not the
    ///   `provider::model`-form the client sent).
    ///
    /// The rule is enforced at the upstream-send choke point so every
    /// dispatch surface goes through the same check — operators only
    /// configure it once, and there's no surface that can bypass it.
    #[serde(default)]
    pub route_allowlist: Option<Vec<Route>>,
    /// See [`Self::route_allowlist`] for the semantics of the path that's
    /// checked. Denylist wins over allowlist.
    #[serde(default)]
    pub route_denylist: Option<Vec<Route>>,
    #[serde(default)]
    pub special_routes: Vec<SpecialRoute>,
    #[serde(default = "default_use_tls")]
    pub use_tls: bool,
    #[serde(default)]
    pub workspace_allowlist: Option<Vec<LiteralOrRegex>>,
    #[serde(default)]
    pub workspace_denylist: Option<Vec<LiteralOrRegex>>,
}

impl ProviderConfig {
    /// Resolves the [`UpstreamRouting`] for a request against this provider.
    /// Handles both the matched-special-route case (delegating to
    /// [`SpecialRoute::upstream_routing`]) and the no-matched-route case
    /// (bare provider hostname, with `region` falling back to the caller's
    /// `aws_region` and then the provider's `default_region`).
    ///
    /// The resolved region is then validated against the provider's
    /// `region_allowlist` / `region_denylist`; a denied region returns
    /// `Err(Denied::Region(region))`. Callers convert that into
    /// their crate-local error type (e.g.
    /// `nanogateway::error::NanogatewayError::RegionNotAllowed`). The
    /// `default_region` fallback in the no-matched-route case is what
    /// keeps the allowlist/denylist gate on a region-compatible provider
    /// (e.g. GCP Vertex with a `default_region` set) when a request hits
    /// an unrecognized path.
    pub fn upstream_routing(
        &self,
        matched_special_route_index: Option<usize>,
        path: &str,
        aws_region: Option<&str>,
        aws_service_subdomain: Option<&str>,
    ) -> Result<UpstreamRouting, Denied> {
        let routing = match matched_special_route_index {
            Some(idx) => self.special_routes[idx].upstream_routing(
                &self.hostname,
                path,
                self.default_region.as_deref(),
                aws_region,
                aws_service_subdomain,
            ),
            None => UpstreamRouting {
                hostname: self.hostname.clone(),
                region: aws_region
                    .map(str::to_owned)
                    .or_else(|| self.default_region.clone()),
            },
        };
        if let Some(region) = routing.region.as_deref() {
            self.check_region(region)?;
        }
        Ok(routing)
    }

    /// Returns `Err(Denied::Workspace)` if `workspace` is rejected by this
    /// provider's `workspace_allowlist` / `workspace_denylist`.
    pub fn check_workspace(&self, workspace: &str) -> Result<(), Denied> {
        if is_allowed(
            workspace,
            self.workspace_allowlist.as_deref(),
            self.workspace_denylist.as_deref(),
        ) {
            Ok(())
        } else {
            Err(Denied::Workspace(workspace.to_owned()))
        }
    }

    /// Returns `Err(Denied::Model)` if `model` is rejected by this provider's
    /// `model_allowlist` / `model_denylist`.
    pub fn check_model(&self, model: &str) -> Result<(), Denied> {
        if is_allowed(
            model,
            self.model_allowlist.as_deref(),
            self.model_denylist.as_deref(),
        ) {
            Ok(())
        } else {
            Err(Denied::Model(model.to_owned()))
        }
    }

    /// Returns `Err(Denied::Region)` if `region` is rejected by this provider's
    /// `region_allowlist` / `region_denylist`.
    pub fn check_region(&self, region: &str) -> Result<(), Denied> {
        if is_allowed(
            region,
            self.region_allowlist.as_deref(),
            self.region_denylist.as_deref(),
        ) {
            Ok(())
        } else {
            Err(Denied::Region(region.to_owned()))
        }
    }

    /// Returns `Err(Denied::Route)` if `(method, path)` is rejected by this
    /// provider's `route_allowlist` / `route_denylist`.
    pub fn check_route(&self, method: &Method, path: &str) -> Result<(), Denied> {
        if is_route_allowed(
            method,
            path,
            self.route_allowlist.as_deref(),
            self.route_denylist.as_deref(),
        ) {
            Ok(())
        } else {
            Err(Denied::Route {
                method: method.clone(),
                path: path.to_owned(),
            })
        }
    }
}

/// Result of dispatching a proxied request to a specific upstream: the
/// rewritten `hostname` to forward to, and the `region` resolved for the
/// request (used both for the hostname rewrite and for the inbound region
/// allowlist/denylist check). `region` is `None` when the matched route has
/// no region concept and no AWS region was resolved by the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamRouting {
    pub hostname: String,
    pub region: Option<String>,
}

/// Neutral "this dimension denied the request" reason produced by the
/// [`ProviderConfig`] `check_*` methods (and [`ProviderConfig::upstream_routing`]
/// for the region dimension). This crate can't name the gateway's error type,
/// so the binary maps each variant once via `From<Denied>` for its
/// crate-local error (each surfaces as a 403).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Denied {
    Workspace(String),
    Model(String),
    Region(String),
    Route { method: Method, path: String },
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

impl SpecialRouteKind {
    /// Snake_case spelling of this variant — matches the `type` field on
    /// `SpecialRoute` and the [`SpecialRoute`] tag string. Used as the default
    /// effective name for an unnamed route. Pinned by
    /// [`tests::special_route_kind_strings`].
    pub fn as_str(self) -> &'static str {
        match self {
            SpecialRouteKind::AnthropicV1Messages => "anthropic_v1_messages",
            SpecialRouteKind::AwsBedrockConverse => "aws_bedrock_converse",
            SpecialRouteKind::AwsBedrockConverseStream => "aws_bedrock_converse_stream",
            SpecialRouteKind::AwsBedrockInvokeModel => "aws_bedrock_invoke_model",
            SpecialRouteKind::AwsBedrockInvokeModelWithResponseStream => {
                "aws_bedrock_invoke_model_with_response_stream"
            }
            SpecialRouteKind::GcpVertexV1ModelsGenerateContent => {
                "gcp_vertex_v1_models_generate_content"
            }
            SpecialRouteKind::GcpVertexV1ModelsStreamGenerateContent => {
                "gcp_vertex_v1_models_stream_generate_content"
            }
            SpecialRouteKind::GoogleV1betaModelsGenerateContent => {
                "google_v1beta_models_generate_content"
            }
            SpecialRouteKind::GoogleV1betaModelsStreamGenerateContent => {
                "google_v1beta_models_stream_generate_content"
            }
            SpecialRouteKind::OpenaiV1ChatCompletions => "openai_v1_chat_completions",
            SpecialRouteKind::OpenaiV1Embeddings => "openai_v1_embeddings",
            SpecialRouteKind::OpenaiV1Responses => "openai_v1_responses",
        }
    }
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
        /// Optional disambiguating name within the parent provider's
        /// `special_routes`. Defaults to the `type` string when unset.
        /// Required when the provider has multiple `special_routes` of the
        /// same `type`: at most one such sibling may be unnamed.
        #[serde(default)]
        name: Option<String>,
        route: Route,
        #[serde(default)]
        credentials: Option<Credentials>,
        /// Optional name of a regex capture group in `route` whose value is the
        /// region for the request. For AWS Bedrock routes it is reconciled
        /// with the inbound SigV4 `Authorization` header region at request
        /// time; for GCP Vertex routes it is used to pick the regional
        /// hostname (`{region}-aiplatform.googleapis.com`, with `global`
        /// keeping the bare hostname). Only valid on region-compatible route
        /// variants (AWS Bedrock and GCP Vertex) — validated at startup
        /// against the route type, not the parent provider's credential.
        #[serde(default)]
        region_capture_group: Option<String>,
    },
    AwsBedrockInvokeModel {
        #[serde(default)]
        name: Option<String>,
        route: Route,
        #[serde(default)]
        credentials: Option<Credentials>,
        #[serde(default)]
        region_capture_group: Option<String>,
    },
    AwsBedrockConverse {
        #[serde(default)]
        name: Option<String>,
        route: Route,
        #[serde(default)]
        credentials: Option<Credentials>,
        #[serde(default)]
        region_capture_group: Option<String>,
    },
    AwsBedrockConverseStream {
        #[serde(default)]
        name: Option<String>,
        route: Route,
        #[serde(default)]
        credentials: Option<Credentials>,
        #[serde(default)]
        region_capture_group: Option<String>,
    },
    AwsBedrockInvokeModelWithResponseStream {
        #[serde(default)]
        name: Option<String>,
        route: Route,
        #[serde(default)]
        credentials: Option<Credentials>,
        #[serde(default)]
        region_capture_group: Option<String>,
    },
    GcpVertexV1ModelsGenerateContent {
        #[serde(default)]
        name: Option<String>,
        route: Route,
        #[serde(default)]
        credentials: Option<Credentials>,
        #[serde(default)]
        region_capture_group: Option<String>,
    },
    GcpVertexV1ModelsStreamGenerateContent {
        #[serde(default)]
        name: Option<String>,
        route: Route,
        #[serde(default)]
        credentials: Option<Credentials>,
        #[serde(default)]
        region_capture_group: Option<String>,
    },
    GoogleV1betaModelsGenerateContent {
        #[serde(default)]
        name: Option<String>,
        route: Route,
        #[serde(default)]
        credentials: Option<Credentials>,
        #[serde(default)]
        region_capture_group: Option<String>,
    },
    GoogleV1betaModelsStreamGenerateContent {
        #[serde(default)]
        name: Option<String>,
        route: Route,
        #[serde(default)]
        credentials: Option<Credentials>,
        #[serde(default)]
        region_capture_group: Option<String>,
    },
    OpenaiV1ChatCompletions {
        #[serde(default)]
        name: Option<String>,
        route: Route,
        #[serde(default)]
        credentials: Option<Credentials>,
        #[serde(default)]
        region_capture_group: Option<String>,
    },
    OpenaiV1Embeddings {
        #[serde(default)]
        name: Option<String>,
        route: Route,
        #[serde(default)]
        credentials: Option<Credentials>,
        #[serde(default)]
        region_capture_group: Option<String>,
    },
    OpenaiV1Responses {
        #[serde(default)]
        name: Option<String>,
        route: Route,
        #[serde(default)]
        credentials: Option<Credentials>,
        #[serde(default)]
        region_capture_group: Option<String>,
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
    pub fn route(&self) -> &Route {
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

    /// Returns the credentials override for this special route, if configured.
    pub fn credentials(&self) -> Option<&Credentials> {
        match self {
            SpecialRoute::AnthropicV1Messages { credentials, .. }
            | SpecialRoute::AwsBedrockConverse { credentials, .. }
            | SpecialRoute::AwsBedrockConverseStream { credentials, .. }
            | SpecialRoute::AwsBedrockInvokeModel { credentials, .. }
            | SpecialRoute::AwsBedrockInvokeModelWithResponseStream { credentials, .. }
            | SpecialRoute::GcpVertexV1ModelsGenerateContent { credentials, .. }
            | SpecialRoute::GcpVertexV1ModelsStreamGenerateContent { credentials, .. }
            | SpecialRoute::GoogleV1betaModelsGenerateContent { credentials, .. }
            | SpecialRoute::GoogleV1betaModelsStreamGenerateContent { credentials, .. }
            | SpecialRoute::OpenaiV1ChatCompletions { credentials, .. }
            | SpecialRoute::OpenaiV1Embeddings { credentials, .. }
            | SpecialRoute::OpenaiV1Responses { credentials, .. } => credentials.as_ref(),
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

    /// Tries to extract the model from the URL path using the named `model`
    /// capture group in the route's regex. Returns `Some(model)` if extracted,
    /// `None` if this route doesn't use URL extraction or the capture
    /// failed. Whether a route uses URL extraction is data-driven for the
    /// hybrid `anthropic_v1_messages` route (URL when its regex declares a
    /// `(?<model>...)` capture, body-based otherwise — the literal
    /// `/v1/messages` is body-based and needs no `model` group) and fixed
    /// for the URL-based route types (AWS Bedrock, GCP Vertex, Google
    /// v1beta). Routes that *do* extract from the URL are required to
    /// declare the named `model` group — config load rejects regex routes
    /// on body-based dispatch and validates the named capture exists.
    pub fn check_model_in_url<'a>(&self, path: &'a str) -> Option<&'a str> {
        match self {
            // URL-based model extraction (model is in the path).
            SpecialRoute::AwsBedrockConverse { route, .. }
            | SpecialRoute::AwsBedrockConverseStream { route, .. }
            | SpecialRoute::AwsBedrockInvokeModel { route, .. }
            | SpecialRoute::AwsBedrockInvokeModelWithResponseStream { route, .. }
            | SpecialRoute::GcpVertexV1ModelsGenerateContent { route, .. }
            | SpecialRoute::GcpVertexV1ModelsStreamGenerateContent { route, .. }
            | SpecialRoute::GoogleV1betaModelsGenerateContent { route, .. }
            | SpecialRoute::GoogleV1betaModelsStreamGenerateContent { route, .. } => {
                route.capture_named(path, "model")
            }
            // Anthropic Messages is hybrid: direct Anthropic carries the
            // model in the body (literal `/v1/messages` route, no `model`
            // capture), while Anthropic-on-Vertex via `:rawPredict` puts
            // the model in the URL (regex route with a `(?<model>...)`
            // capture). Extract from the URL only when the route declares
            // the capture; otherwise fall through to body extraction.
            SpecialRoute::AnthropicV1Messages { route, .. } => route.capture_named(path, "model"),
            // Body-based model extraction — no URL extraction. This
            // covers Azure OpenAI as well: the deployment name in the
            // path is an operator-defined alias, and the canonical OTel
            // model value comes from the `"model"` field in the body.
            SpecialRoute::OpenaiV1ChatCompletions { .. }
            | SpecialRoute::OpenaiV1Embeddings { .. }
            | SpecialRoute::OpenaiV1Responses { .. } => None,
        }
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

            // Anthropic Messages extracts from the URL only when the route
            // declares a `model` capture (Anthropic-on-Vertex `:rawPredict`);
            // direct Anthropic's literal `/v1/messages` route has no such
            // capture and stays body-based.
            SpecialRoute::AnthropicV1Messages { route, .. } => route.has_capture_name("model"),

            SpecialRoute::OpenaiV1ChatCompletions { .. }
            | SpecialRoute::OpenaiV1Embeddings { .. }
            | SpecialRoute::OpenaiV1Responses { .. } => false,
        }
    }

    /// Returns `true` if this route type has the concept of a region (and is
    /// thus compatible with a provider-level `region_allowlist`/
    /// `region_denylist`/`default_region`). AWS Bedrock and GCP Vertex routes
    /// qualify: AWS uses the region to rewrite the upstream hostname and sign
    /// the SigV4 request; GCP Vertex uses the region to pick the regional
    /// `{region}-aiplatform.googleapis.com` endpoint (with `global` as a
    /// special case that keeps the bare hostname).
    pub fn is_region_compatible(&self) -> bool {
        match self {
            // `AnthropicV1Messages` is hybrid: it's region-compatible only
            // when it declares a `region_capture_group` (URL/Vertex mode,
            // which extracts the region for the
            // `{region}-aiplatform.googleapis.com` rewrite). Its
            // `upstream_routing` arm derives the region *solely* from that
            // capture with no `default_region` fallback, so a route without
            // one — the literal direct-Anthropic `/v1/messages` route, or a
            // regex route that only captures `model` — can never yield a
            // region. Keeping those region-incompatible preserves the
            // config-load guarantee that a `region_allowlist` /
            // `default_region` is rejected rather than silently unenforced.
            SpecialRoute::AnthropicV1Messages { .. } => self.region_capture_group().is_some(),

            SpecialRoute::AwsBedrockConverse { .. }
            | SpecialRoute::AwsBedrockConverseStream { .. }
            | SpecialRoute::AwsBedrockInvokeModel { .. }
            | SpecialRoute::AwsBedrockInvokeModelWithResponseStream { .. }
            | SpecialRoute::GcpVertexV1ModelsGenerateContent { .. }
            | SpecialRoute::GcpVertexV1ModelsStreamGenerateContent { .. } => true,

            SpecialRoute::GoogleV1betaModelsGenerateContent { .. }
            | SpecialRoute::GoogleV1betaModelsStreamGenerateContent { .. }
            | SpecialRoute::OpenaiV1ChatCompletions { .. }
            | SpecialRoute::OpenaiV1Embeddings { .. }
            | SpecialRoute::OpenaiV1Responses { .. } => false,
        }
    }

    /// Resolves the upstream routing — the hostname to forward to plus the
    /// per-request `region` (if any) — for a request matched to this route.
    /// The returned `region` is the value used to drive hostname rewriting,
    /// and is also what the inbound region allowlist/denylist check should
    /// gate on.
    ///
    /// Inputs:
    /// - `base_hostname`: the provider's base hostname (e.g. `amazonaws.com`,
    ///   `aiplatform.googleapis.com`).
    /// - `path`: the request path with the `/v1/proxy/{provider}` prefix
    ///   stripped — used to extract a route's `region_capture_group` match.
    /// - `default_region`: the provider's configured fallback region.
    /// - `aws_region`: the AWS region already reconciled with the inbound
    ///   SigV4 `Authorization` header by the caller (that step lives in the
    ///   proxy handler because it needs the request headers). Passed through
    ///   as the `region` on the returned [`UpstreamRouting`] for AWS Bedrock
    ///   variants.
    /// - `aws_service_subdomain`: the AWS credential's service subdomain,
    ///   used only by AWS Bedrock variants to build the
    ///   `{subdomain}.{region}.{base}` chain.
    ///
    /// AWS Bedrock variants prefix the base with `{service_subdomain}.
    /// {region}.` (e.g. `bedrock-runtime.us-east-1.amazonaws.com`); both
    /// `aws_region` and `aws_service_subdomain` must be `Some`, otherwise
    /// the bare base hostname is returned. GCP Vertex variants prefix with
    /// `{region}-` (e.g. `us-central1-aiplatform.googleapis.com`) using a
    /// region extracted from `path` via this route's `region_capture_group`,
    /// falling back to `default_region`; the `global` location is a special
    /// case that Vertex serves from the unprefixed hostname. All other
    /// route variants return the base hostname unchanged.
    pub fn upstream_routing(
        &self,
        base_hostname: &str,
        path: &str,
        default_region: Option<&str>,
        aws_region: Option<&str>,
        aws_service_subdomain: Option<&str>,
    ) -> UpstreamRouting {
        match self {
            SpecialRoute::AwsBedrockConverse { .. }
            | SpecialRoute::AwsBedrockConverseStream { .. }
            | SpecialRoute::AwsBedrockInvokeModel { .. }
            | SpecialRoute::AwsBedrockInvokeModelWithResponseStream { .. } => {
                let hostname = match (aws_service_subdomain, aws_region) {
                    (Some(sub), Some(r)) => format!("{sub}.{r}.{base_hostname}"),
                    _ => base_hostname.to_owned(),
                };
                UpstreamRouting {
                    hostname,
                    region: aws_region.map(str::to_owned),
                }
            }
            SpecialRoute::GcpVertexV1ModelsGenerateContent { .. }
            | SpecialRoute::GcpVertexV1ModelsStreamGenerateContent { .. } => {
                let region = self
                    .region_capture_group()
                    .and_then(|name| self.route().capture_named(path, name))
                    .or(default_region);
                let hostname = match region {
                    Some(r) if r != "global" => format!("{r}-{base_hostname}"),
                    _ => base_hostname.to_owned(),
                };
                UpstreamRouting {
                    hostname,
                    region: region.map(str::to_owned),
                }
            }
            // Anthropic-on-Vertex `:rawPredict` captures the region from
            // the URL and rewrites to `{region}-aiplatform.googleapis.com`.
            // Direct Anthropic declares no `region_capture_group`, so the
            // region is `None` and the bare `api.anthropic.com` hostname
            // is kept. Unlike the GCP-Vertex branch there's no
            // `default_region` fallback — a matched Vertex rawPredict URL
            // always carries `/locations/<region>/`, and direct Anthropic
            // must never be region-rewritten even if a `default_region` is
            // configured on the provider.
            SpecialRoute::AnthropicV1Messages { .. } => {
                let region = self
                    .region_capture_group()
                    .and_then(|name| self.route().capture_named(path, name));
                let hostname = match region {
                    Some(r) if r != "global" => format!("{r}-{base_hostname}"),
                    _ => base_hostname.to_owned(),
                };
                UpstreamRouting {
                    hostname,
                    region: region.map(str::to_owned),
                }
            }
            SpecialRoute::GoogleV1betaModelsGenerateContent { .. }
            | SpecialRoute::GoogleV1betaModelsStreamGenerateContent { .. }
            | SpecialRoute::OpenaiV1ChatCompletions { .. }
            | SpecialRoute::OpenaiV1Embeddings { .. }
            | SpecialRoute::OpenaiV1Responses { .. } => UpstreamRouting {
                hostname: base_hostname.to_owned(),
                region: aws_region.map(str::to_owned),
            },
        }
    }

    /// Explicit `name` configured on this special route, if any.
    pub fn name(&self) -> Option<&str> {
        match self {
            SpecialRoute::AnthropicV1Messages { name, .. }
            | SpecialRoute::AwsBedrockConverse { name, .. }
            | SpecialRoute::AwsBedrockConverseStream { name, .. }
            | SpecialRoute::AwsBedrockInvokeModel { name, .. }
            | SpecialRoute::AwsBedrockInvokeModelWithResponseStream { name, .. }
            | SpecialRoute::GcpVertexV1ModelsGenerateContent { name, .. }
            | SpecialRoute::GcpVertexV1ModelsStreamGenerateContent { name, .. }
            | SpecialRoute::GoogleV1betaModelsGenerateContent { name, .. }
            | SpecialRoute::GoogleV1betaModelsStreamGenerateContent { name, .. }
            | SpecialRoute::OpenaiV1ChatCompletions { name, .. }
            | SpecialRoute::OpenaiV1Embeddings { name, .. }
            | SpecialRoute::OpenaiV1Responses { name, .. } => name.as_deref(),
        }
    }

    /// Effective name used to identify this route within its provider's
    /// `special_routes`: the explicit `name` if set, otherwise the snake_case
    /// `type` string. Uniqueness of this value across a provider's routes is
    /// enforced at config load.
    pub fn effective_name(&self) -> &str {
        self.name().unwrap_or_else(|| self.kind().as_str())
    }

    /// Returns `true` if this route type extracts the model from the JSON request body.
    pub fn must_check_model_in_body(&self) -> bool {
        match self {
            // Inverse of `must_check_model_in_url` for Anthropic Messages:
            // body-based unless the route declares a `model` capture
            // (Anthropic-on-Vertex `:rawPredict`). This also gates the
            // config-load check that body-based routes must use a literal
            // `route`, so the Vertex regex route is correctly allowed.
            SpecialRoute::AnthropicV1Messages { route, .. } => !route.has_capture_name("model"),

            SpecialRoute::OpenaiV1ChatCompletions { .. }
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
        routing::validate_routing(&config.gateway, &config.providers, &config.routing)
            .map_err(|e| ConfigError::Routing(path.to_path_buf(), e))?;

        // Providers with region_allowlist/denylist or a `default_region` may
        // only configure region-compatible special routes (AWS Bedrock
        // variants). A non-AWS special route on such a provider would silently
        // bypass the region check, so reject the config at load time. The
        // `default_region`, if set, must also satisfy any allow/denylist.
        for (name, provider) in &config.providers {
            let has_region_list =
                provider.region_allowlist.is_some() || provider.region_denylist.is_some();
            let has_default_region = provider.default_region.is_some();
            if !has_region_list && !has_default_region {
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
            if let Some(region) = provider.default_region.as_deref()
                && !is_allowed(
                    region,
                    provider.region_allowlist.as_deref(),
                    provider.region_denylist.as_deref(),
                )
            {
                return Err(ConfigError::ProviderDefaultRegionRejected {
                    path: path.to_path_buf(),
                    provider: name.to_string(),
                    region: region.to_owned(),
                });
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
/// Checks:
/// - Explicit `name`s must be non-empty.
/// - Effective names (`name` if set, else the `type` string) must be unique
///   within a provider. Equivalently, at most one unnamed route per
///   `(provider, type)`; any siblings of the same `type` must carry explicit
///   names that don't collide.
/// - `region_capture_group`:
///   - The route must be region-compatible (AWS Bedrock or GCP Vertex —
///     the only variants that translate a per-request region into upstream
///     URL/signing behavior). Checked on the route type rather than the
///     parent provider's credential so a non-regional fallback route on an
///     AWS/GCP-credentialed provider is still rejected.
///   - The named capture group must exist in the route's regex.
fn validate_special_routes(config: &Config) -> Result<(), String> {
    for (provider_name, provider) in &config.providers {
        let mut seen_names: HashMap<&str, SpecialRouteKind> = HashMap::new();
        for special_route in &provider.special_routes {
            if let Some(name) = special_route.name()
                && name.is_empty()
            {
                return Err(format!(
                    "special_route in provider '{provider_name}' has an empty `name`; \
                     omit the field to leave it unset"
                ));
            }
            let effective = special_route.effective_name();
            if let Some(prev_kind) = seen_names.insert(effective, special_route.kind()) {
                let this_kind = special_route.kind().as_str();
                let prev_kind_str = prev_kind.as_str();
                let detail = if prev_kind == special_route.kind() {
                    format!(
                        "two `special_routes` of type `{this_kind}` resolve to the same name \
                         `{effective}` — at most one route of a given `type` may be unnamed, \
                         and named siblings must use distinct `name`s"
                    )
                } else {
                    format!(
                        "two `special_routes` of types `{prev_kind_str}` and `{this_kind}` \
                         resolve to the same name `{effective}` — pick a distinct `name` to \
                         disambiguate"
                    )
                };
                return Err(format!(
                    "provider '{provider_name}' has duplicate special_route name: {detail}"
                ));
            }

            if let Some(name) = special_route.region_capture_group() {
                if !special_route.is_region_compatible() {
                    let kind = special_route.kind().as_str();
                    return Err(format!(
                        "special_route of type `{kind}` in provider '{provider_name}' is not \
                         region-capable (only AWS Bedrock and GCP Vertex routes support \
                         `region_capture_group`), but it declares `region_capture_group = \"{name}\"`"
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

            // Body-based schemas (OpenAI/Anthropic chat completions, embeddings,
            // responses, messages) carry the model in the JSON body, not the
            // URL. The dispatched upstream path is the provider's configured
            // `route` taken verbatim — there's no captured URL slice to splice
            // a model into, and a regex pattern doesn't yield a concrete path
            // to send to. Reject regex routes here so the misconfiguration
            // surfaces at load time rather than silently misrouting (see
            // `dispatch_direct` in the gateway crate, which would otherwise
            // fall back to stripping the inbound gateway prefix and forwarding
            // the canonical path — ignoring the configured regex entirely).
            if special_route.must_check_model_in_body()
                && matches!(special_route.route().path(), LiteralOrRegex::Regex(_))
            {
                return Err(format!(
                    "special_route of type `{kind}` in provider '{provider_name}' uses a \
                     regex route `{route}`, but body-based routes (model lives in the JSON \
                     body, not the URL) must use a literal `route` — there is no captured \
                     URL slice to substitute the model into, and a regex doesn't name a \
                     concrete upstream path",
                    kind = special_route.kind().as_str(),
                    route = special_route.route(),
                ));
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
    #[error("invalid `[routing]` in config file {0}: {1}")]
    Routing(std::path::PathBuf, String),
    #[error(
        "provider `{provider}` in {path} sets `region_allowlist`/`region_denylist`/`default_region` but has a special route of type `{route_kind:?}` which does not support region checks"
    )]
    ProviderRegionIncompatibleRoute {
        path: std::path::PathBuf,
        provider: String,
        route_kind: SpecialRouteKind,
    },
    #[error(
        "provider `{provider}` in {path} sets `default_region = \"{region}\"` which is rejected by the provider's `region_allowlist`/`region_denylist`"
    )]
    ProviderDefaultRegionRejected {
        path: std::path::PathBuf,
        provider: String,
        region: String,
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

        // Total provider count: builtin (openai + openrouter + anthropic + baseten + google_ai_studio + aws_bedrock + gcp_vertex + fireworks + mistral + together + xai) + custom
        assert_eq!(config.providers.len(), 12);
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

    // --- check_* (deny-wins) ---

    #[test]
    fn check_no_lists_allows_all() {
        let cfg = Config::default();
        let provider = &cfg.providers["openai"];
        assert_eq!(provider.check_workspace("anyone"), Ok(()));
        assert_eq!(provider.check_model("any-model"), Ok(()));
        assert_eq!(provider.check_region("any-region"), Ok(()));
        assert_eq!(provider.check_route(&Method::POST, "/v1/anything"), Ok(()));
    }

    #[test]
    fn check_workspace_denylist_overrides_allowlist() {
        let tmp = write_temp_config(
            r#"
            [providers.openai]
            workspace_allowlist = ["regex::.*"]
            workspace_denylist = ["blocked"]
            "#,
        );
        let cfg = Config::from_file(tmp.path()).expect("parse config").config;
        let provider = &cfg.providers["openai"];
        assert_eq!(provider.check_workspace("allowed"), Ok(()));
        assert_eq!(
            provider.check_workspace("blocked"),
            Err(Denied::Workspace("blocked".into()))
        );
    }

    #[test]
    fn check_model_denylist_overrides_allowlist() {
        let tmp = write_temp_config(
            r#"
            [providers.openai]
            model_allowlist = ["regex::^gpt-.*"]
            model_denylist = ["gpt-5-preview"]
            "#,
        );
        let cfg = Config::from_file(tmp.path()).expect("parse config").config;
        let provider = &cfg.providers["openai"];
        assert_eq!(provider.check_model("gpt-4o"), Ok(()));
        assert_eq!(
            provider.check_model("gpt-5-preview"),
            Err(Denied::Model("gpt-5-preview".into()))
        );
        assert_eq!(
            provider.check_model("claude-3"),
            Err(Denied::Model("claude-3".into()))
        );
    }

    #[test]
    fn check_region_denylist_overrides_allowlist() {
        let tmp = write_temp_config(
            r#"
            [providers.aws_bedrock]
            region_allowlist = ["regex::^us-.*"]
            region_denylist = ["us-west-1"]
            "#,
        );
        let cfg = Config::from_file(tmp.path()).expect("parse config").config;
        let provider = &cfg.providers["aws_bedrock"];
        assert_eq!(provider.check_region("us-east-1"), Ok(()));
        assert_eq!(
            provider.check_region("us-west-1"),
            Err(Denied::Region("us-west-1".into()))
        );
        assert_eq!(
            provider.check_region("eu-west-1"),
            Err(Denied::Region("eu-west-1".into()))
        );
    }

    #[test]
    fn check_route_denylist_overrides_allowlist() {
        let tmp = write_temp_config(
            r#"
            [providers.openai]
            route_allowlist = ["regex::.*"]
            route_denylist = [{ method = "POST", path = "/v1/admin" }]
            "#,
        );
        let cfg = Config::from_file(tmp.path()).expect("parse config").config;
        let provider = &cfg.providers["openai"];
        assert_eq!(
            provider.check_route(&Method::POST, "/v1/chat/completions"),
            Ok(())
        );
        // GET is still allowed via the wildcard allowlist; only POST is denied.
        assert_eq!(provider.check_route(&Method::GET, "/v1/admin"), Ok(()));
        assert_eq!(
            provider.check_route(&Method::POST, "/v1/admin"),
            Err(Denied::Route {
                method: Method::POST,
                path: "/v1/admin".into(),
            })
        );
    }

    #[test]
    fn test_config_from_file_good_with_credentials() {
        let tmp = write_temp_config(
            r#"
            [providers.openai]
            credentials = [{ type = "bearer", source = "env::MY_API_KEY" }]
            special_routes = [
              { type = "openai_v1_responses", route = "/v1/responses", credentials = [{ type = "none" }] },
              { type = "openai_v1_chat_completions", route = "/v1/chat/completions" },
            ]

            [providers.nocred]
            hostname = "api.example.com"
            credentials = [{ type = "none" }]

            [providers.custom_header]
            hostname = "api.example.com"
            credentials = [
                { type = "header", source = "env::CUSTOM_KEY", header = "X-Custom-Key" },
                { type = "bearer", source = "env::CUSTOM_BEARER" },
            ]
            "#,
        );

        let config = Config::from_file(tmp.path()).expect("parse config").config;

        // OpenAI: a single bearer credential
        let openai = &config.providers["openai"];
        match openai.credentials.0.as_slice() {
            [c] => match &c.kind {
                CredentialKind::Bearer(b) => {
                    assert_eq!(b.source, CredentialSource::Env("MY_API_KEY".into()));
                }
                other => panic!("expected Bearer, got {other:?}"),
            },
            other => panic!("expected exactly one credential, got {other:?}"),
        }
        // First special route overrides with a single `none`; second inherits.
        let route0 = openai.special_routes[0]
            .credentials()
            .expect("route 0 has a credentials override");
        assert!(matches!(route0.0.as_slice(), [c] if matches!(c.kind, CredentialKind::None(_))));
        assert!(openai.special_routes[1].credentials().is_none());

        // nocred: explicit single none
        assert!(matches!(
            config.providers["nocred"].credentials.0.as_slice(),
            [c] if matches!(c.kind, CredentialKind::None(_))
        ));

        // custom_header: two stacked header-injecting credentials, both applied
        let custom = &config.providers["custom_header"].credentials.0;
        assert_eq!(custom.len(), 2);
        match &custom[0].kind {
            CredentialKind::Header(h) => {
                assert_eq!(h.source, CredentialSource::Env("CUSTOM_KEY".into()));
                assert_eq!(h.header, "X-Custom-Key");
            }
            other => panic!("expected Header, got {other:?}"),
        }
        assert!(matches!(custom[1].kind, CredentialKind::Bearer(_)));

        // Default config: OpenAI has a single bearer credential from defaults.toml
        let default_config = Config::default();
        assert!(matches!(
            default_config.providers["openai"].credentials.0.as_slice(),
            [c] if matches!(c.kind, CredentialKind::Bearer(_))
        ));

        // Default config: Anthropic has a header credential from defaults.toml
        match &default_config.providers["anthropic"].credentials.0[0].kind {
            CredentialKind::Header(h) => {
                assert_eq!(h.source, CredentialSource::Env("ANTHROPIC_API_KEY".into()));
                assert_eq!(h.header, "X-API-Key");
            }
            other => panic!("expected Header for anthropic, got {other:?}"),
        }

        // Default config: Google AI Studio uses header auth by default, but the
        // OpenAI-compatible route overrides to Bearer auth.
        let google = &default_config.providers["google_ai_studio"];
        match &google.credentials.0[0].kind {
            CredentialKind::Header(h) => {
                assert_eq!(h.source, CredentialSource::Env("GEMINI_API_KEY".into()));
                assert_eq!(h.header, "x-goog-api-key");
            }
            other => panic!("expected Header for google_ai_studio, got {other:?}"),
        }
        let openai_compat_route = google
            .special_routes
            .iter()
            .find(|route| {
                route
                    .route()
                    .path()
                    .matches("/v1beta/openai/chat/completions")
            })
            .expect("google openai-compatible route should exist");
        match openai_compat_route.credentials().map(|c| &c.0[0].kind) {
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
        // explicitly declares a non-region-compatible special route.
        // (`anthropic_v1_messages` is region-compatible — it backs the
        // Anthropic-on-Vertex rawPredict surface — so use
        // `openai_v1_chat_completions`, which never carries a region.)
        let tmp = write_temp_config(
            r#"
            [providers.custom]
            hostname = "api.example.com"
            region_denylist = ["us-west-1"]
            special_routes = [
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
    fn test_region_list_rejected_on_direct_anthropic_literal_route() {
        // `anthropic_v1_messages` is region-compatible only as a *regex*
        // (URL/Vertex) route. A direct Anthropic provider with the literal
        // `/v1/messages` route must still be rejected when it declares a
        // region list — region resolves to `None` there, so the policy
        // would silently never enforce.
        let tmp = write_temp_config(
            r#"
            [providers.custom]
            hostname = "api.anthropic.com"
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
            "expected ProviderRegionIncompatibleRoute for the literal anthropic_v1_messages route, got: {err}"
        );
    }

    #[test]
    fn test_region_list_allowed_on_vertex_anthropic_regex_route() {
        // The Vertex Anthropic rawPredict route is a regex with a region
        // capture, so it *is* region-compatible — a provider carrying it
        // alongside a region list must load cleanly.
        let tmp = write_temp_config(
            r#"
            [providers.custom]
            hostname = "aiplatform.googleapis.com"
            region_allowlist = ["us-east5"]
            special_routes = [
              { type = "anthropic_v1_messages", route = "regex::/locations/(?<region>[^/]+)/publishers/anthropic/models/(?<model>[^/:]+):(?:rawPredict|streamRawPredict)", region_capture_group = "region" },
            ]
            "#,
        );
        Config::from_file(tmp.path())
            .expect("vertex anthropic regex route with a region list should load");
    }

    #[test]
    fn test_region_list_rejected_on_anthropic_regex_route_without_region_capture() {
        // A regex `anthropic_v1_messages` route that captures only `model`
        // (no `region_capture_group`) can never yield a region — the
        // `upstream_routing` arm reads the region solely from the capture
        // and has no `default_region` fallback. Being regex-shaped is not
        // enough; without a region capture a region list would be silently
        // unenforced, so the config must be rejected at load.
        let tmp = write_temp_config(
            r#"
            [providers.custom]
            hostname = "aiplatform.googleapis.com"
            region_allowlist = ["us-east5"]
            special_routes = [
              { type = "anthropic_v1_messages", route = "regex::/publishers/anthropic/models/(?<model>[^/:]+):(?:rawPredict|streamRawPredict)" },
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
            "expected ProviderRegionIncompatibleRoute for the region-capture-less regex anthropic_v1_messages route, got: {err}"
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
            credentials = [{ type = "aws", service_name = "bedrock", service_subdomain = "bedrock-runtime" }]
            special_routes = [
              { type = "aws_bedrock_converse", route = "regex::/model/(?<model>[^/]+)/converse$" },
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
    fn test_config_from_file_route_allowlist_mixed_string_and_object_forms() {
        // The new `Route` type accepts both bare strings (current behavior)
        // and `{ method = "...", path = "..." }` tables in the same list.
        let tmp = write_temp_config(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:9999"
            use_tls = false
            route_allowlist = [
                "/health",
                { method = "POST", path = "/v1/messages" },
                { path = "/echo" },
            ]
            "#,
        );
        let config = Config::from_file(tmp.path()).expect("parse config").config;
        let mock = &config.providers["mock"];
        let list = mock.route_allowlist.as_ref().expect("route_allowlist set");
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].method, None);
        assert_eq!(list[0].path, LiteralOrRegex::Literal("/health".into()));
        assert_eq!(list[1].method, Some(http::Method::POST));
        assert_eq!(list[1].path, LiteralOrRegex::Literal("/v1/messages".into()));
        assert_eq!(list[2].method, None);
        assert_eq!(list[2].path, LiteralOrRegex::Literal("/echo".into()));
    }

    #[test]
    fn test_config_from_file_special_route_with_method_object_form() {
        // `special_routes[*].route` accepts the object form too. Confirm the
        // method round-trips into `SpecialRoute.route()` for runtime dispatch.
        let tmp = write_temp_config(
            r#"
            [providers.openai]
            special_routes = [
                { type = "openai_v1_chat_completions", route = { method = "POST", path = "/v1/chat/completions" } },
            ]
            "#,
        );
        let config = Config::from_file(tmp.path()).expect("parse config").config;
        let openai = &config.providers["openai"];
        let chat = openai
            .special_routes
            .iter()
            .find(|sr| matches!(sr, SpecialRoute::OpenaiV1ChatCompletions { .. }))
            .expect("chat completions route");
        assert_eq!(chat.route().method, Some(http::Method::POST));
        assert_eq!(
            chat.route().path,
            LiteralOrRegex::Literal("/v1/chat/completions".into())
        );
    }

    #[test]
    fn test_config_from_file_bad_invalid_method_in_route() {
        // Methods are validated at config-load time. A non-token method is
        // rejected.
        let tmp = write_temp_config(
            r#"
            [providers.mock]
            hostname = "127.0.0.1:9999"
            use_tls = false
            route_allowlist = [{ method = "INVA LID", path = "/x" }]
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
        let route = Route::path_only(LiteralOrRegex::Literal(
            "/v1beta/models/gemini-2.0-flash:generateContent".into(),
        ));
        let google = SpecialRoute::GoogleV1betaModelsGenerateContent {
            name: None,
            route: route.clone(),
            credentials: None,
            region_capture_group: None,
        };
        let google_stream = SpecialRoute::GoogleV1betaModelsStreamGenerateContent {
            name: None,
            route,
            credentials: None,
            region_capture_group: None,
        };
        let openai = SpecialRoute::OpenaiV1ChatCompletions {
            name: None,
            route: Route::path_only(LiteralOrRegex::Literal("/v1/chat/completions".into())),
            credentials: None,
            region_capture_group: None,
        };
        let anthropic = SpecialRoute::AnthropicV1Messages {
            name: None,
            route: Route::path_only(LiteralOrRegex::Literal("/v1/messages".into())),
            credentials: None,
            region_capture_group: None,
        };
        // Anthropic-on-Vertex: regex route with a `model` capture flips the
        // hybrid `anthropic_v1_messages` route to URL-based extraction.
        let anthropic_vertex = SpecialRoute::AnthropicV1Messages {
            name: None,
            route: Route::path_only(
                LiteralOrRegex::regex(
                    "/locations/(?<region>[^/]+)/publishers/anthropic/models/(?<model>[^/:]+):(?:rawPredict|streamRawPredict)",
                )
                .expect("valid regex"),
            ),
            credentials: None,
            region_capture_group: Some("region".to_owned()),
        };

        assert!(google.must_check_model_in_url());
        assert!(google_stream.must_check_model_in_url());
        assert!(!openai.must_check_model_in_url());
        assert!(!anthropic.must_check_model_in_url());
        assert!(anthropic_vertex.must_check_model_in_url());
        // Inverse must hold: body-check is the negation of url-check.
        assert!(anthropic.must_check_model_in_body());
        assert!(!anthropic_vertex.must_check_model_in_body());
    }

    #[test]
    fn test_check_model_in_url_no_capture_group() {
        // Regex without a capture group — matches but cannot extract the model.
        let route = Route::path_only(
            LiteralOrRegex::parse("regex::/v1beta/models/[^/]+:generateContent").unwrap(),
        );
        let special = SpecialRoute::GoogleV1betaModelsGenerateContent {
            name: None,
            route,
            credentials: None,
            region_capture_group: None,
        };

        let path = "/v1beta/models/gemini-2.0-flash:generateContent";
        assert!(special.must_check_model_in_url());
        assert!(special.route().path().matches(path));
        // capture returns None because there is no capture group
        assert!(special.check_model_in_url(path).is_none());
    }

    #[test]
    fn test_check_model_in_url_with_capture_group() {
        let route = Route::path_only(
            LiteralOrRegex::parse("regex::/v1beta/models/(?<model>[^/:]+):generateContent")
                .unwrap(),
        );
        let special = SpecialRoute::GoogleV1betaModelsGenerateContent {
            name: None,
            route,
            credentials: None,
            region_capture_group: None,
        };

        let path = "/v1beta/models/gemini-2.0-flash:generateContent";
        assert!(special.must_check_model_in_url());
        assert_eq!(special.check_model_in_url(path), Some("gemini-2.0-flash"));
    }

    #[test]
    fn test_gcp_vertex_special_routes_capture_model() {
        let route = Route::path_only(
            LiteralOrRegex::parse(
                "regex::/publishers/[^/]+/models/(?<model>[^/:]+):generateContent",
            )
            .unwrap(),
        );
        let special = SpecialRoute::GcpVertexV1ModelsGenerateContent {
            name: None,
            route,
            credentials: None,
            region_capture_group: None,
        };

        // Google publisher (Gemini)
        let path = "/v1/projects/my-proj/locations/global/publishers/google/models/gemini-3-flash-preview:generateContent";
        assert!(special.must_check_model_in_url());
        assert!(!special.must_check_model_in_body());
        assert!(special.route().path().matches(path));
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
        let route = Route::path_only(
            LiteralOrRegex::parse(
                "regex::/publishers/[^/]+/models/(?<model>[^/:]+):streamGenerateContent",
            )
            .unwrap(),
        );
        let special = SpecialRoute::GcpVertexV1ModelsStreamGenerateContent {
            name: None,
            route,
            credentials: None,
            region_capture_group: None,
        };
        let non_stream = "/v1/projects/p/locations/global/publishers/google/models/gemini-3-flash-preview:generateContent";
        assert!(
            !special.route().path().matches(non_stream),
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
                  region_capture_group = "region" },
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
    }

    #[test]
    fn test_region_capture_group_rejected_on_non_region_compatible_route() {
        // `openai_v1_chat_completions` is not in the AWS-Bedrock / GCP-Vertex
        // set, so it can't carry `region_capture_group` — regardless of
        // whether the parent provider's credential happens to be AWS or
        // GCP. The error message names the route type so operators can
        // grep for it.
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
            msg.contains("not region-capable")
                && msg.contains("openai")
                && msg.contains("openai_v1_chat_completions"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn test_region_capture_group_rejected_on_non_region_compatible_route_under_aws_credential() {
        // Behavior shift from the prior credential-keyed check: an
        // AWS-credentialed provider with a non-region-compatible route
        // (e.g. an OpenAI-compat fallback route) used to pass the check
        // purely on the strength of its credential. Now the check is on
        // the route type, so the OpenAI route trips even though the
        // credential is AWS.
        let tmp = write_temp_config(
            r#"
            [providers.custom]
            hostname = "amazonaws.com"
            credentials = [{ type = "aws", service_name = "bedrock", service_subdomain = "bedrock-runtime" }]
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
            msg.contains("not region-capable") && msg.contains("openai_v1_chat_completions"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn test_region_capture_group_accepted_on_gcp_vertex_provider() {
        // The builtin gcp_vertex provider declares `region_capture_group` on
        // both routes; loading defaults alone must succeed and expose the
        // capture name through the public accessor.
        let cfg = default_config();
        let provider = cfg
            .providers
            .get("gcp_vertex")
            .expect("gcp_vertex provider missing from defaults");
        for sr in &provider.special_routes {
            assert_eq!(sr.region_capture_group(), Some("region"));
        }
    }

    #[test]
    fn test_gcp_vertex_builtin_routes_capture_region_and_model() {
        let cfg = default_config();
        let provider = &cfg.providers["gcp_vertex"];
        let path = "/v1/projects/p/locations/us-central1/publishers/google/models/gemini-3:generateContent";
        let route = provider
            .special_routes
            .iter()
            .find(|sr| matches!(sr, SpecialRoute::GcpVertexV1ModelsGenerateContent { .. }))
            .expect("generate route present");
        assert_eq!(route.check_model_in_url(path), Some("gemini-3"));
        assert_eq!(
            route.route().capture_named(path, "region"),
            Some("us-central1")
        );
    }

    #[test]
    fn test_upstream_routing_aws_bedrock_routes() {
        // All four AWS Bedrock variants share the `{subdomain}.{region}.{base}`
        // construction. Pick each variant via the builtin `aws_bedrock`
        // provider so we exercise the live route values, not synthetic ones.
        let cfg = default_config();
        let routes = &cfg.providers["aws_bedrock"].special_routes;
        for sr in routes {
            assert!(
                matches!(
                    sr,
                    SpecialRoute::AwsBedrockConverse { .. }
                        | SpecialRoute::AwsBedrockConverseStream { .. }
                        | SpecialRoute::AwsBedrockInvokeModel { .. }
                        | SpecialRoute::AwsBedrockInvokeModelWithResponseStream { .. }
                ),
                "default aws_bedrock provider should only declare AwsBedrock* routes, got {sr:?}"
            );
            assert_eq!(
                sr.upstream_routing(
                    "amazonaws.com",
                    "",
                    None,
                    Some("us-east-1"),
                    Some("bedrock-runtime"),
                ),
                UpstreamRouting {
                    hostname: "bedrock-runtime.us-east-1.amazonaws.com".to_owned(),
                    region: Some("us-east-1".to_owned()),
                },
            );
            // Missing region or subdomain falls back to the bare base — both
            // pieces are required to build the regional subdomain chain.
            assert_eq!(
                sr.upstream_routing("amazonaws.com", "", None, None, Some("bedrock-runtime")),
                UpstreamRouting {
                    hostname: "amazonaws.com".to_owned(),
                    region: None,
                },
            );
            assert_eq!(
                sr.upstream_routing("amazonaws.com", "", None, Some("us-east-1"), None),
                UpstreamRouting {
                    hostname: "amazonaws.com".to_owned(),
                    region: Some("us-east-1".to_owned()),
                },
            );
        }
    }

    #[test]
    fn test_upstream_routing_gcp_vertex_routes() {
        let cfg = default_config();
        let routes = &cfg.providers["gcp_vertex"].special_routes;
        for sr in routes {
            assert!(
                matches!(
                    sr,
                    SpecialRoute::GcpVertexV1ModelsGenerateContent { .. }
                        | SpecialRoute::GcpVertexV1ModelsStreamGenerateContent { .. }
                        | SpecialRoute::AnthropicV1Messages { .. }
                ),
                "default gcp_vertex provider should only declare GcpVertex generateContent \
                 routes plus the anthropic_v1_messages rawPredict route, got {sr:?}"
            );
            // The route extracts `us-central1` from the URL's `region`
            // capture group and rewrites the hostname accordingly.
            let regional_path = match sr {
                SpecialRoute::GcpVertexV1ModelsStreamGenerateContent { .. } => {
                    "/v1/projects/p/locations/us-central1/publishers/google/models/gemini-3:streamGenerateContent"
                }
                // The combined Anthropic-on-Vertex route handles both
                // `:rawPredict` and `:streamRawPredict`; exercise the
                // rawPredict form here.
                SpecialRoute::AnthropicV1Messages { .. } => {
                    "/v1/projects/p/locations/us-central1/publishers/anthropic/models/claude-3-5-haiku:rawPredict"
                }
                _ => {
                    "/v1/projects/p/locations/us-central1/publishers/google/models/gemini-3:generateContent"
                }
            };
            assert_eq!(
                sr.upstream_routing("aiplatform.googleapis.com", regional_path, None, None, None),
                UpstreamRouting {
                    hostname: "us-central1-aiplatform.googleapis.com".to_owned(),
                    region: Some("us-central1".to_owned()),
                },
            );
            // `global` is the Vertex sentinel for the unprefixed hostname.
            // The region is still reported (for the allowlist check).
            let global_path = match sr {
                SpecialRoute::GcpVertexV1ModelsStreamGenerateContent { .. } => {
                    "/v1/projects/p/locations/global/publishers/google/models/gemini-3:streamGenerateContent"
                }
                SpecialRoute::AnthropicV1Messages { .. } => {
                    "/v1/projects/p/locations/global/publishers/anthropic/models/claude-3-5-haiku:rawPredict"
                }
                _ => {
                    "/v1/projects/p/locations/global/publishers/google/models/gemini-3:generateContent"
                }
            };
            assert_eq!(
                sr.upstream_routing("aiplatform.googleapis.com", global_path, None, None, None),
                UpstreamRouting {
                    hostname: "aiplatform.googleapis.com".to_owned(),
                    region: Some("global".to_owned()),
                },
            );
            // Path that doesn't match the route's regex → `default_region`
            // fallback drives both the hostname and the resolved region.
            // The `anthropic_v1_messages` Vertex route deliberately has no
            // default_region fallback (see `upstream_routing` and
            // `test_upstream_routing_anthropic_messages_region_behavior`),
            // so skip it here.
            if !matches!(sr, SpecialRoute::AnthropicV1Messages { .. }) {
                assert_eq!(
                    sr.upstream_routing(
                        "aiplatform.googleapis.com",
                        "/unmatched",
                        Some("us-central1"),
                        None,
                        None,
                    ),
                    UpstreamRouting {
                        hostname: "us-central1-aiplatform.googleapis.com".to_owned(),
                        region: Some("us-central1".to_owned()),
                    },
                );
            }
            // No URL match and no default → bare hostname, no region.
            assert_eq!(
                sr.upstream_routing("aiplatform.googleapis.com", "/unmatched", None, None, None),
                UpstreamRouting {
                    hostname: "aiplatform.googleapis.com".to_owned(),
                    region: None,
                },
            );
            // GCP routes ignore the AWS-only params even if the caller
            // happens to supply them — the construction strategy is fixed
            // by the route variant.
            assert_eq!(
                sr.upstream_routing(
                    "aiplatform.googleapis.com",
                    regional_path,
                    None,
                    Some("us-east-1"),
                    Some("bedrock-runtime"),
                ),
                UpstreamRouting {
                    hostname: "us-central1-aiplatform.googleapis.com".to_owned(),
                    region: Some("us-central1".to_owned()),
                },
            );
        }
    }

    #[test]
    fn test_upstream_routing_non_regional_routes_return_base() {
        // Pull one route of each non-regional variant from the builtin config
        // and confirm none of them rewrites the hostname. For these routes
        // the resolved region is whatever `aws_region` the caller supplied
        // (used by the allowlist when an AWS credential is in play on an
        // otherwise non-regional route).
        let cfg = default_config();
        let providers = &cfg.providers;
        let pick = |provider: &str, pred: fn(&SpecialRoute) -> bool| -> &SpecialRoute {
            providers[provider]
                .special_routes
                .iter()
                .find(|sr| pred(sr))
                .unwrap_or_else(|| panic!("no matching route in `{provider}`"))
        };
        let cases: &[&SpecialRoute] = &[
            pick("openai", |sr| {
                matches!(sr, SpecialRoute::OpenaiV1ChatCompletions { .. })
            }),
            pick("openai", |sr| {
                matches!(sr, SpecialRoute::OpenaiV1Embeddings { .. })
            }),
            pick("openai", |sr| {
                matches!(sr, SpecialRoute::OpenaiV1Responses { .. })
            }),
            pick("google_ai_studio", |sr| {
                matches!(sr, SpecialRoute::GoogleV1betaModelsGenerateContent { .. })
            }),
            pick("google_ai_studio", |sr| {
                matches!(
                    sr,
                    SpecialRoute::GoogleV1betaModelsStreamGenerateContent { .. }
                )
            }),
        ];
        for sr in cases {
            assert_eq!(
                sr.upstream_routing(
                    "api.example.com",
                    "/any/path",
                    Some("us-east-1"),
                    Some("us-east-1"),
                    Some("bedrock-runtime"),
                ),
                UpstreamRouting {
                    hostname: "api.example.com".to_owned(),
                    region: Some("us-east-1".to_owned()),
                },
                "non-regional route should not rewrite the hostname: {sr:?}",
            );
        }
    }

    #[test]
    fn test_upstream_routing_anthropic_messages_region_behavior() {
        // Direct Anthropic (literal `/v1/messages`, no region_capture_group):
        // never rewrite the hostname or report a region, even when a
        // `default_region` is supplied — Anthropic Messages is hybrid but a
        // route without a region capture is the direct-Anthropic shape.
        let direct = SpecialRoute::AnthropicV1Messages {
            name: None,
            route: Route::path_only(LiteralOrRegex::Literal("/v1/messages".into())),
            credentials: None,
            region_capture_group: None,
        };
        assert_eq!(
            direct.upstream_routing(
                "api.anthropic.com",
                "/v1/messages",
                Some("us-east5"),
                None,
                None
            ),
            UpstreamRouting {
                hostname: "api.anthropic.com".to_owned(),
                region: None,
            },
        );

        // Anthropic-on-Vertex (regex route with region + model captures):
        // extract the region from the URL and rewrite to the regional
        // Vertex hostname.
        let vertex = SpecialRoute::AnthropicV1Messages {
            name: None,
            route: Route::path_only(
                LiteralOrRegex::regex(
                    "/locations/(?<region>[^/]+)/publishers/anthropic/models/(?<model>[^/:]+):(?:rawPredict|streamRawPredict)",
                )
                .expect("valid regex"),
            ),
            credentials: None,
            region_capture_group: Some("region".to_owned()),
        };
        let path = "/v1/projects/p/locations/us-east5/publishers/anthropic/models/claude-haiku-4-5:rawPredict";
        assert_eq!(
            vertex.upstream_routing("aiplatform.googleapis.com", path, None, None, None),
            UpstreamRouting {
                hostname: "us-east5-aiplatform.googleapis.com".to_owned(),
                region: Some("us-east5".to_owned()),
            },
        );
    }

    #[test]
    fn test_provider_upstream_routing_no_matched_route_falls_back_to_default_region() {
        // When no special route matches, the resolved `region` must fall back
        // to the provider's `default_region` so the inbound region
        // allowlist/denylist check still applies (and the policy doesn't
        // silently drop just because the path is unrecognized — e.g. a newly
        // introduced Vertex URL the gateway doesn't have a route for yet).
        let tmp = write_temp_config(
            r#"
            [providers.gcp_vertex]
            default_region = "us-central1"
            "#,
        );
        let cfg = Config::from_file(tmp.path()).expect("parse config").config;
        let vertex = &cfg.providers["gcp_vertex"];

        assert_eq!(
            vertex.upstream_routing(None, "/unmatched", None, None),
            Ok(UpstreamRouting {
                hostname: vertex.hostname.clone(),
                region: Some("us-central1".to_owned()),
            }),
        );

        // `aws_region` (already reconciled by the caller) wins over
        // `default_region` so the AWS SigV4/URL/default chain stays
        // authoritative for AWS providers.
        assert_eq!(
            vertex.upstream_routing(None, "/unmatched", Some("us-east-1"), None),
            Ok(UpstreamRouting {
                hostname: vertex.hostname.clone(),
                region: Some("us-east-1".to_owned()),
            }),
        );
    }

    #[test]
    fn test_default_region_accepted_on_gcp_vertex_provider() {
        let tmp = write_temp_config(
            r#"
            [providers.gcp_vertex]
            default_region = "global"
            "#,
        );
        let cfg = Config::from_file(tmp.path()).expect("parse config").config;
        let vertex = &cfg.providers["gcp_vertex"];
        assert_eq!(vertex.default_region.as_deref(), Some("global"));
    }

    #[test]
    fn test_region_capture_group_validates_named_group_exists() {
        // Regex has a named group called `service` but the config references `region`.
        let tmp = write_temp_config(
            r#"
            [providers.aws_bedrock]
            special_routes = [
                { type = "aws_bedrock_converse",
                  route = "regex::/(?<service>[^/]+)/model/(?<model>[^/]+)/converse$",
                  region_capture_group = "region" },
            ]
            "#,
        );
        let err = Config::from_file(tmp.path()).unwrap_err();
        assert!(matches!(err, ConfigError::SpecialRoutes(..)));
        let msg = err.to_string();
        assert!(
            msg.contains("does not define a capture group") && msg.contains("region"),
            "unexpected error: {msg}"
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

    #[test]
    fn test_regex_route_rejected_on_body_based_special_route() {
        // Body-based schemas read the model from the JSON body; the upstream
        // path is the route taken verbatim. A regex doesn't yield a concrete
        // path and there's no captured URL slice to substitute into, so the
        // gateway can't honor it — `validate_special_routes` must reject it.
        let tmp = write_temp_config(
            r#"
            [providers.openai]
            special_routes = [
                { type = "openai_v1_chat_completions",
                  route = "regex::/v1beta/openai/chat/completions" },
            ]
            "#,
        );
        let err = Config::from_file(tmp.path()).unwrap_err();
        assert!(matches!(err, ConfigError::SpecialRoutes(..)));
        let msg = err.to_string();
        assert!(
            msg.contains("body-based") && msg.contains("openai_v1_chat_completions"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn test_default_region_accepted_on_aws_bedrock_provider() {
        let tmp = write_temp_config(
            r#"
            [providers.aws_bedrock]
            default_region = "us-east-1"
            "#,
        );
        let cfg = Config::from_file(tmp.path()).expect("parse config").config;
        let bedrock = &cfg.providers["aws_bedrock"];
        assert_eq!(bedrock.default_region.as_deref(), Some("us-east-1"));
    }

    #[test]
    fn test_default_region_rejected_on_non_region_compatible_provider() {
        // openai provider's defaults include openai_v1_chat_completions, which
        // is not region-compatible. Adding a default region must error.
        let tmp = write_temp_config(
            r#"
            [providers.openai]
            default_region = "us-east-1"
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
    fn test_default_region_rejected_when_outside_allowlist() {
        let tmp = write_temp_config(
            r#"
            [providers.aws_bedrock]
            default_region = "us-west-2"
            region_allowlist = ["us-east-1"]
            "#,
        );
        let err = Config::from_file(tmp.path()).unwrap_err();
        assert!(matches!(
            err,
            ConfigError::ProviderDefaultRegionRejected { ref region, .. }
                if region == "us-west-2"
        ));
    }

    #[test]
    fn test_default_region_rejected_when_in_denylist() {
        let tmp = write_temp_config(
            r#"
            [providers.aws_bedrock]
            default_region = "us-east-1"
            region_denylist = ["us-east-1"]
            "#,
        );
        let err = Config::from_file(tmp.path()).unwrap_err();
        assert!(matches!(
            err,
            ConfigError::ProviderDefaultRegionRejected { ref region, .. }
                if region == "us-east-1"
        ));
    }

    #[test]
    fn test_default_region_empty_string_rejected() {
        // `Some("")` is meaningless and would resolve to an empty AWS signing
        // region, producing malformed upstream hostnames. Reject at load time.
        let tmp = write_temp_config(
            r#"
            [providers.aws_bedrock]
            default_region = ""
            "#,
        );
        let err = Config::from_file(tmp.path()).unwrap_err();
        assert!(
            err.to_string().contains("non-empty"),
            "expected non-empty-string error, got: {err}"
        );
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
            assert_eq!(expected.as_str(), s, "as_str() for {s}");
        }
    }

    #[test]
    fn test_special_route_name_defaults_to_kind_string() {
        let tmp = write_temp_config(
            r#"
            [providers.custom]
            hostname = "api.example.com"
            special_routes = [
              { type = "openai_v1_chat_completions", route = "/v1/chat/completions" },
            ]
            "#,
        );
        let cfg = Config::from_file(tmp.path()).expect("parse config").config;
        let sr = &cfg.providers["custom"].special_routes[0];
        assert!(sr.name().is_none());
        assert_eq!(sr.effective_name(), "openai_v1_chat_completions");
    }

    #[test]
    fn test_special_route_explicit_name_round_trips() {
        let tmp = write_temp_config(
            r#"
            [providers.custom]
            hostname = "api.example.com"
            special_routes = [
              { name = "v2",
                type = "google_v1beta_models_generate_content",
                route = "regex::/v2beta/models/(?<model>[^/:]+):generateContent" },
              { type = "google_v1beta_models_generate_content",
                route = "regex::/v1beta/models/(?<model>[^/:]+):generateContent" },
            ]
            "#,
        );
        let cfg = Config::from_file(tmp.path()).expect("parse config").config;
        let routes = &cfg.providers["custom"].special_routes;
        assert_eq!(routes[0].name(), Some("v2"));
        assert_eq!(routes[0].effective_name(), "v2");
        assert!(routes[1].name().is_none());
        assert_eq!(
            routes[1].effective_name(),
            "google_v1beta_models_generate_content",
        );
    }

    #[test]
    fn test_special_route_duplicate_unnamed_same_type_rejected() {
        // Two unnamed routes of the same type collide on their default effective name.
        let tmp = write_temp_config(
            r#"
            [providers.custom]
            hostname = "api.example.com"
            special_routes = [
              { type = "google_v1beta_models_generate_content",
                route = "regex::/v1beta/models/(?<model>[^/:]+):generateContent" },
              { type = "google_v1beta_models_generate_content",
                route = "regex::/v2beta/models/(?<model>[^/:]+):generateContent" },
            ]
            "#,
        );
        let err = Config::from_file(tmp.path()).unwrap_err();
        assert!(matches!(err, ConfigError::SpecialRoutes(..)));
        let msg = err.to_string();
        assert!(
            msg.contains("duplicate special_route name")
                && msg.contains("google_v1beta_models_generate_content"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn test_special_route_distinct_names_same_type_accepted() {
        // Multiple routes of the same type are fine if at most one is unnamed
        // and the others have distinct explicit names.
        let tmp = write_temp_config(
            r#"
            [providers.custom]
            hostname = "api.example.com"
            special_routes = [
              { name = "v2",
                type = "google_v1beta_models_generate_content",
                route = "regex::/v2beta/models/(?<model>[^/:]+):generateContent" },
              { type = "google_v1beta_models_generate_content",
                route = "regex::/v1beta/models/(?<model>[^/:]+):generateContent" },
            ]
            "#,
        );
        let _ = Config::from_file(tmp.path()).expect("parse config");
    }

    #[test]
    fn test_special_route_explicit_name_collides_with_default_rejected() {
        // Explicit `name` on one route equals the default (type string) of an
        // unnamed sibling — uniqueness check catches it.
        let tmp = write_temp_config(
            r#"
            [providers.custom]
            hostname = "api.example.com"
            special_routes = [
              { name = "openai_v1_chat_completions",
                type = "openai_v1_responses",
                route = "/v1/responses" },
              { type = "openai_v1_chat_completions",
                route = "/v1/chat/completions" },
            ]
            "#,
        );
        let err = Config::from_file(tmp.path()).unwrap_err();
        assert!(matches!(err, ConfigError::SpecialRoutes(..)));
        let msg = err.to_string();
        assert!(
            msg.contains("duplicate special_route name")
                && msg.contains("openai_v1_chat_completions"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn test_special_route_empty_name_rejected() {
        let tmp = write_temp_config(
            r#"
            [providers.custom]
            hostname = "api.example.com"
            special_routes = [
              { name = "", type = "openai_v1_chat_completions",
                route = "/v1/chat/completions" },
            ]
            "#,
        );
        let err = Config::from_file(tmp.path()).unwrap_err();
        assert!(matches!(err, ConfigError::SpecialRoutes(..)));
        let msg = err.to_string();
        assert!(msg.contains("empty `name`"), "unexpected error: {msg}");
    }

    // ---------- `[routing]` section ----------

    #[test]
    fn test_routing_simple_request_entry_parses() {
        let tmp = write_temp_config(
            r#"
            [routing.cheap_model]
            strategy = { type = "request", provider = "openai",
                         special_route = "openai_v1_chat_completions", model = "gpt-5-mini" }
            "#,
        );
        let cfg = Config::from_file(tmp.path()).expect("parse config").config;
        let entry = cfg
            .routing
            .get(&UserIdentifier::try_from("cheap_model").unwrap())
            .expect("entry present");
        match &entry.strategy {
            Strategy::Request(req) => {
                assert_eq!(req.provider.as_str(), "openai");
                assert_eq!(req.model, "gpt-5-mini");
                assert_eq!(req.special_route, "openai_v1_chat_completions");
                assert_eq!(req.retries, 0);
                assert!((req.max_delay_s - 10.0).abs() < f32::EPSILON);
            }
            other => panic!("expected Request strategy, got {other:?}"),
        }
    }

    #[test]
    fn test_routing_full_fallback_round_trips() {
        let tmp = write_temp_config(
            r#"
            [routing.openai_with_azure_fallback]
            timeout_ms = 30000
            strategy = { type = "fallback", targets = [
              { type = "request", provider = "openai",
                special_route = "openai_v1_chat_completions", model = "gpt-5-mini",
                retries = 2, max_delay_s = 5.0 },
              { type = "request", provider = "openai",
                special_route = "openai_v1_chat_completions", model = "gpt-5-mini" },
            ] }
            "#,
        );
        let cfg = Config::from_file(tmp.path()).expect("parse config").config;
        let entry = &cfg.routing[&UserIdentifier::try_from("openai_with_azure_fallback").unwrap()];
        assert_eq!(entry.timeout_ms, Some(30_000));
        let Strategy::Fallback(fb) = &entry.strategy else {
            panic!("expected Fallback");
        };
        assert_eq!(fb.targets.len(), 2);
        let Strategy::Request(first) = &fb.targets[0] else {
            panic!("expected first target Request");
        };
        assert_eq!(first.retries, 2);
        assert!((first.max_delay_s - 5.0).abs() < f32::EPSILON);
    }

    #[test]
    fn test_routing_request_unknown_provider_rejected() {
        let tmp = write_temp_config(
            r#"
            [routing.bad]
            strategy = { type = "request", provider = "no_such_provider",
                         special_route = "openai_v1_chat_completions", model = "x" }
            "#,
        );
        let err = Config::from_file(tmp.path()).unwrap_err();
        assert!(matches!(err, ConfigError::Routing(..)), "got: {err}");
        assert!(
            err.to_string().contains("no_such_provider"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_routing_request_unknown_special_route_name_rejected() {
        // `openai` has openai_v1_chat_completions but not anthropic_v1_messages
        let tmp = write_temp_config(
            r#"
            [routing.bad]
            strategy = { type = "request", provider = "openai",
                         special_route = "anthropic_v1_messages", model = "x" }
            "#,
        );
        let err = Config::from_file(tmp.path()).unwrap_err();
        assert!(matches!(err, ConfigError::Routing(..)), "got: {err}");
        assert!(
            err.to_string()
                .contains("has no special_route with that name"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_routing_mixed_kind_fallback_rejected() {
        // Two `Request` leaves in one fallback resolve to provider routes of
        // different kinds. Today this must be rejected; once cross-schema
        // translation lands the same config will be accepted when a
        // translation from the inbound kind to each leaf kind exists.
        let tmp = write_temp_config(
            r#"
            [providers.custom]
            hostname = "api.example.com"
            special_routes = [
              { type = "openai_v1_chat_completions",
                route = "/v1/chat/completions" },
              { type = "anthropic_v1_messages",
                route = "/v1/messages" },
            ]

            [routing.bad]
            strategy = { type = "fallback", targets = [
              { type = "request", provider = "custom",
                special_route = "openai_v1_chat_completions", model = "x" },
              { type = "request", provider = "custom",
                special_route = "anthropic_v1_messages", model = "x" },
            ] }
            "#,
        );
        let err = Config::from_file(tmp.path()).unwrap_err();
        assert!(matches!(err, ConfigError::Routing(..)), "got: {err}");
        assert!(
            err.to_string()
                .contains("all Request leaves must resolve to the same special_route kind"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_routing_explicit_special_route_picks_named_sibling() {
        // Two routes of the same type; explicit `special_route = "v2"` on the
        // request leaf picks the named one. Validation should succeed.
        let tmp = write_temp_config(
            r#"
            [providers.custom]
            hostname = "api.example.com"
            special_routes = [
              { name = "v2", type = "google_v1beta_models_generate_content",
                route = "regex::/v2beta/models/(?<model>[^/:]+):generateContent" },
              { type = "google_v1beta_models_generate_content",
                route = "regex::/v1beta/models/(?<model>[^/:]+):generateContent" },
            ]

            [routing.via_v2]
            strategy = { type = "request", provider = "custom",
                         special_route = "v2", model = "gemini-2.0-flash" }
            "#,
        );
        let _ = Config::from_file(tmp.path()).expect("parse config");
    }

    #[test]
    fn test_routing_max_delay_s_inf_rejected() {
        let tmp = write_temp_config(
            r#"
            [routing.bad]
            strategy = { type = "request", provider = "openai",
                         special_route = "openai_v1_chat_completions",
                         model = "gpt-5-mini", retries = 2, max_delay_s = inf }
            "#,
        );
        let err = Config::from_file(tmp.path()).unwrap_err();
        assert!(matches!(err, ConfigError::Routing(..)), "got: {err}");
        assert!(
            err.to_string().contains("max_delay_s"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_routing_max_delay_s_nan_rejected() {
        let tmp = write_temp_config(
            r#"
            [routing.bad]
            strategy = { type = "request", provider = "openai",
                         special_route = "openai_v1_chat_completions",
                         model = "gpt-5-mini", retries = 2, max_delay_s = nan }
            "#,
        );
        let err = Config::from_file(tmp.path()).unwrap_err();
        assert!(matches!(err, ConfigError::Routing(..)), "got: {err}");
        assert!(
            err.to_string().contains("max_delay_s"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_routing_max_delay_s_below_one_rejected() {
        let tmp = write_temp_config(
            r#"
            [routing.bad]
            strategy = { type = "request", provider = "openai",
                         special_route = "openai_v1_chat_completions",
                         model = "gpt-5-mini", retries = 2, max_delay_s = 0.5 }
            "#,
        );
        let err = Config::from_file(tmp.path()).unwrap_err();
        assert!(matches!(err, ConfigError::Routing(..)), "got: {err}");
        assert!(
            err.to_string().contains("max_delay_s"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_routing_max_delay_s_not_checked_when_no_retries() {
        // With retries = 0, max_delay_s is unused, so a sub-1.0 value must
        // not be rejected — operators shouldn't have to touch the default
        // just to disable retries.
        let tmp = write_temp_config(
            r#"
            [routing.ok]
            strategy = { type = "request", provider = "openai",
                         special_route = "openai_v1_chat_completions",
                         model = "gpt-5-mini", max_delay_s = 0.5 }
            "#,
        );
        let _ = Config::from_file(tmp.path()).expect("parse config");
    }

    #[test]
    fn test_routing_empty_fallback_rejected() {
        let tmp = write_temp_config(
            r#"
            [routing.empty]
            strategy = { type = "fallback", targets = [] }
            "#,
        );
        let err = Config::from_file(tmp.path()).unwrap_err();
        assert!(matches!(err, ConfigError::Routing(..)), "got: {err}");
        assert!(
            err.to_string().contains("at least one target"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_routing_depth_overflow_rejected() {
        // 9 nested fallbacks → depth 9 > 8.
        let mut strategy = String::from(
            r#"{ type = "request", provider = "openai",
                 special_route = "openai_v1_chat_completions", model = "gpt-5-mini" }"#,
        );
        for _ in 0..9 {
            strategy = format!("{{ type = \"fallback\", targets = [{strategy}] }}");
        }
        let tmp = write_temp_config(&format!(
            r#"
            [routing.deep]
            strategy = {strategy}
            "#,
        ));
        let err = Config::from_file(tmp.path()).unwrap_err();
        assert!(matches!(err, ConfigError::Routing(..)), "got: {err}");
        assert!(
            err.to_string().contains("max depth"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_routing_name_collides_with_provider_rejected() {
        let tmp = write_temp_config(
            r#"
            [routing.openai]
            strategy = { type = "request", provider = "openai",
                         special_route = "openai_v1_chat_completions", model = "gpt-5-mini" }
            "#,
        );
        let err = Config::from_file(tmp.path()).unwrap_err();
        assert!(matches!(err, ConfigError::Routing(..)), "got: {err}");
        assert!(
            err.to_string().contains("collides with a provider"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_routing_reserved_prefix_rejected() {
        let tmp = write_temp_config(
            r#"
            [routing."tensorzero::ghost"]
            strategy = { type = "request", provider = "openai",
                         special_route = "openai_v1_chat_completions", model = "gpt-5-mini" }
            "#,
        );
        let err = Config::from_file(tmp.path()).unwrap_err();
        assert!(
            err.to_string().contains("tensorzero::"),
            "expected reserved-prefix error, got: {err}"
        );
    }

    #[test]
    fn test_routing_unknown_strategy_field_rejected() {
        let tmp = write_temp_config(
            r#"
            [routing.bad]
            strategy = { type = "request", provider = "openai",
                         special_route = "openai_v1_chat_completions",
                         model = "gpt-5-mini", surprise = true }
            "#,
        );
        assert!(Config::from_file(tmp.path()).is_err());
    }

    #[test]
    fn test_routing_timeout_exceeds_global_outbound_rejected() {
        // Per-route `timeout_ms` larger than `gateway.global_outbound_http_timeout_ms`
        // would silently be truncated by the gateway-wide cap; reject at load time.
        let tmp = write_temp_config(
            r#"
            [gateway]
            global_outbound_http_timeout_ms = 5000

            [routing.too_long]
            timeout_ms = 10000
            strategy = { type = "request", provider = "openai",
                         special_route = "openai_v1_chat_completions", model = "gpt-5-mini" }
            "#,
        );
        let err = Config::from_file(tmp.path()).unwrap_err();
        assert!(matches!(err, ConfigError::Routing(..)), "got: {err}");
        let msg = err.to_string();
        assert!(
            msg.contains("global_outbound_http_timeout_ms") && msg.contains("too_long"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn test_routing_timeout_exceeds_default_global_outbound_rejected() {
        // No explicit `[gateway]` section; the per-route timeout must still be
        // bounded by the default global outbound timeout.
        let tmp = write_temp_config(&format!(
            r#"
            [routing.too_long]
            timeout_ms = {}
            strategy = {{ type = "request", provider = "openai",
                          special_route = "openai_v1_chat_completions", model = "gpt-5-mini" }}
            "#,
            DEFAULT_GLOBAL_OUTBOUND_HTTP_TIMEOUT_MS + 1,
        ));
        let err = Config::from_file(tmp.path()).unwrap_err();
        assert!(matches!(err, ConfigError::Routing(..)), "got: {err}");
    }

    #[test]
    fn test_routing_timeout_equal_to_global_outbound_accepted() {
        let tmp = write_temp_config(
            r#"
            [gateway]
            global_outbound_http_timeout_ms = 5000

            [routing.exactly]
            timeout_ms = 5000
            strategy = { type = "request", provider = "openai",
                         special_route = "openai_v1_chat_completions", model = "gpt-5-mini" }
            "#,
        );
        let _ = Config::from_file(tmp.path()).expect("parse config");
    }
}
